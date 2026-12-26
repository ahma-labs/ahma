//! The browser as a surface (SPEC R-UI, R-GUI.6, R-GUI.8).
//!
//! [`WebFrontend`] is what `ahma_tui`'s [`Frontend`] looks like when the human
//! is a set of browser tabs: its inputs are what the HTTP handlers send it, and
//! presenting the state means projecting it into the page's wire types and
//! publishing the result for every open stream.
//!
//! Every answer goes through [`ahma_tui::controller`], which holds the rules;
//! what this adds is what only a surface can know: which tab is looking at a
//! question, which tab was shown what a saved answer writes (SPEC R-GUI.16),
//! and whether anyone is looking at all.
//!
//! One rule is kept here as well as there. An answer that is saved is refused
//! for a session that may not save before the controller is called
//! (`may_give`), and the controller refuses it again (R-GUI.9). Both ask
//! [`controller::is_saving_answer`] which answers those are, so the two layers
//! cannot disagree.

use crate::auth::TabId;
use crate::dto::{WireIntent, WireLinkAnswer, WireReport, WireToolAnswer, WireWebAnswer};
use crate::project;
use ahma_tui::controller::{self, Intent, LinkChoice, Refused, Report, ToolAnswer, WebAnswer};
use ahma_tui::session::{Frontend, Session};
use ahma_tui::state::{AppState, GRANT_ARMING_DELAY, OpKey};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// How long the session keeps its hub subscription after the last tab closes: a
/// reload closes a stream and opens another, and must not drop and re-take the
/// subscription each time.
const ATTENDED_GRACE: Duration = Duration::from_secs(5);
/// Presentations closer together than this are merged: a streaming reply is a
/// state change per token, and the page needs a frame, not a token.
const PRESENT_EVERY: Duration = Duration::from_millis(30);

/// What the HTTP handlers send the frontend.
pub enum WebInput {
    /// A paired tab opened its event stream.
    TabOpened(TabId),
    /// Its stream closed.
    TabClosed(TabId),
    Intent {
        tab: TabId,
        intent: WireIntent,
        /// What became of it; the handler answers its request with this.
        reply: oneshot::Sender<Result<(), IntentError>>,
    },
    Report {
        tab: TabId,
        report: WireReport,
    },
    /// A tab asks to see a folder or a document of the workspace, or for its
    /// files by name (SPEC R-GUI.14). The session's worker reads it; its
    /// text, or its words for why not, are the handler's to answer that one
    /// request with.
    Files {
        want: ahma_tui::files::Want,
        /// The names walked down from the workspace.
        path: Vec<String>,
        reply: oneshot::Sender<Result<String, String>>,
    },
}

/// Why an intent changed nothing, for the page to display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentError {
    Stale,
    NotArmed,
    /// The first press of a saving answer: nothing was saved, and its step is
    /// open (SPEC R-GUI.16). Not a failure; the page is sent the step.
    NeedsConfirm,
    /// A press that would save, from a tab that has not had the step's text
    /// on screen for the arming delay (SPEC R-GUI.16). Nothing was saved.
    SaveLineNotRead,
    NotOffered,
    NotAllowed,
    Nothing,
    TurnRunning,
}

impl From<Refused> for IntentError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Stale => Self::Stale,
            Refused::NotArmed => Self::NotArmed,
            Refused::SaveLineNotShown | Refused::NeedsConfirmation => Self::NeedsConfirm,
            Refused::NotOffered => Self::NotOffered,
            Refused::NotAllowed => Self::NotAllowed,
            Refused::Nothing => Self::Nothing,
            Refused::TurnRunning => Self::TurnRunning,
        }
    }
}

/// One region of the view, as published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub name: &'static str,
    pub json: String,
    /// The revision at which this region last changed.
    pub changed: u64,
}

/// The view as last published: every region's JSON, and when each last changed.
/// A stream sends the regions that changed after the revision it last sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Published {
    pub rev: u64,
    pub regions: Vec<Region>,
}

/// What a tab has told the server it is showing.
#[derive(Default)]
struct TabEdge {
    /// Questions this tab reports on screen, in a visible, focused document, and
    /// since when (SPEC R-GUI.6).
    visible_since: HashMap<String, Instant>,
    /// The question whose open step this tab reports wholly on screen, and
    /// since when (SPEC R-GUI.16). Kept only while that step stays open and
    /// the tab still shows the question.
    save_line_since: Option<(String, Instant)>,
}

pub struct WebFrontend {
    inputs: mpsc::Receiver<WebInput>,
    published: watch::Sender<Arc<Published>>,
    rev: u64,
    tabs: HashMap<TabId, TabEdge>,
    /// When the last tab went, while none is open.
    last_tab_closed: Option<Instant>,
    grace: Duration,
    arming: Duration,
    dirty: bool,
    last_present: Option<Instant>,
}

/// The handles the server holds.
pub struct WebHandles {
    pub inputs: mpsc::Sender<WebInput>,
    pub published: watch::Receiver<Arc<Published>>,
}

impl WebFrontend {
    pub fn new() -> (Self, WebHandles) {
        let (inputs_tx, inputs_rx) = mpsc::channel(64);
        let (published_tx, published_rx) = watch::channel(Arc::new(Published::default()));
        (
            Self {
                inputs: inputs_rx,
                published: published_tx,
                rev: 0,
                tabs: HashMap::new(),
                last_tab_closed: None,
                grace: ATTENDED_GRACE,
                arming: GRANT_ARMING_DELAY,
                dirty: false,
                last_present: None,
            },
            WebHandles {
                inputs: inputs_tx,
                published: published_rx,
            },
        )
    }

    /// Project the state and publish what changed. A revision is spent only when
    /// some region differs from what was published.
    fn flush(&mut self, state: &AppState) {
        self.dirty = false;
        self.last_present = Some(Instant::now());
        // A tab's record of what it showed is only worth keeping while that
        // question is still asked.
        let asked: Vec<&str> = state
            .scope_grant
            .iter()
            .map(|g| g.decision_id.as_str())
            .chain(
                state
                    .scope_grant_queue
                    .iter()
                    .map(|g| g.decision_id.as_str()),
            )
            .chain(state.web_approval.iter().map(|g| g.decision_id.as_str()))
            .chain(
                state
                    .web_approval_queue
                    .iter()
                    .map(|g| g.decision_id.as_str()),
            )
            .chain(state.link_ask.iter().map(|g| g.decision_id.as_str()))
            .chain(state.link_ask_queue.iter().map(|g| g.decision_id.as_str()))
            // A tool approval is known by its operation's id.
            .chain(state.approval.iter().map(|g| g.op_id.as_str()))
            .collect();
        // Nor is its record of a step's text, once that question has no step
        // open or the tab no longer shows the question (SPEC R-GUI.16).
        let step = controller::save_step(state);
        for tab in self.tabs.values_mut() {
            tab.visible_since
                .retain(|id, _| asked.contains(&id.as_str()));
            let kept = tab.save_line_since.as_ref().is_some_and(|(id, _)| {
                tab.visible_since.contains_key(id) && step.as_ref().is_some_and(|s| s.id == *id)
            });
            if !kept {
                tab.save_line_since = None;
            }
        }

        let fresh = [
            ("header", serde_json::to_string(&project::header(state))),
            ("work", serde_json::to_string(&project::work(state))),
            ("chat", serde_json::to_string(&project::chat(state))),
            ("log", serde_json::to_string(&project::log(state))),
            ("gates", serde_json::to_string(&project::gates(state))),
            ("commands", serde_json::to_string(&project::commands(state))),
            ("dialog", serde_json::to_string(&project::dialog(state))),
            ("tools", serde_json::to_string(&project::tools(state))),
        ];
        let previous = self.published.borrow().clone();
        let mut regions = Vec::with_capacity(fresh.len());
        let mut any_changed = false;
        for (name, json) in fresh {
            let Ok(json) = json else { continue };
            let before = previous.regions.iter().find(|r| r.name == name);
            let changed = match before {
                Some(r) if r.json == json => r.changed,
                _ => {
                    any_changed = true;
                    self.rev + 1
                }
            };
            regions.push(Region {
                name,
                json,
                changed,
            });
        }
        if any_changed {
            self.rev += 1;
            self.published.send_replace(Arc::new(Published {
                rev: self.rev,
                regions,
            }));
        }
    }

    fn require_read(&self, tab: TabId, decision_id: &str) -> Result<(), IntentError> {
        match self
            .tabs
            .get(&tab)
            .and_then(|t| t.visible_since.get(decision_id))
        {
            Some(since) if since.elapsed() >= self.arming => Ok(()),
            _ => Err(IntentError::NotArmed),
        }
    }

    /// A press that would save counts only from a tab that reported the
    /// step's text wholly on screen, in a visible, focused document, since
    /// the step opened, and at least the arming delay ago (SPEC R-GUI.16). A
    /// pointer's way of typing ahead is a double-click, so the step has a
    /// delay of its own, counted from this tab's report as a question's is.
    fn require_line_read(&self, tab: TabId, decision_id: &str) -> Result<(), IntentError> {
        match self.tabs.get(&tab).and_then(|t| t.save_line_since.as_ref()) {
            Some((id, since)) if id == decision_id && since.elapsed() >= self.arming => Ok(()),
            _ => Err(IntentError::SaveLineNotRead),
        }
    }

    /// Tell the session whether any tab has the text of the open step of
    /// `decision_id` on screen. The session keeps one answer for the whole
    /// surface (`Report::GateSaveLine`), so a tab that stops showing the text
    /// must not take back what another tab still shows. Which tab may then
    /// save is [`Self::require_line_read`].
    fn tell_save_line(&self, decision_id: String, session: &mut Session) {
        let visible = self.tabs.values().any(|t| {
            t.save_line_since
                .as_ref()
                .is_some_and(|(id, _)| *id == decision_id)
        });
        controller::report(
            &mut session.state,
            Report::GateSaveLine {
                decision_id,
                visible,
            },
        );
    }

    fn intent(
        &mut self,
        tab: TabId,
        intent: WireIntent,
        session: &mut Session,
    ) -> Result<(), IntentError> {
        let intent = to_intent(intent);
        // What this session may do comes first, as it does in the controller,
        // so a tab learns nothing about timing from an answer that is not its
        // session's to give (R-GUI.9).
        may_give(&session.state, &intent)?;
        let step = controller::save_step(&session.state);
        // Whether this press would save: the step of this very answer is open.
        let mut saving = false;
        if let Some((question, answer)) = granting_answer(&intent) {
            // A granting answer counts only from a tab that has had the
            // question in front of it, visible and focused, for the arming
            // delay (R-GUI.6). The session applies its own delay besides;
            // denying never waits.
            self.require_read(tab, question)?;
            saving = step
                .as_ref()
                .is_some_and(|s| s.id == question && s.value == answer);
            if saving {
                self.require_line_read(tab, question)?;
            }
        }
        let result = controller::apply(&mut session.state, intent);
        // A step opened, closed or became another answer's: what a tab
        // reported on screen was the text of the one before.
        if controller::save_step(&session.state) != step {
            for edge in self.tabs.values_mut() {
                edge.save_line_since = None;
            }
        }
        match result {
            // This tab had shown the step's text, and the session has no
            // report of it all the same. Nothing was saved, and the page is
            // told so; a first press is the only one that opens a step.
            Err(Refused::SaveLineNotShown | Refused::NeedsConfirmation) if saving => {
                Err(IntentError::SaveLineNotRead)
            }
            other => other.map_err(IntentError::from),
        }
    }

    fn report(&mut self, tab: TabId, report: WireReport, session: &mut Session) {
        match report {
            WireReport::GateVisible { decision_id } => {
                self.tabs
                    .entry(tab)
                    .or_default()
                    .visible_since
                    .entry(decision_id.clone())
                    .or_insert_with(Instant::now);
                controller::report(&mut session.state, Report::GatePresented { decision_id });
            }
            WireReport::GateHidden { decision_id } => {
                if let Some(edge) = self.tabs.get_mut(&tab) {
                    edge.visible_since.remove(&decision_id);
                    // A tab that no longer shows the question does not show
                    // its step either.
                    if edge
                        .save_line_since
                        .as_ref()
                        .is_some_and(|(id, _)| *id == decision_id)
                    {
                        edge.save_line_since = None;
                    }
                }
                self.tell_save_line(decision_id, session);
            }
            WireReport::GateSaveLine {
                decision_id,
                visible,
            } => {
                // It counts only for the step that is open now, from a tab
                // that has the question itself on screen. A report made
                // before the step opened was not about its text.
                let open = controller::save_step(&session.state)
                    .is_some_and(|step| step.id == decision_id);
                if let Some(edge) = self.tabs.get_mut(&tab) {
                    let shown = visible && open && edge.visible_since.contains_key(&decision_id);
                    let same = edge
                        .save_line_since
                        .as_ref()
                        .is_some_and(|(id, _)| *id == decision_id);
                    if shown && !same {
                        // Said again while still on screen, the delay keeps
                        // running from the first report.
                        edge.save_line_since = Some((decision_id.clone(), Instant::now()));
                    } else if !shown && same {
                        edge.save_line_since = None;
                    }
                }
                self.tell_save_line(decision_id, session);
            }
        }
    }
}

/// This crate's own refusal of an answer that is saved (SPEC R-GUI.9), kept as
/// well as the controller's: for a session that may not save, such an answer
/// is refused before the controller is called, so nothing of the session
/// changes and no step opens. Which answers save is the controller's to say
/// ([`controller::is_saving_answer`]), and its own refusal stays behind this
/// one.
fn may_give(state: &AppState, intent: &Intent) -> Result<(), IntentError> {
    if !state.caps.persistent_answers && controller::is_saving_answer(state, intent) {
        return Err(IntentError::NotAllowed);
    }
    Ok(())
}

/// A granting answer as a tab's reports and an open step name it: the question
/// (a decision id, or a tool approval's operation id) and the answer's value.
/// `None` for a refusal, and for an intent that answers no question.
fn granting_answer(intent: &Intent) -> Option<(&str, &str)> {
    match intent {
        Intent::AnswerScopeGrant {
            decision_id,
            option,
        } if option != "deny" => Some((decision_id.as_str(), option.as_str())),
        Intent::AnswerWebApproval {
            decision_id,
            answer,
        } => {
            let value = match answer {
                WebAnswer::Deny => return None,
                WebAnswer::Once => "once",
                WebAnswer::Session => "session",
                WebAnswer::Always => "always",
            };
            Some((decision_id.as_str(), value))
        }
        Intent::AnswerLinkAsk {
            decision_id,
            choice,
        } if *choice != LinkChoice::Deny => Some((decision_id.as_str(), choice.value())),
        Intent::AnswerToolApproval { op_id, answer } => {
            let value = match answer {
                ToolAnswer::Reject => return None,
                ToolAnswer::Once => "once",
                ToolAnswer::Always => "always",
            };
            Some((op_id.as_str(), value))
        }
        _ => None,
    }
}

/// The page's allow-listed intent as the controller's. It decides nothing: an
/// answer that is saved becomes the controller's saving answer, and whether it
/// is taken is `may_give`'s and the controller's.
pub fn to_intent(wire: WireIntent) -> Intent {
    let op = |id: String, instance: Option<String>| OpKey {
        id,
        instance_id: instance,
    };
    match wire {
        WireIntent::Submit { text } => Intent::Submit { text },
        WireIntent::CancelTurn {} => Intent::CancelTurn,
        WireIntent::AnswerScopeGrant {
            decision_id,
            option,
        } => Intent::AnswerScopeGrant {
            decision_id,
            option,
        },
        WireIntent::ToggleScopeGrantDetail { decision_id } => {
            Intent::ToggleScopeGrantDetail { decision_id }
        }
        WireIntent::AnswerWebApproval {
            decision_id,
            answer,
        } => Intent::AnswerWebApproval {
            decision_id,
            answer: match answer {
                WireWebAnswer::Deny => WebAnswer::Deny,
                WireWebAnswer::Once => WebAnswer::Once,
                WireWebAnswer::Session => WebAnswer::Session,
                WireWebAnswer::Always => WebAnswer::Always,
            },
        },
        WireIntent::AnswerLinkAsk {
            decision_id,
            answer,
        } => Intent::AnswerLinkAsk {
            decision_id,
            choice: match answer {
                WireLinkAnswer::Deny => LinkChoice::Deny,
                WireLinkAnswer::Session => LinkChoice::Session,
                WireLinkAnswer::AlwaysSiteThisRepo => LinkChoice::AlwaysSiteThisRepo,
                WireLinkAnswer::AlwaysSiteAllRepos => LinkChoice::AlwaysSiteAllRepos,
                WireLinkAnswer::AlwaysDomainThisRepo => LinkChoice::AlwaysDomainThisRepo,
                WireLinkAnswer::AlwaysAnyThisRepo => LinkChoice::AlwaysAnyThisRepo,
            },
        },
        WireIntent::AnswerToolApproval { op_id, answer } => Intent::AnswerToolApproval {
            op_id,
            answer: match answer {
                WireToolAnswer::Reject => ToolAnswer::Reject,
                WireToolAnswer::Once => ToolAnswer::Once,
                WireToolAnswer::Always => ToolAnswer::Always,
            },
        },
        WireIntent::CancelOp { id, instance } => Intent::CancelOp {
            op: op(id, instance),
        },
        WireIntent::ReRaiseGrant { id, instance } => Intent::ReRaiseGrant {
            op: op(id, instance),
        },
        WireIntent::AskAbout { id, instance } => Intent::AskAbout {
            op: op(id, instance),
        },
        WireIntent::OpenSection { key } => Intent::OpenSection { key },
        WireIntent::ChatWith { key } => Intent::ChatWith { key },
        WireIntent::ChatWithAhma {} => Intent::ChatWithAhma,
        WireIntent::ToggleOpOutput { id, instance } => Intent::ToggleOpOutput {
            op: op(id, instance),
        },
        WireIntent::ToggleProjectFilter {} => Intent::ToggleProjectFilter,
        WireIntent::CloseDialog { id } => Intent::CloseDialog { id },
        WireIntent::ChooseInDialog { id, value } => Intent::ChooseInDialog { id, value },
    }
}

impl Frontend for WebFrontend {
    type Input = WebInput;

    async fn next_input(&mut self) -> Option<WebInput> {
        self.inputs.recv().await
    }

    fn handle_input(&mut self, input: WebInput, session: &mut Session) -> Result<()> {
        match input {
            WebInput::TabOpened(tab) => {
                self.tabs.entry(tab).or_default();
                self.last_tab_closed = None;
                // Someone is looking: this session is a subscriber, and the hub
                // may route a permission question here (SPEC R-PERM.3.6).
                session.set_attended(true);
                self.dirty = true;
            }
            WebInput::TabClosed(tab) => {
                let gone = self.tabs.remove(&tab);
                // What only that tab showed is shown by nobody now (SPEC
                // R-GUI.16).
                if let Some((decision_id, _)) = gone.and_then(|edge| edge.save_line_since) {
                    self.tell_save_line(decision_id, session);
                }
                if self.tabs.is_empty() {
                    self.last_tab_closed = Some(Instant::now());
                }
            }
            WebInput::Intent { tab, intent, reply } => {
                let result = self.intent(tab, intent, session);
                let _ = reply.send(result);
            }
            WebInput::Report { tab, report } => self.report(tab, report, session),
            // Only read: the answer is the asking request's, and nothing
            // of the session changes, so no region does (SPEC R-GUI.14).
            WebInput::Files { want, path, reply } => {
                ahma_tui::app::ask_worker_for_files(&session.state, want, &path, reply)
            }
        }
        Ok(())
    }

    fn tick_interval(&self, state: &AppState) -> Duration {
        if self.dirty {
            PRESENT_EVERY
        } else if ahma_tui::app::chat_in_progress(state) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        }
    }

    fn on_tick(&mut self, session: &mut Session) {
        // Nobody has been watching for a while: stop being a viewer.
        if self.tabs.is_empty()
            && self
                .last_tab_closed
                .is_some_and(|at| at.elapsed() >= self.grace)
        {
            session.set_attended(false);
            self.last_tab_closed = None;
        }
        if self.dirty {
            self.flush(&session.state);
        }
    }

    fn present(&mut self, state: &AppState) -> Result<()> {
        if self
            .last_present
            .is_none_or(|at| at.elapsed() >= PRESENT_EVERY)
        {
            self.flush(state);
        } else {
            self.dirty = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ahma_common::scope_grant::{GrantReason, ScopeGrantRequest};
    use ahma_tui::session::run_session;
    use ahma_tui::state::{Capabilities, CommandPolicy, ScopeGrantGate};

    fn gui_caps() -> Capabilities {
        Capabilities {
            host_commands: false,
            persistent_answers: false,
            wait_for_presentation: true,
            terminal_views: false,
            // Nothing runs, and what is refused is told why in the page's own
            // words, so a test here reads the message a tab would.
            commands: CommandPolicy::Only {
                allow: &[],
                refused: crate::policy::REFUSED,
            },
        }
    }

    /// A session for the browser with one scope question on screen that no tab
    /// has shown yet.
    fn session_with_a_question() -> Session {
        let mut state = AppState::new("http://127.0.0.1:9", "HTTP", true);
        state.surface = ahma_common::hub::Surface::Web;
        state.caps = gui_caps();
        let mut gate = ScopeGrantGate::from_request(ScopeGrantRequest {
            decision_id: "q".into(),
            path: "/opt/cache".into(),
            access: ahma_common::config::ScopeAccess::Rw,
            reason: GrantReason::StderrHeuristic,
            tool: Some("cargo".into()),
            context: Default::default(),
        });
        gate.restart_arming(true);
        state.scope_grant = Some(gate);
        Session::detached(state)
    }

    const TAB_A: TabId = TabId(1);
    const TAB_B: TabId = TabId(2);

    /// The value of the first granting answer this session may give.
    fn session_answer() -> String {
        ahma_common::grant_prompt::options_for(GrantReason::StderrHeuristic)
            .into_iter()
            .find(|o| {
                o.decision != ahma_common::scope_grant::GrantDecision::Deny
                    && !o.decision.tier().is_persistent()
            })
            .unwrap()
            .value
            .to_string()
    }

    fn saving_answer() -> String {
        ahma_common::grant_prompt::options_for(GrantReason::StderrHeuristic)
            .into_iter()
            .find(|o| o.decision.tier().is_persistent() && o.decision.access().is_some())
            .unwrap()
            .value
            .to_string()
    }

    /// Everything a test does to a running frontend goes through its inputs, as
    /// an HTTP handler's would.
    struct Driver {
        inputs: mpsc::Sender<WebInput>,
    }

    impl Driver {
        async fn open(&self, tab: TabId) {
            self.inputs.send(WebInput::TabOpened(tab)).await.unwrap();
        }

        async fn report(&self, tab: TabId, report: WireReport) {
            self.inputs
                .send(WebInput::Report { tab, report })
                .await
                .unwrap();
        }

        async fn intent(&self, tab: TabId, intent: WireIntent) -> Result<(), IntentError> {
            let (reply, answer) = oneshot::channel();
            self.inputs
                .send(WebInput::Intent { tab, intent, reply })
                .await
                .unwrap();
            answer.await.unwrap()
        }

        /// What a tab's request for a folder, a document or a search is
        /// answered with.
        async fn files(
            &self,
            want: ahma_tui::files::Want,
            path: &[&str],
        ) -> Result<String, String> {
            let (reply, answer) = oneshot::channel();
            let path = path.iter().map(|name| name.to_string()).collect();
            let sent = self.inputs.send(WebInput::Files { want, path, reply });
            assert!(sent.await.is_ok(), "the frontend takes inputs");
            answer.await.expect("a files request is always answered")
        }

        async fn visible(&self, tab: TabId) {
            self.report(
                tab,
                WireReport::GateVisible {
                    decision_id: "q".into(),
                },
            )
            .await;
        }

        /// [`Self::grant`] once the frontend counts the tab as having read the
        /// question. `visible` only queues its report, so how long ago the
        /// frontend recorded it depends on the scheduler: a fixed sleep raced
        /// it on a loaded machine. A refusal for not being armed changes
        /// nothing, so asking again until it is, within a bound, is safe.
        async fn grant_once_armed(&self, tab: TabId, option: &str) -> Result<(), IntentError> {
            use ahma_common::timeouts::{TestTimeouts, TimeoutCategory};
            let deadline = Instant::now() + TestTimeouts::get(TimeoutCategory::Quick);
            loop {
                match self.grant(tab, option).await {
                    Err(IntentError::NotArmed) if Instant::now() < deadline => {
                        tokio::time::sleep(TestTimeouts::poll_interval() / 10).await;
                    }
                    other => return other,
                }
            }
        }

        async fn grant(&self, tab: TabId, option: &str) -> Result<(), IntentError> {
            self.intent(
                tab,
                WireIntent::AnswerScopeGrant {
                    decision_id: "q".into(),
                    option: option.into(),
                },
            )
            .await
        }
    }

    /// Run `script` against a frontend over `session`, the way the server does:
    /// inputs arrive while the loop runs, and the loop ends when they stop.
    async fn run<F, Fut>(
        session: &mut Session,
        script: F,
    ) -> (WebFrontend, watch::Receiver<Arc<Published>>)
    where
        F: FnOnce(Driver, watch::Receiver<Arc<Published>>) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (mut frontend, handles) = WebFrontend::new();
        frontend.arming = Duration::from_millis(40);
        let published = handles.published.clone();
        let driver = Driver {
            inputs: handles.inputs,
        };
        let drive = async move {
            script(driver, handles.published).await;
        };
        let (result, ()) = tokio::join!(run_session(session, &mut frontend), drive);
        result.unwrap();
        (frontend, published)
    }

    /// A tab's request for files is answered to that request and to nothing
    /// else (SPEC R-GUI.14). The session is only read to answer it, so no
    /// region can change and no other tab sees it; nothing is said in the
    /// conversation. This session has no way to its worker, and says that:
    /// it does not read the disk itself.
    #[tokio::test]
    async fn a_files_request_is_answered_to_its_asker_and_changes_nothing() {
        use ahma_tui::files::Want;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("on-disk.md"), "# here").unwrap();
        let mut state = AppState::new("http://127.0.0.1:9", "HTTP", true);
        state.workspace = dir.path().display().to_string();
        let said_before = state.chat.entries().len();
        let mut session = Session::detached(state);

        run(&mut session, |d, _published| async move {
            d.open(TAB_A).await;
            d.open(TAB_B).await;

            let said = d.files(Want::Folder, &[]).await.unwrap_err();
            assert!(said.contains("cannot reach its worker"), "{said}");
            let said = d.files(Want::Document, &["on-disk.md"]).await.unwrap_err();
            assert!(said.contains("cannot reach its worker"), "{said}");
            let said = d.files(Want::Folder, &[".."]).await.unwrap_err();
            assert!(said.contains("not inside this workspace"), "{said}");
            // A search by name is the worker's too: the file on disk whose
            // name has this is not found by reading the disk here.
            let said = d.files(Want::Search("on".into()), &[]).await.unwrap_err();
            assert!(said.contains("cannot reach its worker"), "{said}");
        })
        .await;
        assert!(
            !session.state.modal_open(),
            "no view was opened in the session"
        );
        assert_eq!(session.state.chat.entries().len(), said_before);
    }

    /// A tab that has not reported the question on screen cannot grant it, and
    /// one that has still waits out the arming delay. The session's own delay
    /// is behind this one, so a surface cannot be the weaker of the two.
    #[tokio::test]
    async fn a_granting_answer_needs_the_tab_to_have_shown_the_question_for_the_delay() {
        let mut session = session_with_a_question();
        let answer = session_answer();
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            // Never shown to this tab.
            assert_eq!(d.grant(TAB_A, &answer).await, Err(IntentError::NotArmed));
            // Shown a moment ago.
            d.visible(TAB_A).await;
            assert_eq!(d.grant(TAB_A, &answer).await, Err(IntentError::NotArmed));
        })
        .await;
        assert!(
            session.state.scope_grant.is_some(),
            "nothing was taken from a tab that had not read it"
        );
    }

    /// Reading it is per tab: one tab that has had the question in front of it
    /// does not arm another that has not.
    #[tokio::test]
    async fn a_second_tab_that_never_showed_the_question_cannot_grant_it() {
        let mut session = session_with_a_question();
        let answer = session_answer();
        let (mut frontend, handles) = WebFrontend::new();
        frontend.arming = Duration::from_millis(40);
        let driver = Driver {
            inputs: handles.inputs,
        };
        let drive = async move {
            driver.open(TAB_A).await;
            driver.open(TAB_B).await;
            driver.visible(TAB_A).await;
            // A has had it in front of it long enough; the session agrees.
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(
                driver.grant(TAB_B, &answer).await,
                Err(IntentError::NotArmed),
                "B never showed it"
            );
            assert!(
                driver.grant(TAB_A, "deny").await.is_ok(),
                "denying never waits"
            );
        };
        let (result, ()) = tokio::join!(run_session(&mut session, &mut frontend), drive);
        result.unwrap();
        assert!(session.state.scope_grant.is_none(), "A's deny was taken");
    }

    /// Denying is always taken, from a tab that never reported anything.
    #[tokio::test]
    async fn denying_never_waits_for_a_tab_to_have_seen_it() {
        let mut session = session_with_a_question();
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            assert_eq!(d.grant(TAB_A, "deny").await, Ok(()));
        })
        .await;
        assert!(session.state.scope_grant.is_none());
    }

    /// A tab that reports the question hidden is no longer one that has read it.
    #[tokio::test]
    async fn a_tab_that_stops_showing_the_question_loses_its_standing() {
        let mut session = session_with_a_question();
        let answer = session_answer();
        let (mut frontend, handles) = WebFrontend::new();
        frontend.arming = Duration::from_millis(30);
        let driver = Driver {
            inputs: handles.inputs,
        };
        let drive = async move {
            driver.open(TAB_A).await;
            driver.visible(TAB_A).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            driver
                .report(
                    TAB_A,
                    WireReport::GateHidden {
                        decision_id: "q".into(),
                    },
                )
                .await;
            assert_eq!(
                driver.grant(TAB_A, &answer).await,
                Err(IntentError::NotArmed)
            );
        };
        let (result, ()) = tokio::join!(run_session(&mut session, &mut frontend), drive);
        result.unwrap();
        assert!(session.state.scope_grant.is_some());
    }

    /// A tab that has genuinely read the question can answer it, and the
    /// controller's own check agrees: both delays have passed.
    #[tokio::test]
    async fn a_tab_that_has_read_the_question_can_answer_it() {
        let mut session = session_with_a_question();
        let answer = session_answer();
        // A page load shows the question; the session starts its own delay.
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            d.visible(TAB_A).await;
        })
        .await;
        // Time passes: the session's delay is the real one.
        session.state.scope_grant.as_mut().unwrap().shown_at =
            Instant::now() - GRANT_ARMING_DELAY * 2;
        // Another page load shows it again, long enough, and answers.
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            d.visible(TAB_A).await;
            assert_eq!(d.grant_once_armed(TAB_A, &answer).await, Ok(()));
        })
        .await;
        assert!(session.state.scope_grant.is_none(), "the answer was taken");
    }

    /// A tool approval is held to the same rule (R-GUI.6): a tab that has not
    /// reported it on screen cannot approve the call, and rejecting never
    /// waits.
    #[tokio::test]
    async fn a_tool_approval_is_granted_only_from_a_tab_that_showed_it() {
        fn asked() -> Session {
            let mut session = session_with_a_question();
            session.state.scope_grant = None;
            session.state.request_approval(
                ahma_tui::state::ApprovalGate::new("op1", "list_dir", "list the folder"),
                None,
            );
            session
        }
        let answer = |answer| WireIntent::AnswerToolApproval {
            op_id: "op1".into(),
            answer,
        };
        let shown = || WireReport::GateVisible {
            decision_id: "op1".into(),
        };

        let mut session = asked();
        // However long ago the session raised it.
        session.state.approval.as_mut().unwrap().shown_at = Instant::now() - GRANT_ARMING_DELAY * 2;
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            assert_eq!(
                d.intent(TAB_A, answer(WireToolAnswer::Once)).await,
                Err(IntentError::NotArmed),
                "never shown to this tab"
            );
            d.report(TAB_A, shown()).await;
            assert_eq!(
                d.intent(TAB_A, answer(WireToolAnswer::Once)).await,
                Err(IntentError::NotArmed),
                "shown a moment ago"
            );
        })
        .await;
        assert!(session.state.approval.is_some(), "nothing was approved");

        // Time passes: the session's own delay is the real one.
        session.state.approval.as_mut().unwrap().shown_at = Instant::now() - GRANT_ARMING_DELAY * 2;
        run(&mut session, |d, _| async move {
            use ahma_common::timeouts::{TestTimeouts, TimeoutCategory};
            d.open(TAB_A).await;
            d.report(TAB_A, shown()).await;
            let deadline = Instant::now() + TestTimeouts::get(TimeoutCategory::Quick);
            loop {
                match d.intent(TAB_A, answer(WireToolAnswer::Once)).await {
                    Err(IntentError::NotArmed) if Instant::now() < deadline => {
                        tokio::time::sleep(TestTimeouts::poll_interval() / 10).await;
                    }
                    other => break assert_eq!(other, Ok(())),
                }
            }
        })
        .await;
        assert!(session.state.approval.is_none(), "read, so it was approved");

        let mut session = asked();
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            assert_eq!(
                d.intent(TAB_A, answer(WireToolAnswer::Reject)).await,
                Ok(())
            );
        })
        .await;
        assert!(
            session.state.approval.is_none(),
            "rejecting is taken at once"
        );
    }

    /// A saved answer is not this surface's to give, whoever asks and however
    /// long it was read.
    #[tokio::test]
    async fn a_saved_answer_is_refused_whatever_the_tab_has_seen() {
        let mut session = session_with_a_question();
        let saving = saving_answer();
        let (mut frontend, handles) = WebFrontend::new();
        frontend.arming = Duration::ZERO;
        let driver = Driver {
            inputs: handles.inputs,
        };
        let drive = async move {
            driver.open(TAB_A).await;
            driver.visible(TAB_A).await;
            assert_eq!(
                driver.grant(TAB_A, &saving).await,
                Err(IntentError::NotAllowed)
            );
            // And one the question does not offer is refused by name.
            assert_eq!(
                driver.grant(TAB_A, "root-forever").await,
                Err(IntentError::NotOffered)
            );
            // A question that is not the one asked is stale.
            assert_eq!(
                driver
                    .intent(
                        TAB_A,
                        WireIntent::AnswerScopeGrant {
                            decision_id: "ghost".into(),
                            option: "deny".into()
                        }
                    )
                    .await,
                Err(IntentError::Stale)
            );
        };
        let (result, ()) = tokio::join!(run_session(&mut session, &mut frontend), drive);
        result.unwrap();
        assert!(session.state.scope_grant.is_some());
    }

    // ── an answer that is saved ─────────────────────────────────────────────
    //
    // These call the frontend as the session's loop does, with no loop
    // running, so nothing here waits: a tab's standing is set back in time
    // where a test needs the arming delay to have passed, and left as it is
    // where the delay must not have.

    /// Long enough ago for the arming delay to have passed.
    fn long_ago() -> Instant {
        Instant::now() - GRANT_ARMING_DELAY * 2
    }

    /// A frontend with tabs A and B open, as after their streams opened.
    fn frontend_with_two_tabs() -> (WebFrontend, WebHandles) {
        let (mut frontend, handles) = WebFrontend::new();
        frontend.tabs.entry(TAB_A).or_default();
        frontend.tabs.entry(TAB_B).or_default();
        (frontend, handles)
    }

    /// A session over a private test home with a question of every kind, none
    /// shown to a tab yet: the scope question `q` on top, then the web
    /// question `w`, the github.com link question whose id is returned, and
    /// the tool approval `op1`. With `may_save` it may give an answer that is
    /// saved, which no session of this crate may yet (SPEC R-GUI.16); what it
    /// saves goes to the test home and to the workspace returned with it.
    fn session_with_every_question(
        may_save: bool,
    ) -> ((tempfile::TempDir, tempfile::TempDir), Session, String) {
        let (home, mut session, link_id) = session_with_a_link_question();
        let workspace = tempfile::tempdir().unwrap();
        let state = &mut session.state;
        state.caps.persistent_answers = may_save;
        state.workspace = workspace.path().display().to_string();
        state.scope_grant = session_with_a_question().state.scope_grant.take();

        let mut web = ahma_tui::state::WebApprovalGate::from_request(
            ahma_common::web_approval::WebApprovalRequest {
                decision_id: "w".into(),
                domain: "example.com".into(),
                url: "https://example.com/x".into(),
                tool: Some("fetch_webpage".into()),
            },
        );
        web.restart_arming(true);
        state.web_approval = Some(web);

        let mut tool = ahma_tui::state::ApprovalGate::new("op1", "list_dir", "list the folder");
        tool.awaiting_presentation = true;
        state.approval = Some(tool);
        ((home, workspace), session, link_id)
    }

    fn scope_answer(option: &str) -> WireIntent {
        WireIntent::AnswerScopeGrant {
            decision_id: "q".into(),
            option: option.into(),
        }
    }

    fn web_always() -> WireIntent {
        WireIntent::AnswerWebApproval {
            decision_id: "w".into(),
            answer: WireWebAnswer::Always,
        }
    }

    fn tool_always() -> WireIntent {
        WireIntent::AnswerToolApproval {
            op_id: "op1".into(),
            answer: WireToolAnswer::Always,
        }
    }

    /// Every answer that is saved, of every question in
    /// [`session_with_every_question`].
    fn saving_answers(link_id: &str) -> Vec<WireIntent> {
        let mut all: Vec<WireIntent> =
            ahma_common::grant_prompt::options_for(GrantReason::StderrHeuristic)
                .into_iter()
                .filter(|o| o.decision.tier().is_persistent() && o.decision.access().is_some())
                .map(|o| scope_answer(o.value))
                .collect();
        assert!(all.len() >= 2, "always and a 24-hour lease");
        all.push(web_always());
        all.extend(
            [
                WireLinkAnswer::AlwaysSiteThisRepo,
                WireLinkAnswer::AlwaysSiteAllRepos,
                WireLinkAnswer::AlwaysDomainThisRepo,
                WireLinkAnswer::AlwaysAnyThisRepo,
            ]
            .map(|answer| link_answer(link_id, answer)),
        );
        all.push(tool_always());
        all
    }

    /// `tab` has had the question `id` in front of it for longer than the
    /// arming delay, and the session's own delay has passed too.
    fn read(frontend: &mut WebFrontend, session: &mut Session, tab: TabId, id: &str) {
        frontend.report(
            tab,
            WireReport::GateVisible {
                decision_id: id.into(),
            },
            session,
        );
        let edge = frontend.tabs.get_mut(&tab).expect("the tab is open");
        edge.visible_since.insert(id.into(), long_ago());
        let state = &mut session.state;
        if let Some(gate) = state.scope_grant.as_mut().filter(|g| g.decision_id == id) {
            gate.shown_at = long_ago();
        }
        if let Some(gate) = state.web_approval.as_mut().filter(|g| g.decision_id == id) {
            gate.shown_at = long_ago();
        }
        if let Some(gate) = state.link_ask.as_mut().filter(|g| g.decision_id == id) {
            gate.shown_at = long_ago();
        }
        if let Some(gate) = state.approval.as_mut().filter(|g| g.op_id == id) {
            gate.shown_at = long_ago();
        }
    }

    /// `tab` reports whether the text of the open step of `id` is on screen.
    fn line(frontend: &mut WebFrontend, session: &mut Session, tab: TabId, id: &str, on: bool) {
        frontend.report(
            tab,
            WireReport::GateSaveLine {
                decision_id: id.into(),
                visible: on,
            },
            session,
        );
    }

    /// `tab`'s report of the step's text was made longer ago than the arming
    /// delay.
    fn line_read(frontend: &mut WebFrontend, tab: TabId) {
        let edge = frontend.tabs.get_mut(&tab).expect("the tab is open");
        let shown = edge.save_line_since.as_mut();
        shown.expect("the tab reported the step's text").1 = long_ago();
    }

    /// `tab`'s report of the step's text is as fresh as one can be: however
    /// slowly a test runs, the arming delay has not passed since it.
    fn line_just_shown(frontend: &mut WebFrontend, tab: TabId) {
        let edge = frontend.tabs.get_mut(&tab).expect("the tab is open");
        let shown = edge.save_line_since.as_mut();
        shown.expect("the tab reported the step's text").1 = Instant::now() + GRANT_ARMING_DELAY;
    }

    /// SPEC R-GUI.9: an answer that is saved is refused here, before the
    /// controller is called, for a session that may not save. That is every
    /// saving answer of every kind of question, from a tab that has read the
    /// question and from one that never saw it: the refusal says nothing
    /// about timing. Nothing in the session changes and no step opens. The
    /// controller refuses the same answers when it is called directly
    /// (`every_saving_answer_is_named_once_and_refused_where_the_session_may_not_save`
    /// in `ahma_tui::controller`).
    #[test]
    fn a_saving_answer_of_every_kind_is_refused_before_the_controller_is_asked() {
        let (_dirs, mut session, link_id) = session_with_every_question(false);
        let (mut frontend, _handles) = frontend_with_two_tabs();
        for id in ["q", "w", link_id.as_str(), "op1"] {
            read(&mut frontend, &mut session, TAB_A, id);
        }
        let saving = saving_answers(&link_id);
        for wire in &saving {
            assert_eq!(
                may_give(&session.state, &to_intent(wire.clone())),
                Err(IntentError::NotAllowed),
                "{wire:?}"
            );
            for tab in [TAB_A, TAB_B] {
                assert_eq!(
                    frontend.intent(tab, wire.clone(), &mut session),
                    Err(IntentError::NotAllowed),
                    "{wire:?} from {tab:?}"
                );
            }
        }
        let state = &session.state;
        assert_eq!(controller::save_step(state), None, "no step opened");
        let scope = state.scope_grant.as_ref().expect("still asked");
        assert!(scope.save_line_for.is_none() && !scope.show_detail);
        assert!(!state.web_approval.as_ref().unwrap().confirm_always);
        assert_eq!(state.link_ask.as_ref().unwrap().confirm, None);
        assert!(!state.approval.as_ref().unwrap().confirm_always);

        // An answer that saves nothing is still this session's to give.
        assert_eq!(
            may_give(&session.state, &to_intent(scope_answer(&session_answer()))),
            Ok(())
        );
        // And the refusal is for what the session may do, not for the answer:
        // the same answers pass here in a session that may save.
        session.state.caps.persistent_answers = true;
        for wire in saving {
            assert_eq!(
                may_give(&session.state, &to_intent(wire.clone())),
                Ok(()),
                "{wire:?}"
            );
        }
    }

    /// SPEC R-GUI.16: the tab that saves is the tab that was shown what the
    /// answer writes, after the step opened, and a moment before. The first
    /// press opens the step and saves nothing; a second press at once, as a
    /// double-click makes, saves nothing; neither does one in the moment the
    /// text is reported, nor one from a tab that read the question and never
    /// showed the step.
    #[test]
    fn a_saved_answer_needs_this_tab_to_have_shown_its_text_for_the_delay() {
        let (_dirs, mut session, _) = session_with_every_question(true);
        let (mut frontend, _handles) = frontend_with_two_tabs();
        let saving = scope_answer(&saving_answer());
        read(&mut frontend, &mut session, TAB_A, "q");
        read(&mut frontend, &mut session, TAB_B, "q");

        // Reported before any answer was pressed: it is about no step.
        line(&mut frontend, &mut session, TAB_A, "q", true);
        assert!(frontend.tabs[&TAB_A].save_line_since.is_none());

        assert_eq!(
            frontend.intent(TAB_A, saving.clone(), &mut session),
            Err(IntentError::NeedsConfirm),
            "the first press opens the step"
        );
        assert!(controller::save_step(&session.state).is_some());
        assert_eq!(
            frontend.intent(TAB_A, saving.clone(), &mut session),
            Err(IntentError::SaveLineNotRead),
            "at once again, as a double-click does"
        );

        line(&mut frontend, &mut session, TAB_A, "q", true);
        let told = |session: &Session| {
            let gate = session.state.scope_grant.as_ref().expect("still asked");
            gate.view.get().save_line_visible
        };
        assert!(told(&session), "the session has the report");
        line_just_shown(&mut frontend, TAB_A);
        assert_eq!(
            frontend.intent(TAB_A, saving.clone(), &mut session),
            Err(IntentError::SaveLineNotRead),
            "shown this moment is not read yet"
        );

        line_read(&mut frontend, TAB_A);
        assert_eq!(
            frontend.intent(TAB_B, saving.clone(), &mut session),
            Err(IntentError::SaveLineNotRead),
            "B read the question and never showed the step's text"
        );
        assert!(session.state.scope_grant.is_some(), "nothing was saved");

        assert_eq!(frontend.intent(TAB_A, saving, &mut session), Ok(()));
        assert!(session.state.scope_grant.is_none(), "saved by the tab");
    }

    /// SPEC R-GUI.16: the same two steps save `always` for a web host, a
    /// lasting answer to a link question and always-allow for a tool. A
    /// report that the text left the screen takes the earlier one back, and
    /// so does the question leaving the tab; another lasting answer opens its
    /// own step, and what the tab showed for the first does not count for it.
    #[test]
    fn a_tab_that_showed_the_steps_text_saves_every_kind_of_answer() {
        let (_dirs, mut session, link_id) = session_with_every_question(true);
        session.state.scope_grant = None;
        let (mut frontend, _handles) = frontend_with_two_tabs();
        let not_read = Err(IntentError::SaveLineNotRead);
        let opened = Err(IntentError::NeedsConfirm);

        // A web host.
        read(&mut frontend, &mut session, TAB_A, "w");
        assert_eq!(frontend.intent(TAB_A, web_always(), &mut session), opened);
        line(&mut frontend, &mut session, TAB_A, "w", true);
        line_read(&mut frontend, TAB_A);
        line(&mut frontend, &mut session, TAB_A, "w", false);
        assert_eq!(
            frontend.intent(TAB_A, web_always(), &mut session),
            not_read,
            "scrolled away again"
        );
        line(&mut frontend, &mut session, TAB_A, "w", true);
        line_read(&mut frontend, TAB_A);
        frontend.report(
            TAB_A,
            WireReport::GateHidden {
                decision_id: "w".into(),
            },
            &mut session,
        );
        assert!(frontend.tabs[&TAB_A].save_line_since.is_none());
        read(&mut frontend, &mut session, TAB_A, "w");
        assert_eq!(
            frontend.intent(TAB_A, web_always(), &mut session),
            not_read,
            "the question left the tab, and its step with it"
        );
        line(&mut frontend, &mut session, TAB_A, "w", true);
        line_read(&mut frontend, TAB_A);
        assert_eq!(frontend.intent(TAB_A, web_always(), &mut session), Ok(()));
        assert!(session.state.web_approval.is_none(), "saved");

        // A link: the step is for one answer.
        let this_repo = || link_answer(&link_id, WireLinkAnswer::AlwaysSiteThisRepo);
        let all_repos = || link_answer(&link_id, WireLinkAnswer::AlwaysSiteAllRepos);
        read(&mut frontend, &mut session, TAB_A, &link_id);
        assert_eq!(frontend.intent(TAB_A, this_repo(), &mut session), opened);
        line(&mut frontend, &mut session, TAB_A, &link_id, true);
        line_read(&mut frontend, TAB_A);
        assert_eq!(
            frontend.intent(TAB_A, all_repos(), &mut session),
            opened,
            "another lasting answer opens its own step"
        );
        assert!(
            frontend.tabs[&TAB_A].save_line_since.is_none(),
            "what was shown was the first answer's text"
        );
        assert_eq!(frontend.intent(TAB_A, all_repos(), &mut session), not_read);
        assert!(session.state.link_ask.is_some(), "nothing was saved");
        line(&mut frontend, &mut session, TAB_A, &link_id, true);
        line_read(&mut frontend, TAB_A);
        assert_eq!(frontend.intent(TAB_A, all_repos(), &mut session), Ok(()));
        assert!(session.state.link_ask.is_none(), "saved");

        // A tool, known by its operation's id.
        read(&mut frontend, &mut session, TAB_A, "op1");
        assert_eq!(frontend.intent(TAB_A, tool_always(), &mut session), opened);
        assert_eq!(
            frontend.intent(TAB_A, tool_always(), &mut session),
            not_read
        );
        line(&mut frontend, &mut session, TAB_A, "op1", true);
        line_read(&mut frontend, TAB_A);
        assert_eq!(frontend.intent(TAB_A, tool_always(), &mut session), Ok(()));
        assert!(session.state.approval.is_none(), "saved");
        assert!(
            session
                .state
                .log
                .iter()
                .any(|l| l.message.contains("Always allowing tool 'list_dir'")),
            "the answer was written"
        );
    }

    /// SPEC R-GUI.16: the session is told the step's text is on screen while
    /// any tab shows it, so a tab that stops showing it does not take back
    /// what another still shows; a tab that closes shows nothing; and a
    /// question that takes the screen again has no step, so no tab's report
    /// of one is kept.
    #[test]
    fn the_session_is_told_the_text_is_shown_while_any_tab_shows_it() {
        let (_dirs, mut session, _) = session_with_every_question(true);
        session.state.scope_grant = None;
        let (mut frontend, _handles) = frontend_with_two_tabs();
        read(&mut frontend, &mut session, TAB_A, "w");
        read(&mut frontend, &mut session, TAB_B, "w");
        assert_eq!(
            frontend.intent(TAB_A, web_always(), &mut session),
            Err(IntentError::NeedsConfirm)
        );
        let told = |session: &Session| {
            let gate = session.state.web_approval.as_ref().expect("still asked");
            gate.save_line_shown
        };

        line(&mut frontend, &mut session, TAB_A, "w", true);
        line(&mut frontend, &mut session, TAB_B, "w", true);
        assert!(told(&session));
        line(&mut frontend, &mut session, TAB_B, "w", false);
        assert!(told(&session), "A still shows it");
        frontend
            .handle_input(WebInput::TabClosed(TAB_A), &mut session)
            .unwrap();
        assert!(!told(&session), "nobody shows it now");

        line(&mut frontend, &mut session, TAB_B, "w", true);
        assert!(told(&session));
        assert!(frontend.tabs[&TAB_B].save_line_since.is_some());
        // The question takes the screen again: its step is gone.
        let gate = session.state.web_approval.as_mut().unwrap();
        gate.restart_arming(true);
        frontend.flush(&session.state);
        assert!(frontend.tabs[&TAB_B].save_line_since.is_none());
    }

    // ── a link a hooked command was refused ─────────────────────────────────

    /// A browser session over a private test home where a hooked command run by
    /// this (live) process, standing in for the harness, was refused a
    /// github.com link: the question is on screen, unshown, read from the
    /// records as a connected session reads them. Returns the home and the
    /// question's id.
    fn session_with_a_link_question() -> (tempfile::TempDir, Session, String) {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: nextest runs each test in its own process.
        unsafe { std::env::set_var("AHMA_TEST_HOME", home.path()) };
        ahma_common::harness_asks::record_link_refusal(
            &ahma_common::harness_asks::default_dir().unwrap(),
            &home.path().join("ws"),
            ahma_common::harness_asks::LinkRefusal {
                host: "github.com".into(),
                shown: "https://github.com/o/r/pull/12".into(),
                local: false,
                outside_egress: false,
                at: ahma_common::session_grants::now_secs(),
                harness_pid: Some(std::process::id()),
                command_digest: Some(ahma_common::harness_asks::CommandDigest::of(
                    "gh pr view 12 --web",
                )),
            },
        )
        .unwrap();
        let mut asks = ahma_tui::harness_asks::pending_links();
        assert_eq!(asks.len(), 1, "{asks:?}");
        let mut gate = ahma_tui::state::LinkAskGate::from_ask(asks.remove(0));
        gate.restart_arming(true);
        let id = gate.decision_id.clone();
        let mut session = session_with_a_question();
        session.state.scope_grant = None;
        session.state.link_ask = Some(gate);
        (home, session, id)
    }

    fn link_answer(id: &str, answer: WireLinkAnswer) -> WireIntent {
        WireIntent::AnswerLinkAsk {
            decision_id: id.into(),
            answer,
        }
    }

    /// The session's own arming delay has passed (the tab's is set to none).
    fn long_shown(session: &mut Session) {
        session.state.link_ask.as_mut().unwrap().shown_at = Instant::now() - GRANT_ARMING_DELAY * 2;
    }

    /// SPEC R-LINK.4, R-LINK.6, R-GUI.6, R-GUI.7: a tab that has had the link
    /// question in front of it — across the publishing of the view that drew
    /// it — can allow the site for this session: the hook-side session grant,
    /// given by `web`, and the refusal settled so neither this surface nor the
    /// harness dialog asks it again.
    #[test]
    fn a_tab_that_has_read_a_link_question_can_allow_its_site_for_this_session() {
        use ahma_common::permissions::{AuditAction, GrantKind, GrantTier};
        let (home, mut session, id) = session_with_a_link_question();
        let (mut frontend, _handles) = WebFrontend::new();
        frontend.arming = Duration::ZERO;
        frontend.tabs.entry(TAB_A).or_default();
        let session_answer = || link_answer(&id, WireLinkAnswer::Session);
        assert_eq!(
            frontend.intent(TAB_A, session_answer(), &mut session),
            Err(IntentError::NotArmed),
            "never shown to this tab"
        );
        frontend.report(
            TAB_A,
            WireReport::GateVisible {
                decision_id: id.clone(),
            },
            &mut session,
        );
        // The view is published between the report and the answer.
        frontend.flush(&session.state);
        long_shown(&mut session);
        assert_eq!(
            frontend.intent(TAB_A, session_answer(), &mut session),
            Ok(())
        );
        assert!(session.state.link_ask.is_none(), "answered");
        assert!(
            ahma_tui::harness_asks::pending_links().is_empty(),
            "settled: not asked again here or in the harness dialog"
        );
        let grants = ahma_common::open_url::active_sessions(
            &ahma_common::open_url::session_dir().unwrap(),
            ahma_common::session_grants::now_secs(),
            &|pid| pid == std::process::id(),
        );
        assert_eq!(grants.len(), 1, "{grants:?}");
        assert!(grants[0].covers("github.com", &home.path().join("ws")));
        assert_eq!(grants[0].granted_by.as_str(), Some("web"));
        let audited: Vec<_> = ahma_common::permissions::read_audit_entries(
            &home.path().join(".ahma").join("permissions-audit.jsonl"),
        )
        .into_iter()
        .filter(|e| e.kind == GrantKind::OpenUrl)
        .map(|e| (e.action, e.tier, e.surface))
        .collect();
        assert_eq!(
            audited,
            [(AuditAction::Grant, GrantTier::Session, Some("web".into()))]
        );
    }

    /// SPEC R-GUI.6: reading a link question is per tab, as for every
    /// question — one that never showed it cannot allow it because another
    /// did — and denying never waits; a deny is remembered for the harness's
    /// session (R-LINK.6).
    #[test]
    fn a_tab_that_never_showed_a_link_question_cannot_allow_it_but_can_deny_it() {
        let (_home, mut session, id) = session_with_a_link_question();
        let (mut frontend, _handles) = WebFrontend::new();
        frontend.arming = Duration::ZERO;
        frontend.tabs.entry(TAB_A).or_default();
        frontend.tabs.entry(TAB_B).or_default();
        frontend.report(
            TAB_A,
            WireReport::GateVisible {
                decision_id: id.clone(),
            },
            &mut session,
        );
        frontend.flush(&session.state);
        long_shown(&mut session);
        assert_eq!(
            frontend.intent(
                TAB_B,
                link_answer(&id, WireLinkAnswer::Session),
                &mut session
            ),
            Err(IntentError::NotArmed),
            "B never showed it"
        );
        assert!(session.state.link_ask.is_some());
        assert_eq!(
            frontend.intent(TAB_B, link_answer(&id, WireLinkAnswer::Deny), &mut session),
            Ok(())
        );
        assert!(session.state.link_ask.is_none());
        let asks = ahma_common::harness_asks::load_all(
            &ahma_common::harness_asks::default_dir().unwrap(),
            ahma_common::session_grants::now_secs(),
        );
        assert!(
            asks.iter()
                .any(|a| ahma_common::harness_asks::link_denied_for(
                    a,
                    Some(std::process::id()),
                    "github.com"
                )),
            "denied for the harness's session"
        );
    }

    /// Text typed into chat reaches the controller, which refuses what this
    /// surface may not do: a host command and a command outside its list.
    #[tokio::test]
    async fn text_that_asks_for_more_than_this_surface_may_do_is_refused_by_the_controller() {
        let mut session = session_with_a_question();
        session.state.scope_grant = None;
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            for text in [
                "!touch /tmp/escaped",
                "/setup set tools.timeout_secs 1",
                "/quit",
            ] {
                assert_eq!(
                    d.intent(TAB_A, WireIntent::Submit { text: text.into() })
                        .await,
                    Ok(()),
                    "accepted as text, answered with a notice"
                );
            }
        })
        .await;
        assert!(session.state.windows.is_empty(), "no command ran");
        assert!(!session.state.should_quit);
        let notices = session
            .state
            .chat
            .entries()
            .iter()
            .filter(|e| matches!(e, ahma_tui::state::ChatEntry::Assistant { content, .. }
                if content.contains("not available here") || content.contains("outside the sandbox")))
            .count();
        assert_eq!(notices, 3, "each was refused where it was parsed");
    }

    /// In ahma's own window a typed `!` runs in the host shell (SPEC R-DESK.4),
    /// and says where its output is, since the page has no pane of its own
    /// for it. What the window does not run is still refused where it is
    /// parsed.
    #[tokio::test]
    async fn in_the_window_a_typed_bang_runs_and_what_it_cannot_show_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::new("http://127.0.0.1:9", "HTTP", true);
        state.surface = ahma_common::hub::Surface::Desktop;
        state.caps = crate::policy::desktop_capabilities();
        state.workspace = dir.path().display().to_string();
        let mut session = Session::detached(state);
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            for text in ["!echo from the window", "/setup", "/quit"] {
                assert_eq!(
                    d.intent(TAB_A, WireIntent::Submit { text: text.into() })
                        .await,
                    Ok(())
                );
            }
        })
        .await;
        let windows = &session.state.windows;
        assert_eq!(windows.len(), 1, "the command ran");
        assert_eq!(windows[0].command, "echo from the window");
        assert_eq!(windows[0].runner, ahma_tui::state::WindowRunner::Host);
        assert!(!session.state.should_quit);
        let said = |needle: &str| {
            session
                .state
                .chat
                .entries()
                .iter()
                .filter(|e| {
                    matches!(e, ahma_tui::state::ChatEntry::Assistant { content, .. }
                        if content.contains(needle))
                })
                .count()
        };
        assert_eq!(said("outside the sandbox"), 1, "it says what it did");
        assert_eq!(said("work list"), 1, "and where the output is");
        assert_eq!(said("not available here"), 2, "/setup and /quit");
    }

    /// The published `dialog` region, as the page is sent it.
    fn dialog_json(published: &Published) -> String {
        published
            .regions
            .iter()
            .find(|r| r.name == "dialog")
            .map(|r| r.json.clone())
            .unwrap_or_default()
    }

    /// Wait, within a bound, for the published `dialog` region to be what
    /// `wanted` says, and return it. Publishing is throttled, so what an
    /// intent changed is not yet on the wire when the intent is answered.
    async fn dialog_region(
        published: &mut watch::Receiver<Arc<Published>>,
        wanted: impl Fn(&str) -> bool,
    ) -> String {
        use ahma_common::timeouts::{TestTimeouts, TimeoutCategory};
        let shown = tokio::time::timeout(
            TestTimeouts::get(TimeoutCategory::Quick),
            published.wait_for(|p| wanted(&dialog_json(p))),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .map(|shown| dialog_json(&shown));
        shown.unwrap_or_else(|| {
            panic!(
                "the dialog region never became what was waited for: {}",
                dialog_json(&published.borrow())
            )
        })
    }

    /// In ahma's own window `/connect` opens its first step as a dialog the
    /// page is sent, with the session's line above the rows, and the page
    /// chooses in it and closes it by name (SPEC R-DESK.4). In a browser
    /// session the same text is still refused where it is parsed, by the
    /// controller (R-GUI.9): nothing opens, and the conversation says why.
    #[tokio::test]
    async fn connect_opens_in_the_window_and_is_refused_in_a_browser() {
        use ahma_tui::state::ModalState;
        let connect = || WireIntent::Submit {
            text: "/connect".into(),
        };

        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::new("http://127.0.0.1:9", "HTTP", true);
        state.surface = ahma_common::hub::Surface::Desktop;
        state.caps = crate::policy::desktop_capabilities();
        state.workspace = dir.path().display().to_string();
        let mut session = Session::detached(state);
        run(&mut session, |d, mut published| async move {
            d.open(TAB_A).await;
            assert_eq!(d.intent(TAB_A, connect()).await, Ok(()));
            let step =
                dialog_region(&mut published, |json| json.contains(r#""id":"connect""#)).await;
            assert!(step.contains("step 1/2"), "{step}");
            assert!(
                step.contains("never typed here or stored"),
                "the session's line is sent: {step}"
            );
            assert!(step.contains("Ollama"), "and the rows: {step}");

            assert_eq!(
                d.intent(
                    TAB_A,
                    WireIntent::ChooseInDialog {
                        id: "connect".into(),
                        value: "a provider nobody offered".into(),
                    },
                )
                .await,
                Err(IntentError::NotOffered)
            );
            assert_eq!(
                d.intent(TAB_A, WireIntent::CloseDialog { id: "model".into() })
                    .await,
                Err(IntentError::Stale),
                "a close meant for another dialog"
            );
            assert_eq!(
                d.intent(
                    TAB_A,
                    WireIntent::CloseDialog {
                        id: "connect".into()
                    }
                )
                .await,
                Ok(())
            );
            dialog_region(&mut published, |json| json == r#"{"open":null}"#).await;
        })
        .await;
        assert!(matches!(session.state.modal, ModalState::None));
        assert!(session.state.setup_pending.is_none());
        assert!(
            session.state.llm_selection.is_none(),
            "closing chose nothing"
        );

        let mut state = AppState::new("http://127.0.0.1:9", "HTTP", true);
        state.surface = ahma_common::hub::Surface::Web;
        state.caps = crate::policy::capabilities();
        let mut session = Session::detached(state);
        run(&mut session, |d, _| async move {
            d.open(TAB_A).await;
            assert_eq!(
                d.intent(TAB_A, connect()).await,
                Ok(()),
                "accepted as text, answered with a notice"
            );
        })
        .await;
        assert!(
            matches!(session.state.modal, ModalState::None),
            "nothing opened"
        );
        assert_eq!(project::dialog(&session.state).open, None);
        assert!(
            session.state.chat.entries().iter().any(|e| {
                matches!(e, ahma_tui::state::ChatEntry::Assistant { content, .. }
                    if content.contains("`/connect` is not available here"))
            }),
            "refused where it was parsed"
        );
    }

    /// A dialog a command opened reaches the page as its own region, and the
    /// page closes it by name: a close meant for another is stale.
    #[tokio::test]
    async fn a_dialog_is_published_and_closed_by_the_page() {
        let mut session = session_with_a_question();
        session.state.scope_grant = None;
        session.state.modal = ahma_tui::state::ModalState::Help;
        let (_, published) = run(&mut session, |d, published| async move {
            d.open(TAB_A).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let dialog = |p: &Published| {
                p.regions
                    .iter()
                    .find(|r| r.name == "dialog")
                    .expect("a dialog region")
                    .json
                    .clone()
            };
            let open = dialog(&published.borrow());
            assert!(open.contains(r#""id":"help""#), "{open}");

            assert_eq!(
                d.intent(TAB_A, WireIntent::CloseDialog { id: "intro".into() })
                    .await,
                Err(IntentError::Stale)
            );
            assert_eq!(
                d.intent(TAB_A, WireIntent::CloseDialog { id: "help".into() })
                    .await,
                Ok(())
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(dialog(&published.borrow()), r#"{"open":null}"#);
        })
        .await;
        assert!(matches!(
            session.state.modal,
            ahma_tui::state::ModalState::None
        ));
        drop(published);
    }

    /// What is published is the projection, with a revision spent only when a
    /// region differs, and each region says when it last changed.
    #[tokio::test]
    async fn the_view_is_published_and_a_revision_is_spent_only_on_change() {
        let mut session = session_with_a_question();
        let (_, published) = run(&mut session, |d, published| async move {
            d.open(TAB_A).await;
            // A moment for the first presentation.
            tokio::time::sleep(Duration::from_millis(80)).await;
            let first = published.borrow().clone();
            assert!(first.rev >= 1);
            let names: Vec<_> = first.regions.iter().map(|r| r.name).collect();
            assert_eq!(
                names,
                [
                    "header", "work", "chat", "log", "gates", "commands", "dialog", "tools"
                ]
            );
            let gates = &first
                .regions
                .iter()
                .find(|r| r.name == "gates")
                .unwrap()
                .json;
            assert!(gates.contains(r#""kind":"scope""#) && gates.contains(r#""decision_id":"q""#));

            // Nothing changed: no new revision.
            let _ = d.intent(TAB_A, WireIntent::ToggleProjectFilter {}).await;
            let _ = d.intent(TAB_A, WireIntent::ToggleProjectFilter {}).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            let steady = published.borrow().clone();
            // Toggling twice returned to where it was.
            assert_eq!(
                steady.regions.iter().find(|r| r.name == "gates"),
                first.regions.iter().find(|r| r.name == "gates"),
            );

            // Answering changes the gates region and only what it touches.
            assert_eq!(d.grant(TAB_A, "deny").await, Ok(()));
            tokio::time::sleep(Duration::from_millis(80)).await;
            let after = published.borrow().clone();
            assert!(after.rev > steady.rev);
            let gates_after = after.regions.iter().find(|r| r.name == "gates").unwrap();
            assert_eq!(
                gates_after.changed, after.rev,
                "gates changed at this revision"
            );
            assert!(gates_after.json.contains(r#""top":null"#));
            let header = after.regions.iter().find(|r| r.name == "header").unwrap();
            assert!(header.changed < after.rev, "the header did not change");
        })
        .await;
        assert!(published.borrow().rev >= 2);
    }

    /// The session subscribes to the hub only while a tab is open, keeps the
    /// subscription across a reload, and lets it go when nobody is back
    /// (SPEC R-GUI.8).
    #[tokio::test]
    async fn the_session_is_attended_only_while_a_tab_is_open() {
        let mut session = session_with_a_question();
        session.state.scope_grant = None;
        assert!(!session.is_attended());
        let (mut frontend, handles) = WebFrontend::new();
        frontend.grace = Duration::from_millis(60);
        let driver = Driver {
            inputs: handles.inputs.clone(),
        };
        let inputs = handles.inputs;
        let drive = async move {
            driver.open(TAB_A).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            // A reload: the stream closes and another opens at once.
            inputs.send(WebInput::TabClosed(TAB_A)).await.unwrap();
            driver.open(TAB_B).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            // Still attended: a tab is open, however long the grace.
            inputs.send(WebInput::TabClosed(TAB_B)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let (result, ()) = tokio::join!(run_session(&mut session, &mut frontend), drive);
        result.unwrap();
        assert!(
            !session.is_attended(),
            "nobody has been watching for longer than the grace"
        );
    }

    #[tokio::test]
    async fn a_session_with_a_tab_open_is_attended() {
        let mut session = session_with_a_question();
        session.state.scope_grant = None;
        let (mut frontend, handles) = WebFrontend::new();
        let driver = Driver {
            inputs: handles.inputs,
        };
        let drive = async move {
            driver.open(TAB_A).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
        };
        let (result, ()) = tokio::join!(run_session(&mut session, &mut frontend), drive);
        result.unwrap();
        assert!(session.is_attended(), "a tab is open when the loop ends");
    }

    /// An intent is the controller's, field for field.
    #[test]
    fn a_wire_intent_becomes_the_controllers() {
        assert_eq!(
            to_intent(WireIntent::CancelOp {
                id: "o".into(),
                instance: Some("i".into())
            }),
            Intent::CancelOp {
                op: OpKey {
                    id: "o".into(),
                    instance_id: Some("i".into())
                }
            }
        );
        assert_eq!(
            to_intent(WireIntent::AnswerToolApproval {
                op_id: "o".into(),
                answer: WireToolAnswer::Once
            }),
            Intent::AnswerToolApproval {
                op_id: "o".into(),
                answer: ToolAnswer::Once
            }
        );
        // An answer that is saved is the controller's saving answer.
        assert_eq!(
            to_intent(tool_always()),
            Intent::AnswerToolApproval {
                op_id: "op1".into(),
                answer: ToolAnswer::Always
            }
        );
        assert_eq!(
            to_intent(web_always()),
            Intent::AnswerWebApproval {
                decision_id: "w".into(),
                answer: WebAnswer::Always
            }
        );
    }

    /// A link answer is spelled on the wire as `LinkChoice::value` spells it,
    /// and becomes the choice of that name: every answer a link question can
    /// have but "this time", which nothing waits for (SPEC R-LINK.6).
    #[test]
    fn a_link_answer_on_the_wire_is_the_choice_of_that_name() {
        for choice in LinkChoice::ALL {
            let wire = serde_json::from_value::<WireIntent>(serde_json::json!({
                "type": "answer_link_ask",
                "decision_id": "l",
                "answer": choice.value(),
            }));
            if choice == LinkChoice::Once {
                assert!(wire.is_err(), "nothing waits for \"this time\"");
                continue;
            }
            assert_eq!(
                to_intent(wire.unwrap_or_else(|e| panic!("{}: {e}", choice.value()))),
                Intent::AnswerLinkAsk {
                    decision_id: "l".into(),
                    choice
                }
            );
        }
    }
}
