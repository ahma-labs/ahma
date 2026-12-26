//! From the session's state to what the page is sent (SPEC R-GUI.4, R-GUI.5).
//!
//! Every decision about what a human sees is made here, in Rust: which answers a
//! question offers and which of them this session may give, how a reply is
//! parsed, what a path looks like. The page receives data and lays it out.
//!
//! Every string that reaches the page passes through [`clean`], which makes the
//! characters that could spoof one thing as another visible: a right-to-left
//! override in a file name reads as a different path, and a control character
//! can rewrite a line.

use crate::dto::*;
use ahma_tui::state::{AppState, ChatEntry, LogLevel, OpStatus, Operation, TurnPhase};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// How many chat entries, log lines and output lines the page is sent: what it
/// can use, bounded so a long session does not make every update large.
const LOG_LINES: usize = 300;
const OUTPUT_LINES: usize = 60;

/// Make a string safe to put in front of a human: control characters (other
/// than newline and tab) and Unicode's bidirectional and invisible formatting
/// characters are shown as `\u{…}` escapes instead of acting.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if is_spoofing(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn is_spoofing(c: char) -> bool {
    match c {
        '\n' | '\t' => false,
        // C0 and C1 controls, DEL.
        c if c.is_control() => true,
        // Bidirectional marks, embeddings, overrides and isolates.
        '\u{061C}'
        | '\u{200E}'
        | '\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2066}'..='\u{2069}' => true,
        // Zero-width and word-joining characters, the line and paragraph
        // separators, and the BOM.
        '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{2028}' | '\u{2029}' | '\u{FEFF}' => true,
        _ => false,
    }
}

// ── Markdown ─────────────────────────────────────────────────────────────────

/// A reply as blocks and spans. Raw HTML is text, an image is its alt text and
/// address, and a link is its text and address, never something to follow.
pub fn markdown(text: &str) -> Vec<Block> {
    let mut parser = Builder::default();
    for event in Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES) {
        parser.event(event);
    }
    parser.finish()
}

#[derive(Default)]
struct Builder {
    /// Blocks being built, innermost last: the document, a list item, a quote.
    stack: Vec<Vec<Block>>,
    spans: Vec<Span>,
    em: bool,
    strong: bool,
    strike: bool,
    link: Option<String>,
    link_text: String,
    code: Option<(Option<String>, String)>,
    heading: Option<u8>,
    lists: Vec<(bool, Option<u64>, Vec<Vec<Block>>)>,
    table: Option<TableParts>,
}

/// A table being read: the cells of the row in hand, and the rows before it.
#[derive(Default)]
struct TableParts {
    align: Vec<Align>,
    head: Vec<Vec<Span>>,
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
}

impl Builder {
    fn blocks(&mut self) -> &mut Vec<Block> {
        if self.stack.is_empty() {
            self.stack.push(Vec::new());
        }
        self.stack.last_mut().expect("just ensured")
    }

    fn flush_spans(&mut self) -> Vec<Span> {
        std::mem::take(&mut self.spans)
    }

    fn text(&mut self, s: &str) {
        if self.link.is_some() {
            self.link_text.push_str(s);
            return;
        }
        let s = clean(s);
        if s.is_empty() {
            return;
        }
        self.spans.push(Span::Text {
            s,
            em: self.em,
            strong: self.strong,
            strike: self.strike,
        });
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => match &mut self.code {
                Some((_, buf)) => buf.push_str(&t),
                None => self.text(&t),
            },
            Event::Code(t) => {
                if self.link.is_some() {
                    self.link_text.push_str(&t);
                } else {
                    self.spans.push(Span::Code {
                        s: clean(&t),
                        strike: self.strike,
                    });
                }
            }
            // Markup the page must never interpret is text.
            Event::Html(t) | Event::InlineHtml(t) => self.text(&t),
            Event::SoftBreak | Event::HardBreak => self.text("\n"),
            Event::Rule => self.blocks().push(Block::Rule),
            Event::TaskListMarker(done) => self.text(if done { "[x] " } else { "[ ] " }),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Emphasis => self.em = true,
            Tag::Strong => self.strong = true,
            Tag::Strikethrough => self.strike = true,
            Tag::Heading { level, .. } => {
                self.heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                })
            }
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(l) if !l.is_empty() => Some(clean(&l)),
                    _ => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => self.lists.push((start.is_some(), start, Vec::new())),
            Tag::Item => self.stack.push(Vec::new()),
            Tag::BlockQuote(_) => self.stack.push(Vec::new()),
            Tag::Table(columns) => {
                let align = columns
                    .iter()
                    .map(|column| match column {
                        Alignment::None => Align::None,
                        Alignment::Left => Align::Left,
                        Alignment::Center => Align::Center,
                        Alignment::Right => Align::Right,
                    })
                    .collect();
                self.table = Some(TableParts {
                    align,
                    ..TableParts::default()
                });
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.link = Some(clean(&dest_url));
                self.link_text.clear();
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Emphasis => self.em = false,
            TagEnd::Strong => self.strong = false,
            TagEnd::Strikethrough => self.strike = false,
            TagEnd::Paragraph => {
                let spans = self.flush_spans();
                if !spans.is_empty() {
                    self.blocks().push(Block::Para { spans });
                }
            }
            // The parser gives every row the header's number of cells, so the
            // page is never sent a ragged table.
            TagEnd::TableCell => {
                let cell = self.flush_spans();
                if let Some(table) = &mut self.table {
                    table.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.head = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(TableParts {
                    align, head, rows, ..
                }) = self.table.take()
                {
                    self.blocks().push(Block::Table { align, head, rows });
                }
            }
            TagEnd::Heading(_) => {
                let spans = self.flush_spans();
                let level = self.heading.take().unwrap_or(1);
                self.blocks().push(Block::Heading { level, spans });
            }
            TagEnd::CodeBlock => {
                if let Some((lang, text)) = self.code.take() {
                    self.blocks().push(Block::Code {
                        lang,
                        text: clean(text.trim_end_matches('\n')),
                    });
                }
            }
            TagEnd::Link | TagEnd::Image => {
                let href = self.link.take().unwrap_or_default();
                let s = clean(&std::mem::take(&mut self.link_text));
                self.spans.push(Span::Link {
                    s,
                    href,
                    strike: self.strike,
                });
            }
            TagEnd::Item => {
                // Text directly in an item (a tight list) has no paragraph.
                let spans = self.flush_spans();
                let mut item = self.stack.pop().unwrap_or_default();
                if !spans.is_empty() {
                    item.insert(0, Block::Para { spans });
                }
                if let Some(list) = self.lists.last_mut() {
                    list.2.push(item);
                }
            }
            TagEnd::List(_) => {
                if let Some((ordered, start, items)) = self.lists.pop() {
                    self.blocks().push(Block::List {
                        ordered,
                        start,
                        items,
                    });
                }
            }
            TagEnd::BlockQuote(_) => {
                let blocks = self.stack.pop().unwrap_or_default();
                self.blocks().push(Block::Quote { blocks });
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<Block> {
        let spans = self.flush_spans();
        if !spans.is_empty() {
            self.blocks().push(Block::Para { spans });
        }
        self.stack.into_iter().next().unwrap_or_default()
    }
}

// ── Regions ──────────────────────────────────────────────────────────────────

fn status_word(status: &OpStatus) -> &'static str {
    match status {
        OpStatus::Running => "running",
        OpStatus::Pending => "queued",
        OpStatus::Waiting => "waiting",
        OpStatus::Succeeded => "succeeded",
        OpStatus::Failed => "failed",
        OpStatus::Cancelled => "cancelled",
        OpStatus::Denied => "denied",
        OpStatus::Interrupted => "interrupted",
    }
}

fn access_word(access: ahma_common::config::ScopeAccess) -> &'static str {
    if access.is_write() {
        "read-write"
    } else {
        "read-only"
    }
}

pub fn header(state: &AppState) -> Header {
    let (running, queued, succeeded, failed) =
        state
            .operations
            .iter()
            .fold((0, 0, 0, 0), |(r, q, s, f), op| match op.status {
                OpStatus::Running => (r + 1, q, s, f),
                OpStatus::Pending | OpStatus::Waiting => (r, q + 1, s, f),
                OpStatus::Succeeded => (r, q, s + 1, f),
                _ => (r, q, s, f + 1),
            });
    let scope = state.sandbox_scope.as_ref();
    Header {
        workspace: clean(&state.workspace),
        hub: state.hub_healthy,
        server: state.server_healthy,
        transport: clean(&state.transport_label),
        sandbox: Sandbox {
            label: clean(&state.sandbox_status.label()),
            enforced: scope.is_some_and(|s| s.enforced),
            sole_authority: state.sandbox_status.is_sole_authority(),
            disclosure: scope.and_then(|s| s.disclosure.as_deref()).map(clean),
            note: scope.and_then(|s| s.platform_note.as_deref()).map(clean),
            write: scope
                .map(|s| s.write.iter().map(|p| clean(p)).collect())
                .unwrap_or_default(),
            read: scope
                .map(|s| s.read.iter().map(|p| clean(p)).collect())
                .unwrap_or_default(),
        },
        model: Some(state.selected_model())
            .filter(|m| !m.is_empty())
            .map(|m| clean(&m)),
        counts: Counts {
            running,
            queued,
            succeeded,
            failed,
        },
    }
}

fn counts(c: &ahma_tui::task_tree::GroupCounts) -> Counts {
    Counts {
        running: c.running,
        queued: c.queued,
        succeeded: c.succeeded,
        failed: c.failed,
    }
}

fn row(op: &Operation, expanded: bool, output: Vec<String>) -> Row {
    Row {
        id: clean(&op.id),
        instance: op.instance_id.as_deref().map(clean),
        title: clean(&op.display_name()),
        status: status_word(&op.status),
        exit_code: op.exit_code,
        duration_ms: op.duration_ms,
        unsandboxed: op.unsandboxed,
        denial: op.denial.as_ref().map(|(path, access)| Denial {
            path: clean(path),
            access: access_word(*access),
        }),
        cancellable: matches!(
            op.status,
            OpStatus::Running | OpStatus::Pending | OpStatus::Waiting
        ),
        expanded,
        output,
    }
}

/// The work view. The controller's rebuild comes first: the sections are a
/// function of the operations and the open section, so what is sent is never
/// older than the state it describes.
pub fn work(state: &AppState) -> Work {
    use ahma_tui::task_tree::RowKind;
    use ahma_tui::work_view::SectionKind;

    state.rebuild_work_view(ahma_tui::ui::wall_ms());
    let sections = state.work_sections.borrow();
    Work {
        all_projects: state.show_all_projects,
        project: state.project_root.as_deref().map(clean),
        sections: sections
            .iter()
            .map(|section| {
                let h = &section.header;
                let mut rows: Vec<Row> = Vec::new();
                for tree_row in &section.rows {
                    match &tree_row.kind {
                        RowKind::Op { op_index, expanded } => {
                            if let Some(op) = state.operations.get(*op_index) {
                                rows.push(row(op, *expanded, Vec::new()));
                            }
                        }
                        RowKind::Output { text, .. } => {
                            if let Some(last) = rows.last_mut()
                                && last.output.len() < OUTPUT_LINES
                            {
                                last.output.push(clean(text));
                            }
                        }
                        RowKind::Instance { .. } | RowKind::Group { .. } => {}
                    }
                }
                Section {
                    key: clean(&section.key),
                    kind: match h.kind {
                        SectionKind::Client => "client",
                        SectionKind::Hooks => "hooks",
                        SectionKind::Ended => "ended",
                        SectionKind::Local => "local",
                    },
                    title: section_title(h),
                    scope: clean(&h.scope_short),
                    running: h.running,
                    counts: counts(&h.counts),
                    latest: h.latest_title.as_ref().map(|title| Latest {
                        title: clean(title),
                        status: h
                            .latest_status
                            .as_ref()
                            .map(status_word)
                            .unwrap_or("running"),
                    }),
                    open: section.open,
                    rows,
                }
            })
            .collect(),
    }
}

/// What a section of the work list is called: the name every surface gives it
/// (`ahma_tui/SPEC.md` R-UI.8).
fn section_title(header: &ahma_tui::work_view::SectionHeader) -> String {
    clean(&header.title())
}

/// The name of the window chat is pointed at, as the work list shows it
/// (`ahma_tui/SPEC.md` R-UI.8); its key when the list does not have it.
fn target_title(state: &AppState, key: &str) -> String {
    // Built here and not taken from the last `work`: a region is projected on
    // its own, and a name read from a stale list is the wrong window's.
    state.rebuild_work_view(ahma_tui::ui::wall_ms());
    state
        .work_sections
        .borrow()
        .iter()
        .find(|section| section.key == key)
        .map_or_else(|| clean(key), |section| section_title(&section.header))
}

pub fn chat(state: &AppState) -> Chat {
    let entries = state
        .chat
        .entries()
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let id = state.chat.id_at(i);
            match entry {
                ChatEntry::User { text, .. } => Entry::User {
                    id,
                    text: clean(text),
                },
                ChatEntry::Assistant { content, streaming } => Entry::Assistant {
                    id,
                    blocks: markdown(content),
                    streaming: *streaming,
                },
                ChatEntry::Thinking { content, streaming } => Entry::Thinking {
                    id,
                    text: clean(content),
                    streaming: *streaming,
                },
                ChatEntry::ToolCall {
                    name,
                    args,
                    result,
                    failed,
                    ..
                } => {
                    let parsed = serde_json::from_str::<serde_json::Value>(args).ok();
                    Entry::Tool {
                        id,
                        name: clean(name),
                        title: clean(&ahma_common::op_identity::title_for_value(
                            name,
                            parsed.as_ref(),
                        )),
                        args: clean(args),
                        result: result.as_deref().map(clean),
                        failed: *failed,
                    }
                }
                ChatEntry::Notice { text } => Entry::Notice {
                    id,
                    text: clean(text),
                },
            }
        })
        .collect();
    Chat {
        entries,
        turn: state.turn.as_ref().map(|t| {
            let (phase, tool) = match &t.phase {
                TurnPhase::Loading => ("loading", None),
                TurnPhase::Reading => ("reading", None),
                TurnPhase::Thinking => ("thinking", None),
                TurnPhase::Writing => ("writing", None),
                TurnPhase::Tool { name } => ("tool", Some(clean(name))),
                TurnPhase::AwaitingYou => ("awaiting-you", None),
            };
            Turn { phase, tool }
        }),
        target: state.active_target_instance.as_deref().map(clean),
        target_title: state
            .active_target_instance
            .as_deref()
            .map(|key| target_title(state, key)),
    }
}

pub fn log(state: &AppState) -> Log {
    let skip = state.log.len().saturating_sub(LOG_LINES);
    Log {
        lines: state
            .log
            .iter()
            .skip(skip)
            .map(|line| LogLine {
                ts: line.timestamp.strftime("%H:%M:%S").to_string(),
                level: match line.level {
                    LogLevel::Error => "error",
                    LogLevel::Warn => "warn",
                    LogLevel::Info | LogLevel::Debug => "info",
                },
                text: clean(&line.message),
            })
            .collect(),
        files: state.log_files.iter().map(|f| clean(&f.name)).collect(),
        active: state.active_log_file.as_deref().map(clean),
    }
}

fn option(
    value: &str,
    label: &str,
    granting: bool,
    allowed: bool,
    hint: Option<&str>,
) -> GateOption {
    GateOption {
        value: value.to_string(),
        label: clean(label),
        granting,
        allowed,
        hint: hint.map(str::to_string),
    }
}

const SAVED_HERE: &str =
    "A saved answer is made in `ahma tui`; this one lasts as long as the session.";

/// What the button that saves says before the answer's own label (SPEC
/// R-GUI.16).
const SAVE_PREFIX: &str = "Save: ";

/// The step of the saving answer that was pressed once on the question `id`,
/// as the page is sent it (SPEC R-GUI.16), or `None`.
///
/// Whether a step is open, which answer it is for and what it says are the
/// controller's ([`ahma_tui::controller::save_step`]). This adds the label of
/// the button that saves, from the answer's own label, and cleans every string
/// like any other the page is sent. A step for an answer the question does not
/// list, or one this session may not give, is not sent: there would be no
/// answer for its button to send.
fn confirm(state: &AppState, id: &str, options: &[GateOption]) -> Option<GateConfirm> {
    let step = ahma_tui::controller::save_step(state).filter(|step| step.id == id)?;
    let answer = options
        .iter()
        .find(|o| o.value == step.value && o.granting && o.allowed)?;
    Some(GateConfirm {
        value: answer.value.clone(),
        heading: clean(&step.heading),
        text: clean(&step.text),
        warning: step.warning.as_deref().map(clean),
        save_label: format!("{SAVE_PREFIX}{}", answer.label),
    })
}

/// The question a human is being asked, with every answer it offers and whether
/// this session may give it. What is not offered here says where it is. With a
/// saving answer pressed once, the question carries that answer's step
/// (`confirm`).
pub fn gates(state: &AppState) -> Gates {
    use ahma_common::scope_grant::GrantDecision;

    let persistent = state.caps.persistent_answers;
    let waiting = state.scope_grant.iter().count()
        + state.scope_grant_queue.len()
        + state.web_approval.iter().count()
        + state.web_approval_queue.len()
        + state.link_ask.iter().count()
        + state.link_ask_queue.len()
        + state.approval.iter().count();

    let top = if let Some(gate) = &state.scope_grant {
        // The body the terminal draws, settings section included (R-PERM.3.4).
        let body = gate.prompt_body();
        let options: Vec<GateOption> = body
            .options
            .iter()
            .map(|o| {
                let granting = o.decision != GrantDecision::Deny;
                let saving = granting && o.decision.tier().is_persistent();
                option(
                    o.value,
                    &o.label,
                    granting,
                    !saving || persistent,
                    (saving && !persistent).then_some(SAVED_HERE),
                )
            })
            .collect();
        let confirm = confirm(state, &gate.decision_id, &options);
        Some(Gate::Scope {
            decision_id: clean(&gate.decision_id),
            title: clean(&body.title),
            sections: body
                .sections
                .iter()
                .map(|s| GateSection {
                    heading: clean(&s.heading),
                    body: clean(&s.body),
                })
                .collect(),
            options,
            advice: gate.advice.as_ref().map(|a| clean(&a.line())),
            confirm,
        })
    } else if let Some(gate) = &state.web_approval {
        let options = vec![
            option("deny", "Deny (default)", false, true, None),
            option("once", "Allow this request only", true, true, None),
            option(
                "session",
                "Allow this host for the session",
                true,
                true,
                None,
            ),
            option(
                "always",
                "Always allow this host",
                true,
                persistent,
                (!persistent).then_some(SAVED_HERE),
            ),
        ];
        let confirm = confirm(state, &gate.decision_id, &options);
        Some(Gate::Web {
            decision_id: clean(&gate.decision_id),
            domain: clean(&gate.domain),
            url: clean(&truncate(&gate.url, 256)),
            tool: gate.tool.as_deref().map(clean),
            options,
            confirm,
        })
    } else if let Some(gate) = &state.link_ask {
        Some(link(state, gate, persistent))
    } else {
        state.approval.as_ref().map(|gate| {
            let options = vec![
                option("reject", "Reject (default)", false, true, None),
                option("once", "Approve this call", true, true, None),
                option(
                    "always",
                    "Always allow this tool",
                    true,
                    persistent,
                    (!persistent).then_some(SAVED_HERE),
                ),
            ];
            let confirm = confirm(state, &gate.op_id, &options);
            Gate::Tool {
                op_id: clean(&gate.op_id),
                tool: clean(&gate.tool),
                description: clean(&gate.description),
                note: gate.note.as_deref().map(clean),
                options,
                confirm,
            }
        })
    };
    Gates { waiting, top }
}

/// A link a hooked command was refused (SPEC R-LINK.6): the question every
/// surface shows (R-LINK.7) and the answers it offers in the TUI, in that
/// order. A surface that may not save (R-GUI.9) gives only the ones
/// `HarnessLinkAsk::unsaved_choices` names — deny and this site for this
/// session — and each other one says where it is given: the TUI, or the grant
/// line a human runs.
fn link(state: &AppState, gate: &ahma_tui::state::LinkAskGate, persistent: bool) -> Gate {
    use ahma_tui::controller::LinkChoice;
    let ask = &gate.ask;
    let question = ask.question();
    let unsaved = ask.unsaved_choices();
    let options: Vec<GateOption> = gate
        .choices
        .iter()
        .map(|&choice| {
            let allowed = persistent || unsaved.contains(&choice);
            let hint = match choice {
                LinkChoice::Session => Some(
                    "Commands in this repo may open its links until the agent's harness exits \
                     (at most 12 hours). Not saved."
                        .to_string(),
                ),
                _ if allowed => None,
                _ => ask.grant_command(choice).map(|grant| {
                    clean(&format!(
                        "Saved answers are given in `ahma tui`, or by running `{grant}`."
                    ))
                }),
            };
            let label = match choice {
                LinkChoice::Deny => "Deny (default)".to_string(),
                other => question.label(other),
            };
            GateOption {
                value: choice.value().to_string(),
                label: clean(&label),
                granting: choice != LinkChoice::Deny,
                allowed,
                hint,
            }
        })
        .collect();
    let confirm = confirm(state, &gate.decision_id, &options);
    Gate::Link {
        decision_id: clean(&gate.decision_id),
        site: clean(&ask.refusal.host.to_ascii_lowercase()),
        workspace: clean(&ask.workspace.display().to_string()),
        text: clean(&question.text()),
        note: ahma_tui::harness_asks::LINK_NOT_PAUSED.to_string(),
        options,
        confirm,
    }
}

/// At most `max` characters, with an ellipsis when it was cut: a long address is
/// never the whole of what is being approved (SPEC R-WEB.6.2).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// The `/` menu: every command the TUI advertises, and for each one this
/// session does not run, why (SPEC R-GUI.9).
///
/// It is the one command table (`ahma_tui/SPEC.md` R-UI.7), so the page cannot advertise a
/// command the parser does not have. A refused command is listed with its
/// reason, never left out: a menu that hides `/settings` teaches nobody that
/// settings exist or where they are changed. What the menu shows decides
/// nothing; the controller refuses the text wherever it came from.
pub fn commands(state: &AppState) -> Commands {
    use ahma_tui::commands::{COMMANDS, Category, get};
    let items = COMMANDS
        .iter()
        // An alias takes its title and category from the command it names.
        .map(|row| get(row.usage).unwrap_or(*row))
        .map(|c| Command {
            command: c.usage.to_string(),
            title: c.title.to_string(),
            about: c.about.to_string(),
            category: c.category.title().to_string(),
            alias: c.alias_of.is_some(),
            refused: (!state.caps.allows_command(c.usage)).then(|| {
                let why = state
                    .caps
                    .refusal(c.usage)
                    .map_or("Run it in `ahma tui`.", |r| r.why);
                // The reason is Markdown for the chat; here it is a line of text.
                clean(&why.replace('`', ""))
            }),
        })
        .collect();
    let categories = Category::ALL
        .iter()
        .map(|c| c.title().to_string())
        .collect();
    Commands { items, categories }
}

/// The most of a tool's description a list shows.
const TOOL_ABOUT_CHARS: usize = 200;

/// The Tools panel (SPEC R-GUI.13): ahma's own tools, then each configured
/// external MCP server with what was found on it.
///
/// Everything here is already in memory. This runs on every flush, so it reads
/// no file and asks no server: the servers, and what each offers, are what
/// this session last learned, and a tool's mark is the one the session last
/// read from the saved answers (`AppState::tool_marks`). `/mcp refresh` asks
/// the servers again (SPEC R-GUI.9), and what it finds is in memory by the
/// next flush; a terminal's refresh is another session's.
pub fn tools(state: &AppState) -> Tools {
    use ahma_tui::mcp_connections::McpServerKind;
    let servers = &state.mcp_connections.servers;
    // The session holds one list: ahma's own tools, and each server's under
    // `server::tool`, the name it is called by.
    let prefixes: Vec<String> = servers.iter().map(|s| format!("{}::", s.name)).collect();
    let of_server = |name: &str| prefixes.iter().position(|p| name.starts_with(p.as_str()));

    let mut own = Vec::new();
    let mut found: Vec<Vec<Tool>> = vec![Vec::new(); servers.len()];
    for t in &state.tools_list {
        let tool = Tool {
            name: clean(&t.name),
            about: t.description.as_deref().and_then(tool_about),
            mark: state.tool_marks.get(&t.name).map(|held| ToolMark {
                kind: match held {
                    ahma_tui::state::ToolMark::AlwaysAllowed => "allowed",
                    ahma_tui::state::ToolMark::Forbidden => "forbidden",
                },
                label: held.label(),
            }),
        };
        match of_server(&t.name) {
            Some(i) => found[i].push(tool),
            None => own.push(tool),
        }
    }

    let on_servers = servers.iter().filter(|s| s.enabled).count();
    let summary = format!(
        "ahma's tools {} · {} · {}",
        if state.mcp_enabled { "on" } else { "off" },
        counted(own.len()),
        match servers.len() {
            0 => "no MCP servers".to_string(),
            n => format!("{on_servers} of {n} MCP servers on"),
        }
    );

    let mut groups = vec![ToolGroup {
        key: "ahma".to_string(),
        title: "ahma".to_string(),
        on: state.mcp_enabled,
        reached: "built in".to_string(),
        status: group_status(state.mcp_enabled, own.len()),
        tools: own,
    }];
    for (server, tools) in servers.iter().zip(found) {
        groups.push(ToolGroup {
            key: format!("server:{}", clean(&server.name)),
            title: clean(&server.name),
            on: server.enabled,
            reached: match &server.kind {
                McpServerKind::Http { url } => origin_of(url).unwrap_or_else(|| "HTTP".to_string()),
                McpServerKind::Stdio { command, .. } => match program_of(command) {
                    Some(name) => format!("program {name}"),
                    None => "a program".to_string(),
                },
            },
            status: group_status(server.enabled, tools.len()),
            tools,
        });
    }

    // Agent Skills last: not something the model calls, but something the
    // human can, so each is named by the line that runs it. From the
    // session's own list; nothing is read from disk here.
    let skills: Vec<Tool> = state
        .agent_skills
        .iter()
        .map(|s| Tool {
            name: format!("/skill {}", clean(&s.name)),
            about: tool_about(&s.description),
            mark: None,
        })
        .collect();
    let skills_status = match skills.len() {
        0 => "none found".to_string(),
        1 => "1 skill".to_string(),
        n => format!("{n} skills"),
    };
    let summary = if skills.is_empty() {
        summary
    } else {
        format!("{summary} · {skills_status}")
    };
    groups.push(ToolGroup {
        key: "skills".to_string(),
        title: "Agent Skills".to_string(),
        on: true,
        reached: "typed in the message box".to_string(),
        status: skills_status,
        tools: skills,
    });
    Tools { summary, groups }
}

fn counted(tools: usize) -> String {
    match tools {
        0 => "no tools found yet".to_string(),
        1 => "1 tool".to_string(),
        n => format!("{n} tools"),
    }
}

fn group_status(on: bool, tools: usize) -> String {
    match (on, tools) {
        (true, n) => counted(n),
        (false, 0) => "off".to_string(),
        (false, n) => format!("off · {}", counted(n)),
    }
}

/// A description's first line, at a length a list can show; `None` when it
/// says nothing.
fn tool_about(description: &str) -> Option<String> {
    let line = description.trim().lines().next()?.trim();
    (!line.is_empty()).then(|| truncate(&clean(line), TOOL_ABOUT_CHARS))
}

/// The scheme and host of an HTTP server's address, and its port if it names
/// one: the part that cannot hold a credential (SPEC R-GUI.13).
///
/// `None` unless the address is plainly `scheme://[user@]host[:port]` and then
/// a path with no `@` in it. A password with a `/` in it ends the host early,
/// so that what reads as the host is the user name and the start of the
/// password; the `@` left behind in the "path" is the only sign of it, and
/// guessing would show one.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after) = rest.split_at(end);
    if after.contains('@') {
        return None;
    }
    // What is before the last `@` is a user name and perhaps a password.
    let authority = authority.rsplit('@').next()?;
    let (host, port) = match authority.strip_prefix('[') {
        // An IPv6 literal: `[::1]` or `[::1]:9000`.
        Some(v6) => {
            let (inside, after) = v6.split_once(']')?;
            let ok = !inside.is_empty()
                && inside.chars().all(|c| c.is_ascii_hexdigit() || c == ':')
                && (after.is_empty() || after.starts_with(':'));
            (ok.then(|| format!("[{inside}]"))?, after.strip_prefix(':'))
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            let ok = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
            (ok.then(|| host.to_ascii_lowercase())?, port)
        }
    };
    match port {
        None => Some(format!("{scheme}://{host}")),
        Some(p) if !p.is_empty() && p.len() <= 5 && p.chars().all(|c| c.is_ascii_digit()) => {
            Some(format!("{scheme}://{host}:{p}"))
        }
        Some(_) => None,
    }
}

/// The file name of a stdio server's program. Its command is one path and is
/// started as one, its arguments kept apart, so the name is what follows the
/// last separator, whatever spaces the directories before it have (`Application
/// Support`, a Windows user's name).
///
/// A command line written into that field cannot start, and an argument in it
/// is where a key is put. So a command that reads as a line (an option, an
/// assignment, or a space left in its last part) is not named at all.
fn program_of(command: &str) -> Option<String> {
    let command = command.trim();
    let name = command.rsplit(['/', '\\']).next()?;
    let reads_as_a_line = command.contains('=')
        || command
            .split_whitespace()
            .skip(1)
            .any(|w| w.starts_with('-'))
        || name.contains(char::is_whitespace);
    (!name.is_empty() && !reads_as_a_line).then(|| clean(name))
}

/// The dialog a command opened, as data the page draws (SPEC R-GUI.9): the
/// page's own help and tour, what the sandbox allows, or a picker's rows. A
/// step of `/connect` (SPEC R-DESK.4) is a picker with one section above its
/// rows: the session's sentence on where a key is read from, or on what
/// choosing a model writes.
pub fn dialog(state: &AppState) -> Dialogs {
    use ahma_tui::controller::Dialog as Open;
    let Some(open) = ahma_tui::controller::open_dialog(state) else {
        return Dialogs::default();
    };
    let (title, sections, choices) = match open {
        Open::Help => ("Help".to_string(), help_sections(state), Vec::new()),
        Open::Intro => (
            "ahma in one screen".to_string(),
            tour_sections(),
            Vec::new(),
        ),
        Open::Scope => (
            "What the sandbox allows".to_string(),
            scope_sections(state),
            Vec::new(),
        ),
        Open::Provider | Open::Model | Open::Connect => {
            let (title, rows) = ahma_tui::controller::open_picker(state).unwrap_or_default();
            let choices = rows
                .into_iter()
                .map(|row| DialogChoice {
                    value: clean(&row.value),
                    current: row.current,
                })
                .collect();
            // The words are the session's: the page is sent them, and
            // composes nothing about keys or files itself.
            let sections = ahma_tui::controller::picker_note(state)
                .map(|note| vec![section(None, vec![line(note)])])
                .unwrap_or_default();
            (clean(&title), sections, choices)
        }
    };
    Dialogs {
        open: Some(Dialog {
            id: open.id().to_string(),
            title,
            sections,
            choices,
        }),
    }
}

fn section(heading: Option<&str>, rows: Vec<DialogRow>) -> DialogSection {
    DialogSection {
        heading: heading.map(str::to_string),
        rows,
    }
}

fn line(text: impl AsRef<str>) -> DialogRow {
    DialogRow {
        term: None,
        text: clean(text.as_ref()),
    }
}

fn term(term: &str, text: impl AsRef<str>) -> DialogRow {
    DialogRow {
        term: Some(term.to_string()),
        text: clean(text.as_ref()),
    }
}

/// `/help` here: the page's controls, then the commands this session runs.
fn help_sections(state: &AppState) -> Vec<DialogSection> {
    let controls = crate::guide::HELP
        .iter()
        .chain(
            state
                .caps
                .host_commands
                .then_some(&crate::guide::HELP_HOST_SHELL),
        )
        .map(|(key, does)| term(key, does))
        .collect();
    let runs_here = commands(state)
        .items
        .into_iter()
        .filter(|command| command.refused.is_none())
        .map(|command| term(&command.command, command.about))
        .collect();
    vec![
        section(Some("On this page"), controls),
        section(Some("Commands that run here"), runs_here),
        section(None, vec![line(crate::guide::HELP_REST)]),
    ]
}

/// `/intro` here: every topic open, since a page scrolls.
fn tour_sections() -> Vec<DialogSection> {
    crate::guide::TOUR
        .iter()
        .map(|topic| {
            section(
                Some(topic.title),
                vec![line(topic.summary), line(topic.detail)],
            )
        })
        .collect()
}

/// `/scope` here: every root in full. The terminal's window cuts them to fit a
/// pane; a path cut short is not one a human can check.
fn scope_sections(state: &AppState) -> Vec<DialogSection> {
    let sandbox = header(state).sandbox;
    let scope = state.sandbox_scope.as_ref();
    let paths = |paths: Vec<String>, none: &str| {
        if paths.is_empty() {
            vec![line(none)]
        } else {
            paths.into_iter().map(line).collect()
        }
    };

    let mut summary = vec![term("Sandbox", &sandbox.label)];
    if let Some(reason) = &state.sandbox_failed_reason {
        summary.push(term("Failed", reason));
        summary.push(line(
            "Tool calls are refused until a scope locks. Start ahma in a workspace folder, or \
             pass --sandbox-scope <path>.",
        ));
    }
    if let Some(disclosure) = &sandbox.disclosure {
        summary.push(line(disclosure));
    }
    let mut sections = vec![
        section(None, summary),
        section(
            Some("Writable"),
            paths(sandbox.write, "(none: waiting for a scope)"),
        ),
        section(
            Some("Readable"),
            paths(sandbox.read, "(nothing beyond the writable folders)"),
        ),
    ];
    if !state.granted_scopes.is_empty() {
        let granted = state
            .granted_scopes
            .iter()
            .map(|(path, access)| line(format!("{path} ({access})")))
            .collect();
        sections.push(section(Some("Granted by you"), granted));
    }
    if let Some(scope) = scope {
        let mut details = vec![term(
            "Temporary files",
            if scope.tmp { "allowed" } else { "not allowed" },
        )];
        if let Some(source) = &scope.source {
            details.push(term("Scope came from", source));
        }
        if let Some(note) = &sandbox.note {
            details.push(term("Note", note));
        }
        sections.push(section(Some("Details"), details));
    }
    sections
}

/// Every region.
pub fn view(state: &AppState, rev: u64) -> View {
    View {
        protocol: PROTOCOL,
        rev,
        header: Some(header(state)),
        work: Some(work(state)),
        chat: Some(chat(state)),
        log: Some(log(state)),
        gates: Some(gates(state)),
        commands: Some(commands(state)),
        dialog: Some(dialog(state)),
        tools: Some(tools(state)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ahma_common::scope_grant::{GrantReason, ScopeGrantRequest};
    use ahma_tui::mcp_connections::{McpServerConfig, McpServerKind};
    use ahma_tui::state::{Capabilities, ScopeGrantGate};

    fn state() -> AppState {
        AppState::new("http://127.0.0.1:9", "HTTP", true)
    }

    fn browser() -> AppState {
        let mut state = state();
        state.caps = crate::policy::capabilities();
        state
    }

    // ── dialogs ──────────────────────────────────────────────────────────────

    fn open(state: &AppState) -> Dialog {
        dialog(state).open.expect("a dialog is open")
    }

    fn terms(d: &Dialog) -> Vec<&str> {
        d.sections
            .iter()
            .flat_map(|s| &s.rows)
            .filter_map(|r| r.term.as_deref())
            .collect()
    }

    fn texts(d: &Dialog) -> Vec<&str> {
        d.sections
            .iter()
            .flat_map(|s| &s.rows)
            .map(|r| r.text.as_str())
            .collect()
    }

    #[test]
    fn no_dialog_is_open_until_a_command_opens_one() {
        assert_eq!(dialog(&browser()).open, None);
        assert_eq!(
            serde_json::to_string(&dialog(&browser())).unwrap(),
            r#"{"open":null}"#,
            "closed is said, so the page takes a dialog down"
        );
    }

    /// `/help` in a browser session is about the page: its own controls, the
    /// commands that run here, and where the rest are run. Not the terminal's
    /// key reference, which names keys this surface does not have.
    #[test]
    fn the_windows_help_names_the_host_shell_and_what_it_runs_there() {
        let help_of = |caps| {
            let mut state = state();
            state.caps = caps;
            state.modal = ahma_tui::state::ModalState::Help;
            open(&state)
        };
        let (tab, window) = (
            help_of(crate::policy::capabilities()),
            help_of(crate::policy::desktop_capabilities()),
        );
        assert!(terms(&window).contains(&"!"), "{:?}", terms(&window));
        assert!(
            !terms(&tab).contains(&"!"),
            "a tab is not told of a key it is refused"
        );
        for here in ["/sync", "/agent list", "/mcp remove <name>"] {
            assert!(terms(&window).contains(&here), "{here}");
            assert!(!terms(&tab).contains(&here), "{here}");
        }
        for not_yet in ["/setup", "/settings [search]", "/mcp list"] {
            assert!(!terms(&window).contains(&not_yet), "{not_yet}");
        }
    }

    #[test]
    fn help_is_the_pages_own_and_lists_what_runs_here() {
        let mut state = browser();
        state.modal = ahma_tui::state::ModalState::Help;
        let help = open(&state);
        assert_eq!((help.id.as_str(), help.title.as_str()), ("help", "Help"));
        assert!(help.choices.is_empty(), "nothing to choose");

        let terms = terms(&help);
        for shown in ["/", "Enter", "/model", "/scope", "/export markdown"] {
            assert!(terms.contains(&shown), "{shown} is listed: {terms:?}");
        }
        for not_here in ["/settings [search]", "/setup", "/quit", "/mcp list"] {
            assert!(
                !terms.contains(&not_here),
                "{not_here} does not run here, so it is not listed as if it did"
            );
        }
        assert!(
            texts(&help).iter().any(|t| t.contains("ahma tui")),
            "and it says where the others are run"
        );
    }

    #[test]
    fn the_tour_is_the_pages_own() {
        let mut state = browser();
        state.modal = ahma_tui::state::ModalState::Intro {
            selected: 3,
            expanded: true,
        };
        let tour = open(&state);
        assert_eq!(tour.id, "intro");
        let headings: Vec<_> = tour
            .sections
            .iter()
            .map(|s| s.heading.as_deref().unwrap())
            .collect();
        let titles: Vec<_> = crate::guide::TOUR.iter().map(|t| t.title).collect();
        assert_eq!(headings, titles, "every topic, open: a page scrolls");
        assert_eq!(
            texts(&tour).len(),
            2 * titles.len(),
            "the line and its detail"
        );
    }

    /// The terminal's `/scope` window cuts paths to fit a pane. A page has the
    /// room, and a path cut short is not one a human can check.
    #[test]
    fn the_scope_dialog_shows_every_root_in_full() {
        let long = format!("/Users/someone/{}/project", "deep/".repeat(40));
        let mut state = browser();
        state.scope_window_open = true;
        state.sandbox_scope = Some(ahma_tui::state::SandboxScopeInfo {
            write: (0..6).map(|i| format!("{long}{i}")).collect(),
            read: vec!["/opt/read-only".into()],
            tmp: true,
            enforced: true,
            source: Some("roots/list".into()),
            active: Some("ahma".into()),
            host: None,
            disclosure: None,
            platform_note: Some("Reads are not confined on this platform.".into()),
        });
        state.granted_scopes = vec![("/Users/someone/notes".into(), "read-only".into())];

        let scope = open(&state);
        assert_eq!(scope.id, "scope");
        let texts = texts(&scope);
        for i in 0..6 {
            assert!(texts.contains(&format!("{long}{i}").as_str()), "root {i}");
        }
        assert!(texts.contains(&"/opt/read-only"));
        assert!(texts.contains(&"/Users/someone/notes (read-only)"));
        assert!(texts.contains(&"Reads are not confined on this platform."));
        assert!(texts.contains(&"roots/list"));
    }

    #[test]
    fn a_scope_that_failed_says_so_first() {
        let mut state = browser();
        state.scope_window_open = true;
        state.sandbox_failed_reason = Some("no workspace folder".into());
        let scope = open(&state);
        let first = &scope.sections[0].rows;
        assert!(
            first
                .iter()
                .any(|r| r.term.as_deref() == Some("Failed") && r.text == "no workspace folder"),
            "{first:?}"
        );
    }

    /// A picker is its rows, the one in use marked. What a row is called is
    /// external text (a provider's model list), so it is cleaned like the rest.
    #[test]
    fn a_picker_is_its_rows_with_the_one_in_use_marked() {
        use ahma_tui::state::{LlmSelection, ModalState, PickerState};
        let mut state = browser();
        state.llm_selection = Some(LlmSelection::named("ollama", "llama3"));
        state.modal = ModalState::ModelPicker(PickerState::new(
            "Select model",
            vec![
                "ollama / llama3".into(),
                "ollama / qwen".into(),
                "ollama / evil\u{202e}txt".into(),
            ],
        ));
        let picker = open(&state);
        assert_eq!(
            (picker.id.as_str(), picker.title.as_str()),
            ("model", "Select model")
        );
        let rows: Vec<_> = picker
            .choices
            .iter()
            .map(|c| (c.value.as_str(), c.current))
            .collect();
        assert_eq!(rows[0], ("ollama / llama3", true));
        assert_eq!(rows[1], ("ollama / qwen", false));
        assert!(!rows[2].0.contains('\u{202e}'), "{:?}", rows[2]);

        state.modal = ModalState::ProviderPicker(PickerState::new(
            "Select provider",
            vec!["ollama  http://127.0.0.1:11434".into()],
        ));
        assert_eq!(open(&state).id, "provider");
    }

    /// `/connect` in ahma's own window (SPEC R-DESK.4) is a picker under the
    /// one name `connect`, with one section above its rows, in the session's
    /// words. Step 1 says where a cloud provider's key is read from, and that
    /// it is never typed here or stored. Step 2 says that choosing a model
    /// saves the provider to the configuration file, naming the reference
    /// that is written, and says it only when it will: a local server, or a
    /// provider already registered, writes nothing and is told nothing. A
    /// browser session, which is refused the command, is shown no step.
    #[test]
    fn each_step_of_connect_says_above_its_rows_what_it_reads_and_what_it_writes() {
        use ahma_common::config::ProviderKind;
        use ahma_tui::controller::{Intent, apply};
        use ahma_tui::state::{CloudSetup, ModalState, PickerState, SetupPending};
        const STEP_TWO: &str = "Connect an LLM · step 2/2 — OpenAI model";
        const URL: &str = "https://api.openai.com/v1";

        let mut state = state();
        state.surface = ahma_common::hub::Surface::Desktop;
        state.caps = crate::policy::desktop_capabilities();

        // Step 1, opened as the window opens it: by the command.
        let connect = || Intent::Submit {
            text: "/connect".into(),
        };
        apply(&mut state, connect()).unwrap();
        let step = open(&state);
        assert_eq!(step.id, "connect");
        assert!(step.title.contains("step 1/2"), "{}", step.title);
        assert_eq!(step.sections.len(), 1, "one section, above the rows");
        assert_eq!(step.sections[0].heading, None);
        assert!(terms(&step).is_empty());
        assert_eq!(
            texts(&step),
            [
                "A cloud provider's key is read from the environment this was started with \
                 (ANTHROPIC_API_KEY, OPENAI_API_KEY): start ahma desktop from a shell that has \
                 it. The key is never typed here or stored."
            ]
        );
        assert!(
            step.choices.iter().any(|c| c.value.starts_with("Ollama")),
            "{:?}",
            step.choices
        );
        assert!(step.choices.iter().all(|c| !c.current), "none is in use");

        // Step 2, as a model list arriving leaves the session.
        let mut at_step_two = |cloud: Option<CloudSetup>| {
            state.modal = ModalState::LlmSetupModel {
                picker: PickerState::new(STEP_TWO, vec!["gpt-a".into(), "gpt-b".into()]),
                provider_name: "OpenAI".into(),
                base_url: URL.into(),
            };
            state.setup_pending = Some(SetupPending {
                provider_name: "OpenAI".into(),
                base_url: URL.into(),
                cloud,
                connected: true,
            });
            open(&state)
        };

        let saves = at_step_two(Some(CloudSetup {
            config_name: "openai",
            kind: ProviderKind::OpenAi,
            key_env: "OPENAI_API_KEY",
        }));
        assert_eq!(saves.id, "connect", "the same dialog, by name");
        assert_eq!(saves.title, STEP_TWO);
        assert_eq!(saves.sections.len(), 1);
        assert_eq!(
            texts(&saves),
            [
                "Choosing a model saves OpenAI to ~/.ahma/config.toml as the provider \
                 \"openai\". Its key is written there as ${OPENAI_API_KEY}, never the key itself."
            ]
        );
        let rows: Vec<_> = saves.choices.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(rows, ["gpt-a", "gpt-b"]);

        let writes_nothing = at_step_two(None);
        assert!(
            writes_nothing.sections.is_empty(),
            "nothing is saved, so nothing says it is: {:?}",
            writes_nothing.sections
        );
        assert_eq!(writes_nothing.choices.len(), 2);

        let mut tab = browser();
        apply(&mut tab, connect()).unwrap();
        assert_eq!(dialog(&tab).open, None, "refused there, so no step");
    }

    // ── commands ─────────────────────────────────────────────────────────────

    /// The page's `/` menu is the TUI's own list, each entry saying whether it
    /// runs in this session and, when it does not, why: nothing is hidden, so
    /// the human learns a command exists and where it is done (SPEC R-GUI.9).
    #[test]
    fn commands_are_the_advertised_list_each_saying_whether_it_runs_here() {
        let mut browser = state();
        browser.caps = crate::policy::capabilities();
        let menu = commands(&browser);

        let advertised: Vec<&str> = ahma_tui::commands::COMMANDS
            .iter()
            .map(|c| c.usage)
            .collect();
        let listed: Vec<&str> = menu.items.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(
            listed, advertised,
            "every command, once, in the TUI's order"
        );

        let refused = |command: &str| {
            menu.items
                .iter()
                .find(|c| c.command == command)
                .unwrap_or_else(|| panic!("{command} is not listed"))
                .refused
                .clone()
        };
        for runs in [
            "/help",
            "/doctor",
            "/run <tool> {json}",
            "/export markdown",
            "/mcp refresh",
        ] {
            assert_eq!(refused(runs), None, "{runs} runs in a browser session");
        }
        for (not_here, why) in [
            ("/setup", "changes ahma's settings"),
            ("/doctor fix <n>", "applies a change"),
            ("/log file <path> [prompt]", "log monitor"),
            ("/mcp list", "Tools panel"),
            ("/agent list", "only reads"),
            ("/mcp add http <url> [name]", "changes which MCP servers"),
            ("/quit", "closing this tab"),
        ] {
            let said = refused(not_here).unwrap_or_else(|| panic!("{not_here} must be refused"));
            assert!(said.contains(why), "{not_here}: {said}");
            assert!(!said.contains('`'), "plain text, not Markdown: {said}");
        }
        assert!(menu.items.iter().all(|c| !c.about.is_empty()));

        // A session that may run everything is told nothing is refused.
        let everything = commands(&state());
        assert!(everything.items.iter().all(|c| c.refused.is_none()));
    }

    /// A menu needs more than a list: where each command belongs, what to call
    /// it, and which rows are only another spelling. All three are the command
    /// table's (`ahma_tui/SPEC.md` R-UI.7), so the page cannot invent a
    /// grouping the terminal does not have.
    #[test]
    fn the_menu_carries_the_tables_categories_titles_and_aliases() {
        use ahma_tui::commands::{COMMANDS, Category, get};
        let menu = commands(&state());

        let categories: Vec<&str> = Category::ALL.iter().map(|c| c.title()).collect();
        assert_eq!(
            menu.categories, categories,
            "in the order a menu shows them"
        );

        for (item, row) in menu.items.iter().zip(COMMANDS) {
            let shown = get(row.usage).unwrap();
            assert_eq!(item.title, shown.title, "{}", row.usage);
            assert_eq!(item.category, shown.category.title(), "{}", row.usage);
            assert_eq!(item.alias, row.alias_of.is_some(), "{}", row.usage);
            assert!(!item.title.is_empty() && menu.categories.contains(&item.category));
        }
        let help = menu.items.iter().find(|c| c.command == "/?").unwrap();
        assert!(help.alias);
        assert_eq!(
            (help.title.as_str(), help.category.as_str()),
            ("Keyboard reference", "Help")
        );
    }

    // ── chat target ──────────────────────────────────────────────────────────

    fn client(id: &str, name: &str) -> ahma_common::hub::InstanceInfo {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "pid": 7,
            "mode": "stdio",
            "scope": "/work/proj",
            "label": "ahma",
            "client": name,
            "session_id": format!("sess-{id}"),
        }))
        .expect("an instance as the hub sends it")
    }

    /// The session's own work is in a section named for where the human is
    /// (`ahma_tui/SPEC.md` R-UI.8): a tab is a page and ahma's window is a
    /// window. Both said "this terminal (you)".
    #[test]
    fn the_sessions_own_work_is_named_for_the_page_or_the_window() {
        use ahma_common::hub::Surface;
        for (surface, name) in [
            (Surface::Web, "this page (you)"),
            (Surface::Desktop, "this window (you)"),
        ] {
            let mut s = state();
            s.surface = surface;
            s.operations.push(Operation::new(
                "1",
                "run_terminal_command",
                OpStatus::Running,
            ));
            let titles: Vec<String> = work(&s).sections.into_iter().map(|x| x.title).collect();
            assert_eq!(titles, vec![name.to_string()], "{surface:?}");
        }
    }

    /// The page says who the next message goes to beside where it is typed
    /// (`ahma_tui/SPEC.md` R-UI.8). An instance key is a UUID: the name is the
    /// one the work list shows for that window, so the two can be matched by
    /// eye. With nothing chosen there is no name to give: it is ahma.
    #[test]
    fn the_chat_target_is_named_as_the_work_list_names_it() {
        let mut s = state();
        s.active_instances = vec![client("a", "claude-code"), client("b", "claude-code")];
        assert_eq!(chat(&s).target, None);
        assert_eq!(chat(&s).target_title, None);

        for key in ["a", "b"] {
            s.active_target_instance = Some(key.to_string());
            let listed = work(&s)
                .sections
                .into_iter()
                .find(|section| section.key == key)
                .expect("the window is in the work list")
                .title;
            let chat = chat(&s);
            assert_eq!(chat.target.as_deref(), Some(key));
            assert_eq!(chat.target_title, Some(listed), "{key}");
        }
        let a = {
            s.active_target_instance = Some("a".to_string());
            chat(&s).target_title.unwrap()
        };
        let b = {
            s.active_target_instance = Some("b".to_string());
            chat(&s).target_title.unwrap()
        };
        assert_ne!(a, b, "two windows of one client are told apart");
        assert!(a.contains("claude-code"), "{a}");

        // A window that is not listed (it closed, or belongs to a project the
        // list is not showing) is still named by something: its key.
        s.active_target_instance = Some("gone\u{202E}".to_string());
        assert_eq!(chat(&s).target_title.as_deref(), Some("gone\\u{202E}"));
    }

    // ── tools ────────────────────────────────────────────────────────────────

    fn tool(name: &str, about: Option<&str>) -> ahma_tui::mcp_connections::ToolInfo {
        ahma_tui::mcp_connections::ToolInfo {
            name: name.to_string(),
            description: about.map(str::to_string),
            input_schema: serde_json::json!({}),
        }
    }

    fn server(name: &str, enabled: bool, kind: McpServerKind) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            enabled,
            kind,
        }
    }

    fn http(url: &str) -> McpServerKind {
        McpServerKind::Http {
            url: url.to_string(),
        }
    }

    /// ahma's own tools, one HTTP server with a tool found on it, one stdio
    /// server not asked yet, and one server turned off.
    fn state_with_servers() -> AppState {
        let mut s = state();
        s.mcp_connections.servers = vec![
            server(
                "search",
                true,
                http("https://me:hunter2@mcp.example.com:8443/v1/sse?token=abc123#frag"),
            ),
            server(
                "local",
                true,
                McpServerKind::Stdio {
                    command: "/opt/tools/bin/npx".to_string(),
                    args: vec![
                        "-y".to_string(),
                        "@acme/server".to_string(),
                        "--api-key=sk-live-999".to_string(),
                    ],
                },
            ),
            server("idle", false, http("http://127.0.0.1:7000/mcp")),
        ];
        s.mcp_connections.tools_by_server.clear();
        s.mcp_connections.tools_by_server.insert(
            "search".to_string(),
            vec![tool("web", Some("Search the web."))],
        );
        // As the session holds them: ahma's own, and each server's under its name.
        s.tools_list = vec![
            tool("await", Some("Wait for an operation.")),
            tool("run_terminal_command", Some("Run a command.")),
            tool("search::web", Some("Search the web.")),
        ];
        s
    }

    fn names(group: &ToolGroup) -> Vec<&str> {
        group.tools.iter().map(|t| t.name.as_str()).collect()
    }

    /// A tool the saved answers always allow in this folder is marked, and so
    /// is one team policy forbids (SPEC R-GUI.13). The marks are the
    /// session's: nothing is read here, a tool it has no mark for carries
    /// none, and neither does a skill.
    #[test]
    fn a_tool_carries_the_mark_the_session_holds_for_it() {
        use ahma_tui::state::ToolMark as Held;
        let mut s = state_with_servers();
        s.tool_marks.insert("await".into(), Held::AlwaysAllowed);
        s.tool_marks.insert("search::web".into(), Held::Forbidden);
        // A mark for a tool the session does not list is not a row.
        s.tool_marks.insert("gone".into(), Held::AlwaysAllowed);
        s.agent_skills = vec![ahma_tui::state::AgentSkill {
            name: "await".into(),
            description: "Not the tool.".into(),
        }];

        let panel = tools(&s);
        let marks: Vec<(&str, Option<&str>)> = panel
            .groups
            .iter()
            .flat_map(|g| &g.tools)
            .map(|t| (t.name.as_str(), t.mark.map(|m| m.label)))
            .collect();
        assert_eq!(
            marks,
            [
                ("await", Some("always allowed here")),
                ("run_terminal_command", None),
                ("search::web", Some("not allowed by policy")),
                ("/skill await", None),
            ]
        );
        let kinds: Vec<&str> = panel
            .groups
            .iter()
            .flat_map(|g| &g.tools)
            .filter_map(|t| t.mark.map(|m| m.kind))
            .collect();
        assert_eq!(kinds, ["allowed", "forbidden"]);
    }

    /// MCP is most of what ahma can do, and the page did not show it. The
    /// panel lists ahma's own tools first, then each configured server in the
    /// order ahma holds them, a server with nothing found on it included: a
    /// server that is configured and silent is exactly what someone looks for.
    #[test]
    fn the_tools_panel_lists_ahmas_own_tools_and_then_each_server() {
        let panel = tools(&state_with_servers());
        let titles: Vec<&str> = panel.groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["ahma", "search", "local", "idle", "Agent Skills"]);

        let [ahma, search, local, idle, _skills] = &panel.groups[..] else {
            panic!("five groups")
        };
        assert_eq!(names(ahma), ["await", "run_terminal_command"]);
        assert_eq!(ahma.reached, "built in");
        // A server's tool is named as it is called: `/run search::web {}`.
        assert_eq!(names(search), ["search::web"]);
        assert!(local.tools.is_empty() && idle.tools.is_empty());
        assert_eq!(
            [ahma.on, search.on, local.on, idle.on],
            [true, true, true, false]
        );
        // What each group says for itself, and the panel in one line when it
        // is closed: the page writes neither.
        let said: Vec<&str> = panel.groups.iter().map(|g| g.status.as_str()).collect();
        assert_eq!(
            said,
            [
                "2 tools",
                "1 tool",
                "no tools found yet",
                "off",
                "none found"
            ]
        );
        // The count is of ahma's own tools, as its group says: not the
        // servers' with them.
        assert_eq!(
            panel.summary,
            "ahma's tools on · 2 tools · 2 of 3 MCP servers on"
        );

        // Each group has a key of its own, a server called "ahma" included.
        let mut keys: Vec<&str> = panel.groups.iter().map(|g| g.key.as_str()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 5);
        let mut named_ahma = state_with_servers();
        named_ahma.mcp_connections.servers[0].name = "ahma".to_string();
        let panel = tools(&named_ahma);
        assert_ne!(panel.groups[0].key, panel.groups[1].key);
        // A server's name is its owner's text, in its key as in its title.
        named_ahma.mcp_connections.servers[0].name = "a\u{202E}b".to_string();
        assert_eq!(tools(&named_ahma).groups[1].key, "server:a\\u{202E}b");
    }

    /// `/mcp off` stops the model being given ahma's tools. The panel says so
    /// on ahma's own group; a server's switch is its own.
    #[test]
    fn the_tools_panel_says_whether_the_model_is_given_ahmas_tools() {
        let mut s = state_with_servers();
        s.mcp_enabled = false;
        let panel = tools(&s);
        assert!(!panel.groups[0].on);
        assert!(panel.groups[1].on, "a server keeps its own switch");
        assert_eq!(panel.groups[0].status, "off · 2 tools");
        assert!(
            panel.summary.starts_with("ahma's tools off · "),
            "{}",
            panel.summary
        );

        // No server configured: the line does not count none of none.
        let mut alone = state();
        alone.mcp_connections.servers.clear();
        alone.tools_list = vec![tool("await", None)];
        assert_eq!(
            tools(&alone).summary,
            "ahma's tools on · 1 tool · no MCP servers"
        );
        alone.tools_list.clear();
        assert_eq!(
            tools(&alone).summary,
            "ahma's tools on · no tools found yet · no MCP servers"
        );
        assert_eq!(names(&panel.groups[0]), ["await", "run_terminal_command"]);
    }

    /// Agent Skills are the panel's last group (SPEC R-GUI.13): each by the
    /// line that runs it, from what the session last found on disk. Nothing
    /// is read here.
    #[test]
    fn the_tools_panel_lists_agent_skills_by_the_line_that_runs_them() {
        let mut s = state();
        let none = tools(&s);
        let group = none.groups.last().expect("a skills group");
        assert_eq!(
            (group.key.as_str(), group.title.as_str()),
            ("skills", "Agent Skills")
        );
        assert!(group.tools.is_empty());
        assert_eq!(group.status, "none found");
        assert!(!none.summary.contains("skill"), "{}", none.summary);

        s.agent_skills = vec![
            ahma_tui::state::AgentSkill {
                name: "review".into(),
                description: "Review the diff.\nThen report.".into(),
            },
            ahma_tui::state::AgentSkill {
                name: "ship\u{202E}".into(),
                description: String::new(),
            },
        ];
        let panel = tools(&s);
        let group = panel.groups.last().expect("a skills group");
        assert_eq!(group.status, "2 skills");
        assert_eq!(group.reached, "typed in the message box");
        assert!(group.on);
        assert_eq!(group.tools[0].name, "/skill review");
        assert_eq!(group.tools[0].about.as_deref(), Some("Review the diff."));
        assert_eq!(
            group.tools[1].name, "/skill ship\\u{202E}",
            "a name cannot reorder what is shown (R-GUI.5)"
        );
        assert_eq!(group.tools[1].about, None);
        assert!(panel.summary.ends_with(" · 2 skills"), "{}", panel.summary);

        s.agent_skills.truncate(1);
        assert_eq!(tools(&s).groups.last().unwrap().status, "1 skill");
    }

    /// A server's configuration is where its credential is: a key among a
    /// stdio server's arguments, a token in a URL's path, query or user name
    /// (SPEC R-GUI.13). The page is told the scheme and host, or the program's
    /// file name, and nothing else of either.
    #[test]
    fn a_servers_address_and_command_line_do_not_reach_the_page() {
        let panel = tools(&state_with_servers());
        let reached: Vec<&str> = panel.groups.iter().map(|g| g.reached.as_str()).collect();
        assert_eq!(
            reached,
            [
                "built in",
                "https://mcp.example.com:8443",
                "program npx",
                "http://127.0.0.1:7000",
                "typed in the message box"
            ]
        );
        let sent = serde_json::to_string(&panel).unwrap();
        // Made up for this test: none of these is a credential of anything.
        for withheld in [
            "hunter2",
            "me:",
            "abc123",
            "token",
            "v1/sse",
            "frag",
            "sk-live",
            "api-key",
            "@acme",
            "/opt/tools",
        ] {
            assert!(!sent.contains(withheld), "{withheld} was sent: {sent}");
        }
    }

    /// What cannot be read as scheme, host and port is not guessed at: a part
    /// of an address shown by mistake is a credential shown by mistake.
    #[test]
    fn an_address_that_is_not_plainly_a_host_is_shown_as_its_kind_only() {
        for (url, shown) in [
            ("https://[::1]:9000/mcp", "https://[::1]:9000"),
            ("http://[::1]/mcp", "http://[::1]"),
            ("http://[::1]x:80/", "HTTP"),
            ("http://[zz]/", "HTTP"),
            ("https://host.example:/", "HTTP"),
            ("https://host.example:123456/", "HTTP"),
            ("ftp://host.example/", "HTTP"),
            ("http://localhost/", "http://localhost"),
            ("HTTPS://Example.COM", "https://example.com"),
            // A password with a slash in it ends the host early; nothing
            // before an `@` is trusted to be a host.
            ("https://user:123/secret@host.example/mcp", "HTTP"),
            ("https://host.example/a@b", "HTTP"),
            ("https://u:p@host.example/a@b", "HTTP"),
            ("https://u:p@ss@host.example/x", "https://host.example"),
            ("https://key@host.example?x=1", "https://host.example"),
            ("https://user:pw@", "HTTP"),
            ("https://host.example:port/", "HTTP"),
            ("https://ho st.example/", "HTTP"),
            ("host.example/mcp", "HTTP"),
            ("javascript:alert(1)", "HTTP"),
            ("", "HTTP"),
        ] {
            let mut s = state();
            s.mcp_connections.servers = vec![server("x", true, http(url))];
            assert_eq!(tools(&s).groups[1].reached, shown, "{url:?}");
        }
        // A command is one path, started as one, so the program is what
        // follows its last separator, whichever way the path is written and
        // whatever spaces its directories have. A command line written there
        // cannot start, and an argument in it can be a key: none of it is
        // shown.
        for (command, shown) in [
            ("npx", "program npx"),
            ("C:\\Tools\\uvx.exe", "program uvx.exe"),
            (
                "/Users/me/Library/Application Support/x/bin/server",
                "program server",
            ),
            ("C:\\Users\\John Smith\\x.exe", "program x.exe"),
            ("/usr/bin/env TOKEN=abc node", "a program"),
            ("API_KEY=sk-1 node s.js", "a program"),
            ("npx -y @acme/server", "a program"),
            ("npx --api-key sk/live", "a program"),
            ("mytool sk-live-999", "a program"),
            ("  ", "a program"),
            ("/", "a program"),
        ] {
            let mut s = state();
            s.mcp_connections.servers = vec![server(
                "x",
                true,
                McpServerKind::Stdio {
                    command: command.to_string(),
                    args: Vec::new(),
                },
            )];
            assert_eq!(tools(&s).groups[1].reached, shown, "{command:?}");
        }
    }

    /// A tool's name and description are written by whoever runs the server.
    /// They are data (SPEC R-GUI.5): one line, of a length a list can show,
    /// with nothing in it that reorders or hides text.
    #[test]
    fn a_tools_description_is_one_cleaned_line() {
        let mut s = state();
        s.mcp_connections.servers.clear();
        let long = "x".repeat(500);
        s.tools_list = vec![
            tool("a", Some("  First line.  \nSecond line.")),
            tool("b", Some(&long)),
            tool("c", None),
            tool("d", Some(" \n ")),
            tool("e\u{202E}gnp", Some("safe\u{202E}txt")),
        ];
        let group = &tools(&s).groups[0];
        let about: Vec<Option<&str>> = group.tools.iter().map(|t| t.about.as_deref()).collect();
        assert_eq!(about[0], Some("First line."));
        assert_eq!(
            about[1].unwrap().chars().count(),
            201,
            "cut, with an ellipsis"
        );
        assert!(about[1].unwrap().ends_with('…'));
        assert_eq!(about[2], None);
        assert_eq!(about[3], None, "blank is no description");
        assert_eq!(group.tools[4].name, "e\\u{202E}gnp");
        assert_eq!(about[4], Some("safe\\u{202E}txt"));
    }

    // ── clean ────────────────────────────────────────────────────────────────

    /// A right-to-left override makes `/tmp/evil\u{202E}txt.sh` read as another
    /// name. Nothing that reorders, hides or rewrites reaches the page as itself.
    #[test]
    fn characters_that_spoof_are_shown_as_escapes() {
        assert_eq!(
            clean("/tmp/a\u{202E}txt.sh"),
            "/tmp/a\\u{202E}txt.sh",
            "RLO"
        );
        assert_eq!(clean("a\u{200B}b"), "a\\u{200B}b", "zero width");
        assert_eq!(
            clean("x\u{2066}y\u{2069}"),
            "x\\u{2066}y\\u{2069}",
            "isolates"
        );
        assert_eq!(clean("a\u{1b}[2Jb"), "a\\u{001B}[2Jb", "escape");
        assert_eq!(
            clean("a\r\nb\tc"),
            "a\\u{000D}\nb\tc",
            "CR is not a newline"
        );
        assert_eq!(
            clean("plain / path — ünïcode ✓"),
            "plain / path — ünïcode ✓"
        );
    }

    // ── markdown ─────────────────────────────────────────────────────────────

    #[test]
    fn a_reply_becomes_blocks_and_spans() {
        let blocks = markdown(
            "# Title\n\nSome **bold** and `code` and *em*.\n\n- one\n- two\n\n```rust\nlet x = 1;\n```\n",
        );
        assert_eq!(blocks.len(), 4, "{blocks:#?}");
        assert!(matches!(&blocks[0], Block::Heading { level: 1, .. }));
        let Block::Para { spans } = &blocks[1] else {
            panic!("{blocks:#?}")
        };
        assert!(spans.contains(&Span::Text {
            s: "bold".into(),
            em: false,
            strong: true,
            strike: false
        }));
        assert!(spans.contains(&Span::Code {
            s: "code".into(),
            strike: false
        }));
        let Block::List { ordered, items, .. } = &blocks[2] else {
            panic!("{blocks:#?}")
        };
        assert!(!ordered && items.len() == 2);
        assert_eq!(
            blocks[3],
            Block::Code {
                lang: Some("rust".into()),
                text: "let x = 1;".into()
            }
        );
    }

    /// What a model writes is not trusted to be inert: HTML is text, a link is
    /// text with its address beside it, an image is its address and not a fetch.
    #[test]
    fn markup_in_a_reply_is_text_and_links_carry_their_address() {
        let blocks = markdown(
            "see <b onclick=alert(1)>this</b> [click](javascript:alert(1)) ![pic](https://evil/x.png)\n\n<script>alert(2)</script>\n\n<img src=x onerror=alert(3)>",
        );
        let json = serde_json::to_string(&blocks).unwrap();
        // Inline and block HTML alike is a text span: data the page puts in a
        // text node, never something it parses.
        assert!(json.contains("<b onclick=alert(1)>"), "{json}");
        assert!(json.contains("<script>alert(2)</script>"), "{json}");
        assert!(json.contains("<img src=x onerror=alert(3)>"), "{json}");
        assert!(!json.contains(r#""t":"html""#));
        // The link keeps its destination as data, never as markup.
        assert!(
            blocks.iter().any(
                |b| matches!(b, Block::Para { spans } if spans.iter().any(|s| matches!(s,
                Span::Link { s, href, .. } if s == "click" && href == "javascript:alert(1)")))
            ),
            "{json}"
        );
        assert!(
            json.contains(r#""href":"https://evil/x.png""#),
            "an image is a link with its address: {json}"
        );
    }

    #[test]
    fn a_quote_and_an_ordered_list_nest() {
        let blocks = markdown("> quoted\n\n3. three\n4. four\n");
        assert!(matches!(&blocks[0], Block::Quote { blocks } if blocks.len() == 1));
        assert!(matches!(
            &blocks[1],
            Block::List { ordered: true, start: Some(3), items, .. } if items.len() == 2
        ));
    }

    #[test]
    fn an_empty_reply_is_no_blocks() {
        assert!(markdown("").is_empty());
    }

    /// Text a model strikes out is text it took back. Shown plain, the page
    /// would say the opposite of what the reply says.
    #[test]
    fn struck_out_text_is_marked_as_struck() {
        let blocks = markdown("use ~~`npm install`~~ ~~the old way~~ and **~~both~~** here\n");
        let Block::Para { spans } = &blocks[0] else {
            panic!("{blocks:#?}")
        };
        assert!(
            spans.contains(&Span::Text {
                s: "the old way".into(),
                em: false,
                strong: false,
                strike: true
            }),
            "{spans:#?}"
        );
        assert!(
            spans.contains(&Span::Text {
                s: "both".into(),
                em: false,
                strong: true,
                strike: true
            }),
            "{spans:#?}"
        );
        // Code keeps its own look, and says it is struck too.
        assert!(
            spans.contains(&Span::Code {
                s: "npm install".into(),
                strike: true
            }),
            "{spans:#?}"
        );
        // What follows the struck text is not struck.
        let linked = markdown("~~[the guide](https://example.com/old)~~");
        assert!(
            matches!(&linked[0], Block::Para { spans } if spans == &[Span::Link {
                s: "the guide".into(),
                href: "https://example.com/old".into(),
                strike: true
            }]),
            "{linked:#?}"
        );
        assert!(
            spans.contains(&Span::Text {
                s: " here".into(),
                em: false,
                strong: false,
                strike: false
            }),
            "{spans:#?}"
        );
        // A span that is not struck says nothing about it, as before.
        let json = serde_json::to_string(&markdown("plain `code`")).unwrap();
        assert!(!json.contains("strike"), "{json}");
        let json = serde_json::to_string(&blocks).unwrap();
        assert!(
            json.contains(r#"{"t":"text","s":"the old way","strike":true}"#),
            "{json}"
        );
        assert!(
            json.contains(r#"{"t":"code","s":"npm install","strike":true}"#),
            "{json}"
        );
    }

    /// A table reaches the page as a table: its header, its rows and how each
    /// column lines up. It used to arrive as one paragraph a row, the cells
    /// run together with two spaces.
    #[test]
    fn a_table_keeps_its_columns() {
        let blocks = markdown(
            "before\n\n| Name | Count | Note |\n|:-----|------:|:----:|\n| `a.rs` | 12 | **hot** |\n| b.rs | 3 |  |\n\nafter\n",
        );
        assert_eq!(blocks.len(), 3, "{blocks:#?}");
        let Block::Table { align, head, rows } = &blocks[1] else {
            panic!("{blocks:#?}")
        };
        assert_eq!(align, &[Align::Left, Align::Right, Align::Center]);
        let plain = |s: &str| Span::Text {
            s: s.into(),
            em: false,
            strong: false,
            strike: false,
        };
        assert_eq!(
            head,
            &[
                vec![plain("Name")],
                vec![plain("Count")],
                vec![plain("Note")]
            ]
        );
        assert_eq!(rows.len(), 2, "{rows:#?}");
        // A cell keeps its own spans, and an empty cell is still a cell.
        assert_eq!(
            rows[0][0],
            vec![Span::Code {
                s: "a.rs".into(),
                strike: false
            }]
        );
        assert_eq!(
            rows[0][2],
            vec![Span::Text {
                s: "hot".into(),
                em: false,
                strong: true,
                strike: false
            }]
        );
        assert_eq!(rows[1], vec![vec![plain("b.rs")], vec![plain("3")], vec![]]);
        // The text around it is untouched by the table's cells.
        assert_eq!(
            blocks[2],
            Block::Para {
                spans: vec![plain("after")]
            }
        );
    }

    /// A column with no colon in its rule has no alignment of its own, and
    /// what is in a cell is as untrusted as what is in a paragraph.
    #[test]
    fn a_table_cell_is_data_like_any_other_text() {
        let blocks = markdown(
            "| a | b |\n|---|---|\n| <img src=x onerror=alert(1)> | [x](javascript:alert(2)) |\n",
        );
        let Block::Table { align, rows, .. } = &blocks[0] else {
            panic!("{blocks:#?}")
        };
        assert_eq!(align, &[Align::None, Align::None]);
        let json = serde_json::to_string(&blocks).unwrap();
        assert!(json.contains("<img src=x onerror=alert(1)>"), "{json}");
        assert!(!json.contains(r#""t":"html""#), "{json}");
        assert_eq!(
            rows[0][1],
            vec![Span::Link {
                s: "x".into(),
                href: "javascript:alert(2)".into(),
                strike: false
            }]
        );
        // What the page reads: one name per column, in lower case.
        assert!(
            json.contains(r#""t":"table","align":["none","none"]"#),
            "{json}"
        );
    }

    // ── gates ────────────────────────────────────────────────────────────────

    fn scope_gate(state: &mut AppState) {
        let mut gate = ScopeGrantGate::from_request(ScopeGrantRequest {
            decision_id: "q".into(),
            path: "/opt/cache".into(),
            access: ahma_common::config::ScopeAccess::Rw,
            reason: GrantReason::StderrHeuristic,
            tool: Some("cargo".into()),
            context: Default::default(),
        });
        gate.restart_arming(state.caps.wait_for_presentation);
        state.scope_grant = Some(gate);
    }

    /// The same question the terminal shows, from the same renderer, with the
    /// answers this session may not give marked — and saying where they are.
    #[test]
    fn a_question_offers_the_terminals_answers_and_marks_the_ones_this_session_may_not_give() {
        let mut terminal = state();
        scope_gate(&mut terminal);
        let g = gates(&terminal);
        let Some(Gate::Scope {
            decision_id,
            title,
            sections,
            options,
            ..
        }) = g.top
        else {
            panic!("a scope question")
        };
        assert_eq!(decision_id, "q");
        let body =
            ahma_common::grant_prompt::render(&terminal.scope_grant.as_ref().unwrap().request);
        assert_eq!(title, body.title, "the one prompt body, R-PERM.3.4");
        assert_eq!(sections.len(), body.sections.len());
        assert_eq!(
            options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            body.options.iter().map(|o| o.value).collect::<Vec<_>>(),
            "the same choices in the same order"
        );
        assert_eq!(options[0].value, "deny");
        assert!(options.iter().all(|o| o.allowed), "the terminal may save");

        let mut gui = state();
        gui.caps = Capabilities {
            host_commands: false,
            persistent_answers: false,
            wait_for_presentation: true,
            terminal_views: false,
            commands: ahma_tui::state::CommandPolicy::Only {
                allow: &[],
                refused: &[],
            },
        };
        scope_gate(&mut gui);
        let Some(Gate::Scope { options, .. }) = gates(&gui).top else {
            unreachable!()
        };
        let denied: Vec<_> = options.iter().filter(|o| !o.allowed).collect();
        assert!(!denied.is_empty(), "a saving answer exists and is marked");
        assert!(denied.iter().all(|o| o.granting && o.hint.is_some()));
        assert!(
            options[0].allowed && !options[0].granting,
            "deny is always there"
        );
    }

    /// R-PERM.3.4: the page's settings section is the terminal's, from the
    /// same function. Before a saving answer it names the one row it shows;
    /// after a saving key in a session that may save, it is that answer's own
    /// row. No write was refused, so the minimum is read-only, and the section
    /// used to say `access = "ro"` for a read-write answer.
    #[test]
    fn a_questions_settings_section_is_the_one_the_terminal_draws() {
        use ahma_common::scope_grant::GrantDecision;
        fn settings_section(state: &AppState) -> String {
            let Some(Gate::Scope { sections, .. }) = gates(state).top else {
                panic!("a scope question")
            };
            sections
                .into_iter()
                .find(|s| s.heading == "If you choose always")
                .expect("every question has the section")
                .body
        }

        let mut terminal = state();
        scope_gate(&mut terminal);
        let at_rest = settings_section(&terminal);
        assert_eq!(
            at_rest,
            terminal
                .scope_grant
                .as_ref()
                .unwrap()
                .prompt_body()
                .sections
                .last()
                .unwrap()
                .body
        );
        assert!(
            at_rest.contains("for the answer \"read-only, always\""),
            "{at_rest}"
        );
        assert!(at_rest.contains("access = \"ro\"\n"), "{at_rest}");

        terminal.scope_grant.as_mut().unwrap().save_line_for = Some(GrantDecision::GrantRwLease);
        let chosen = settings_section(&terminal);
        assert!(chosen.contains("access = \"rw\"\n"), "{chosen}");
        assert!(chosen.contains("\nexpires_at = "), "{chosen}");
        assert!(!chosen.contains("access = \"ro\""), "{chosen}");
    }

    #[test]
    fn a_web_question_offers_deny_first_and_always_only_where_it_may() {
        let mut gui = state();
        gui.caps.persistent_answers = false;
        gui.web_approval = Some(ahma_tui::state::WebApprovalGate::from_request(
            ahma_common::web_approval::WebApprovalRequest {
                decision_id: "w".into(),
                domain: "example.com".into(),
                url: format!("https://example.com/{}", "a".repeat(400)),
                tool: Some("fetch_webpage".into()),
            },
        ));
        let Some(Gate::Web { url, options, .. }) = gates(&gui).top else {
            panic!()
        };
        assert_eq!(
            options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            ["deny", "once", "session", "always"]
        );
        assert!(options.last().is_some_and(|o| !o.allowed));
        assert!(
            url.chars().count() <= 257,
            "a long address is cut: {}",
            url.len()
        );
        assert!(url.ends_with('…'));
    }

    fn link_gate(host: &str, local: bool) -> ahma_tui::state::LinkAskGate {
        let mut gate =
            ahma_tui::state::LinkAskGate::from_ask(ahma_tui::harness_asks::HarnessLinkAsk {
                workspace: std::env::temp_dir().join("ws"),
                refusal: ahma_common::harness_asks::LinkRefusal {
                    host: host.into(),
                    shown: format!("https://{host}/o/r/pull/12"),
                    local,
                    outside_egress: false,
                    at: 1,
                    harness_pid: Some(std::process::id()),
                    command_digest: None,
                },
                harness_pid: std::process::id(),
            });
        gate.restart_arming(true);
        gate
    }

    fn gui_state() -> AppState {
        let mut gui = state();
        gui.caps = Capabilities {
            host_commands: false,
            persistent_answers: false,
            wait_for_presentation: true,
            terminal_views: false,
            commands: ahma_tui::state::CommandPolicy::Only {
                allow: &[],
                refused: &[],
            },
        };
        gui
    }

    /// SPEC R-LINK.6, R-LINK.7, R-GUI.9: a link a hooked command was refused
    /// is the question every surface shows, ending with the guidance, and
    /// offers the TUI's answers in its order, deny first — with only deny and
    /// this site for this session given here, and each saving answer naming
    /// the grant line that gives it. It waits behind a scope or web question,
    /// as in the terminal, and counts as waiting.
    #[test]
    fn a_link_question_gives_deny_and_this_session_and_says_where_the_rest_are() {
        use link_values::*;
        let mut gui = gui_state();
        gui.link_ask = Some(link_gate("github.com", false));
        let g = gates(&gui);
        assert_eq!(g.waiting, 1);
        let Some(Gate::Link {
            decision_id,
            site,
            workspace,
            text,
            note,
            options,
            confirm,
        }) = g.top
        else {
            panic!("a link question: {:?}", g.top)
        };
        assert_eq!(confirm, None, "no saving answer was pressed");
        let ask = &gui.link_ask.as_ref().unwrap().ask;
        assert_eq!(decision_id, ask.decision_id());
        assert_eq!(site, "github.com");
        assert_eq!(workspace, ask.workspace.display().to_string());
        assert_eq!(text, ask.question().text(), "the one question body");
        assert!(text.ends_with(ahma_common::open_url::GUIDANCE), "{text}");
        assert_eq!(note, ahma_tui::harness_asks::LINK_NOT_PAUSED);
        assert_eq!(
            options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            [
                DENY,
                SESSION,
                ALWAYS_SITE_THIS_REPO,
                ALWAYS_SITE_ALL_REPOS,
                ALWAYS_DOMAIN_THIS_REPO,
                ALWAYS_ANY_THIS_REPO
            ],
            "the TUI's answers, in its order"
        );
        let given: Vec<_> = options
            .iter()
            .filter(|o| o.allowed)
            .map(|o| o.value.as_str())
            .collect();
        assert_eq!(given, [DENY, SESSION], "no saving answer, no \"this time\"");
        assert!(!options[0].granting && options[0].label.contains("default"));
        assert!(options[1..].iter().all(|o| o.granting));
        for saving in options.iter().filter(|o| !o.allowed) {
            let hint = saving.hint.as_deref().unwrap_or_default();
            assert!(
                hint.contains("`ahma tui`") && hint.contains("ahma permissions grant open-url"),
                "{hint}"
            );
        }
        assert!(
            options[2]
                .hint
                .as_deref()
                .is_some_and(|h| h.contains(&format!(
                    "`ahma permissions grant open-url github.com --workspace '{}'`",
                    ask.workspace.display()
                ))),
            "{:?}",
            options[2].hint
        );

        let mut local = gui_state();
        local.link_ask = Some(link_gate("localhost", true));
        local.link_ask_queue.push_back(link_gate("docs.rs", false));
        let g = gates(&local);
        assert_eq!(g.waiting, 2, "the queue counts");
        let Some(Gate::Link { options, .. }) = g.top else {
            panic!()
        };
        assert!(
            options.iter().all(|o| o.value != ALWAYS_ANY_THIS_REPO),
            "no any-site answer for a local site"
        );

        scope_gate(&mut local);
        let g = gates(&local);
        assert!(
            matches!(g.top, Some(Gate::Scope { .. })),
            "a scope question first"
        );
        assert_eq!(g.waiting, 3);
    }

    /// SPEC R-LINK.6, R-GUI.9: the three example links in `ahma web` and
    /// `ahma desktop`: the TUI's rows in its order — the domain row only where
    /// one owner holds the domain — each lasting one naming what it would
    /// save, and only deny and this session given here.
    #[test]
    fn the_three_examples_show_this_repo_first_and_give_deny_and_session() {
        use link_values::*;
        for (host, domain) in [
            ("github.com", Some("github.com")),
            ("api.github.com", Some("github.com")),
            ("someone.github.io", None),
        ] {
            let mut gui = gui_state();
            gui.link_ask = Some(link_gate(host, false));
            let Some(Gate::Link { options, .. }) = gates(&gui).top else {
                panic!("a link question")
            };
            let rows: Vec<(String, String, bool)> = options
                .iter()
                .map(|o| (o.value.clone(), o.label.clone(), o.allowed))
                .collect();
            let mut want = vec![
                (DENY, "Deny (default)".to_string(), true),
                (SESSION, "This site, this session".into(), true),
                (
                    ALWAYS_SITE_THIS_REPO,
                    format!("Always for {host} — this repo only"),
                    false,
                ),
                (
                    ALWAYS_SITE_ALL_REPOS,
                    format!("Always for {host} — all repos"),
                    false,
                ),
            ];
            want.extend(domain.map(|d| {
                (
                    ALWAYS_DOMAIN_THIS_REPO,
                    format!("Always for {d} and *.{d} — this repo only"),
                    false,
                )
            }));
            want.push((
                ALWAYS_ANY_THIS_REPO,
                "Always for any site — this repo only".into(),
                false,
            ));
            let want: Vec<_> = want
                .into_iter()
                .map(|(v, l, a)| (v.to_string(), l, a))
                .collect();
            assert_eq!(rows, want, "{host}");
            if domain.is_some() {
                let hint = options
                    .iter()
                    .find(|o| o.value == ALWAYS_DOMAIN_THIS_REPO)
                    .and_then(|o| o.hint.clone())
                    .unwrap_or_default();
                assert!(hint.contains("--and-subdomains --workspace"), "{hint}");
            }
        }
    }

    // ── the step of a saving answer ──────────────────────────────────────────

    /// A session that reports what it shows and may save. No session of this
    /// crate is one yet (SPEC R-GUI.16): the step is drawn for the first that
    /// is.
    fn window_state() -> AppState {
        let mut window = gui_state();
        window.caps.persistent_answers = true;
        window
    }

    /// Long enough ago for a question shown then to have been read.
    fn long_ago() -> std::time::Instant {
        std::time::Instant::now() - ahma_tui::state::GRANT_ARMING_DELAY * 2
    }

    /// A web question about `domain`, shown and read.
    fn web_question(state: &mut AppState, domain: &str) {
        let mut gate = ahma_tui::state::WebApprovalGate::from_request(
            ahma_common::web_approval::WebApprovalRequest {
                decision_id: "w".into(),
                domain: domain.into(),
                url: format!("https://{domain}/x"),
                tool: Some("fetch_webpage".into()),
            },
        );
        gate.shown_at = long_ago();
        state.web_approval = Some(gate);
    }

    /// SPEC R-GUI.16: the step is the controller's, sent as data: which answer
    /// was pressed once and the terminal's own words for what it writes, with
    /// the label of the button that saves. With no answer pressed there is
    /// none, and a session that may not save never has one.
    #[test]
    fn a_question_carries_the_step_of_the_saving_answer_pressed_once() {
        use ahma_tui::controller::{self, Refused, WebAnswer};
        let mut window = window_state();
        web_question(&mut window, "example.com");
        let Some(Gate::Web {
            confirm, options, ..
        }) = gates(&window).top
        else {
            panic!("a web question")
        };
        assert_eq!(confirm, None, "nothing was pressed");
        assert!(options.iter().all(|o| o.allowed), "this session may save");

        assert_eq!(
            controller::answer_web_approval(&mut window, "w", WebAnswer::Always),
            Err(Refused::NeedsConfirmation)
        );
        let Some(Gate::Web {
            confirm: Some(step),
            ..
        }) = gates(&window).top
        else {
            panic!("the step of the answer pressed")
        };
        let said = controller::save_step(&window).expect("the controller's step");
        assert!(
            said.text.contains("\"example.com\"")
                && said.text.contains("[web].always_allow")
                && said.text.contains("~/.ahma/settings.toml"),
            "{}",
            said.text
        );
        assert_eq!(
            step,
            GateConfirm {
                value: "always".into(),
                heading: said.heading.clone(),
                text: said.text.clone(),
                warning: None,
                save_label: "Save: Always allow this host".into(),
            }
        );

        let mut browser = gui_state();
        web_question(&mut browser, "example.com");
        assert_eq!(
            controller::answer_web_approval(&mut browser, "w", WebAnswer::Always),
            Err(Refused::NotAllowed)
        );
        let Some(Gate::Web {
            confirm, options, ..
        }) = gates(&browser).top
        else {
            panic!("a web question")
        };
        assert_eq!(confirm, None, "refused, so no step opened");
        assert!(
            options
                .last()
                .is_some_and(|o| !o.allowed && o.hint.is_some())
        );
        // Were a step open in its state all the same, it is not sent: there
        // is no answer here for its button to send.
        browser.web_approval.as_mut().unwrap().confirm_always = true;
        assert!(controller::save_step(&browser).is_some());
        let Some(Gate::Web { confirm, .. }) = gates(&browser).top else {
            panic!("a web question")
        };
        assert_eq!(confirm, None);
    }

    /// SPEC R-GUI.16: every kind of question carries the step of its own
    /// saving answer, and only the question on top has one. A link question's
    /// step has the any-site warning for that answer and no other; a scope
    /// question's is the settings section holding the row that answer writes.
    #[test]
    fn every_kind_of_question_carries_its_own_step() {
        use ahma_tui::controller::{self, LinkChoice, ToolAnswer};
        fn label_of(options: &[GateOption], value: &str) -> String {
            let option = options.iter().find(|o| o.value == value);
            option.expect("the step's answer is listed").label.clone()
        }

        let mut window = window_state();
        let mut tool = ahma_tui::state::ApprovalGate::new("op1", "list_dir", "list the folder");
        tool.shown_at = long_ago();
        window.approval = Some(tool);
        let _ = controller::answer_tool_approval(&mut window, "op1", ToolAnswer::Always);
        let Some(Gate::Tool {
            confirm: Some(step),
            ..
        }) = gates(&window).top
        else {
            panic!("a tool approval's step")
        };
        assert_eq!(step.value, "always");
        assert_eq!(step.save_label, "Save: Always allow this tool");
        assert!(
            step.text.contains("`list_dir`") && step.text.contains("~/.ahma/settings.toml"),
            "{}",
            step.text
        );
        assert_eq!(step.warning, None);

        // A link question on top of it: the step underneath is not its own.
        let mut asked = link_gate("github.com", false);
        asked.awaiting_presentation = false;
        asked.shown_at = long_ago();
        let id = asked.decision_id.clone();
        window.link_ask = Some(asked);
        let Some(Gate::Link { confirm, .. }) = gates(&window).top else {
            panic!("a link question")
        };
        assert_eq!(confirm, None, "the question on top has no step");
        let _ = controller::answer_link_ask(&mut window, &id, LinkChoice::AlwaysAnyThisRepo);
        let Some(Gate::Link {
            confirm: Some(step),
            options,
            ..
        }) = gates(&window).top
        else {
            panic!("a link question's step")
        };
        assert_eq!(step.value, link_values::ALWAYS_ANY_THIS_REPO);
        assert_eq!(
            step.warning.as_deref(),
            Some(ahma_common::open_url::ANY_SITE_WARNING)
        );
        assert_eq!(
            step.save_label,
            format!("Save: {}", label_of(&options, &step.value))
        );
        let _ = controller::answer_link_ask(&mut window, &id, LinkChoice::AlwaysSiteThisRepo);
        let Some(Gate::Link {
            confirm: Some(step),
            ..
        }) = gates(&window).top
        else {
            panic!("the other answer's step")
        };
        assert_eq!(step.value, link_values::ALWAYS_SITE_THIS_REPO);
        assert_eq!(step.warning, None);
        assert!(step.text.contains("\"github.com\""), "{}", step.text);

        // A scope question on top of them all.
        scope_gate(&mut window);
        let scope = window.scope_grant.as_mut().unwrap();
        scope.awaiting_presentation = false;
        scope.shown_at = long_ago();
        let Some(Gate::Scope { confirm, .. }) = gates(&window).top else {
            panic!("a scope question")
        };
        assert_eq!(confirm, None, "the question on top has no step");
        let _ = controller::answer_scope_grant(&mut window, "q", "read-write-24h");
        let Some(Gate::Scope {
            confirm: Some(step),
            options,
            ..
        }) = gates(&window).top
        else {
            panic!("a scope question's step")
        };
        assert_eq!(step.value, "read-write-24h");
        assert_eq!(step.heading, ahma_common::grant_prompt::SAVE_HEADING);
        assert!(
            step.text.contains("access = \"rw\"\n") && step.text.contains("\nexpires_at = "),
            "{}",
            step.text
        );
        assert_eq!(
            step.save_label,
            format!("Save: {}", label_of(&options, "read-write-24h"))
        );
    }

    /// SPEC R-GUI.5: what a step shows is cleaned like everything else the
    /// page is sent. A host name cannot put a right-to-left override into the
    /// line a human is asked to save.
    #[test]
    fn a_steps_text_is_cleaned() {
        use ahma_tui::controller::{self, WebAnswer};
        let mut window = window_state();
        web_question(&mut window, "exa\u{202E}mple.com");
        let _ = controller::answer_web_approval(&mut window, "w", WebAnswer::Always);
        let Some(Gate::Web {
            confirm: Some(step),
            ..
        }) = gates(&window).top
        else {
            panic!("a step")
        };
        assert!(!step.text.contains('\u{202E}'), "{:?}", step.text);
        assert!(step.text.contains("exa\\u{202E}mple.com"), "{}", step.text);
    }

    /// SPEC R-GUI.9: in a session that may not save, the answers shown as not
    /// its to give are exactly the ones the controller calls saving
    /// (`controller::is_saving_answer`), which is what the page's server
    /// refuses by. Each is spelled so that the page can say it: what refuses
    /// it is the session, not the shape of the bytes.
    #[test]
    fn the_answers_marked_not_given_here_are_exactly_the_ones_that_save() {
        use serde_json::json;
        /// Check every answer of the question on top; returns how many save.
        fn check(state: &AppState) -> usize {
            let top = gates(state).top.expect("a question is asked");
            let sent = serde_json::to_value(&top).unwrap();
            let kind = sent["kind"].as_str().unwrap().to_string();
            let id = sent
                .get("decision_id")
                .or_else(|| sent.get("op_id"))
                .and_then(|id| id.as_str())
                .expect("a question names itself")
                .to_string();
            let (Gate::Scope { options, .. }
            | Gate::Web { options, .. }
            | Gate::Link { options, .. }
            | Gate::Tool { options, .. }) = top;
            let mut saving = 0;
            for o in options {
                let wire = match kind.as_str() {
                    "scope" => {
                        json!({"type": "answer_scope_grant", "decision_id": id, "option": o.value})
                    }
                    "web" => {
                        json!({"type": "answer_web_approval", "decision_id": id, "answer": o.value})
                    }
                    "link" => {
                        json!({"type": "answer_link_ask", "decision_id": id, "answer": o.value})
                    }
                    _ => json!({"type": "answer_tool_approval", "op_id": id, "answer": o.value}),
                };
                let intent: WireIntent = serde_json::from_value(wire)
                    .unwrap_or_else(|e| panic!("{kind} {}: the page cannot say it: {e}", o.value));
                let saves = ahma_tui::controller::is_saving_answer(
                    state,
                    &crate::frontend::to_intent(intent),
                );
                assert_eq!(!o.allowed, saves, "{kind} {}", o.value);
                saving += usize::from(saves);
            }
            saving
        }

        let mut browser = gui_state();
        browser.approval = Some(ahma_tui::state::ApprovalGate::new(
            "op1",
            "list_dir",
            "list the folder",
        ));
        assert_eq!(check(&browser), 1, "always allow");
        browser.link_ask = Some(link_gate("github.com", false));
        assert_eq!(check(&browser), 4, "the four lasting answers");
        web_question(&mut browser, "example.com");
        assert_eq!(check(&browser), 1, "always");
        scope_gate(&mut browser);
        assert!(check(&browser) >= 2, "always and a 24-hour lease");
    }

    /// The values the page sends back, as `links::policy::LinkChoice::value`
    /// spells them (pinned here so a rename is seen).
    mod link_values {
        pub const DENY: &str = "deny";
        pub const SESSION: &str = "session";
        pub const ALWAYS_SITE_THIS_REPO: &str = "always-site-this-repo";
        pub const ALWAYS_SITE_ALL_REPOS: &str = "always-site-all-repos";
        pub const ALWAYS_DOMAIN_THIS_REPO: &str = "always-domain-this-repo";
        pub const ALWAYS_ANY_THIS_REPO: &str = "always-any-site-this-repo";
    }

    #[test]
    fn with_nothing_asked_there_is_no_gate() {
        let g = gates(&state());
        assert!(g.top.is_none() && g.waiting == 0);
    }

    // ── a whole view ─────────────────────────────────────────────────────────

    #[test]
    fn a_whole_view_carries_every_region_and_serializes() {
        let mut s = state();
        s.chat.push(ChatEntry::User {
            text: "hello".into(),
            payload: None,
            started_at: None,
            duration_ms: None,
        });
        s.chat.push(ChatEntry::Assistant {
            content: "hi **there**".into(),
            streaming: false,
        });
        let v = view(&s, 3);
        assert_eq!((v.protocol, v.rev), (PROTOCOL, 3));
        assert!(v.header.is_some() && v.work.is_some() && v.log.is_some() && v.gates.is_some());
        let chat = v.chat.as_ref().unwrap();
        assert_eq!(chat.entries.len(), 2);
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["chat"]["entries"][0]["kind"], "user");
        assert_eq!(json["chat"]["entries"][1]["kind"], "assistant");
    }

    /// Whatever a path or a title says, it reaches the page cleaned.
    #[test]
    fn what_a_row_names_is_cleaned_before_it_is_sent() {
        let mut s = state();
        let mut op = Operation::new("op1\u{202E}", "run_terminal_command", OpStatus::Running);
        op.title = Some("rm \u{202E}txt.sh".into());
        s.operations.push(op);
        let r = row(&s.operations[0], false, vec![]);
        assert!(
            !r.id.contains('\u{202E}') && !r.title.contains('\u{202E}'),
            "{r:?}"
        );
    }
}
