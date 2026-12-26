//! What crosses between the server and the page (SPEC R-GUI.4, R-GUI.5).
//!
//! The server decides everything a human is shown and every choice they are
//! offered; the page lays it out. So the view is data — labels, ordering, what is
//! enabled, which answers a question offers — and the page sends back only
//! [`WireIntent`]s and [`WireReport`]s, an allow-list that is a strict subset of
//! what the session can do and rejects what it does not know.
//!
//! An answer that is saved can be said here (SPEC R-GUI.16). Whether it is
//! taken is not decided by the shape of the bytes: the page's server refuses
//! one for a session that may not save (`frontend.rs`), and the controller
//! refuses it again (R-GUI.9).
//!
//! The bytes are pinned by the tests in this module and by `tests/golden`: the
//! page's hand-written types are checked against the same fixtures, so the two
//! cannot drift apart silently.

use serde::{Deserialize, Serialize};

/// Bumped when the shape changes incompatibly. The page refuses a server of a
/// protocol it does not speak, and says so.
pub const PROTOCOL: u32 = 1;

// ── Server → page ────────────────────────────────────────────────────────────

/// One update of the view: only the regions that changed since the last one the
/// page was sent, or all of them on connect.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct View {
    pub protocol: u32,
    pub rev: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<Header>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<Chat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<Log>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gates: Option<Gates>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Commands>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<Dialogs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Tools>,
}

/// What ahma can call (SPEC R-GUI.13): its own tools, then each configured
/// external MCP server. A region of its own because it changes when a server
/// is added or answers, not while a reply streams.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Tools {
    /// The panel in one line, for when it is closed.
    pub summary: String,
    pub groups: Vec<ToolGroup>,
}

/// ahma itself, or one external MCP server.
///
/// There is no field here for a server's address or command line, on purpose:
/// either can hold a credential, and `reached` is the only part of them the
/// page is ever told.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolGroup {
    /// Stable for the page's bookkeeping; a server called `ahma` has its own.
    pub key: String,
    pub title: String,
    /// For ahma: the model is given these tools. For a server: it is enabled.
    pub on: bool,
    /// `built in`, a scheme and host, or a program's file name.
    pub reached: String,
    /// `12 tools`, `no tools found yet`, `off`.
    pub status: String,
    /// What was found on it, named as each is called.
    pub tools: Vec<Tool>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    /// The first line of its description.
    pub about: Option<String>,
    /// What the saved answers or team policy say about a call to it in this
    /// folder, when they say anything (SPEC R-GUI.13).
    pub mark: Option<ToolMark>,
}

/// A mark on a tool: which one, for the page's styling, and its words (the
/// session's, so `/tools` says the same).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct ToolMark {
    pub kind: &'static str,
    pub label: &'static str,
}

/// The dialog a command opened, or none. A region of its own, so that it is
/// sent when it opens, changes or closes and not with every streamed token.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Dialogs {
    pub open: Option<Dialog>,
}

/// A dialog as data: the page draws what is here and decides nothing. What a
/// choice does is the controller's, as for a question's answers.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Dialog {
    /// Names it in `close_dialog` and `choose_in_dialog`, so that an answer
    /// meant for a dialog that has gone is refused as stale.
    pub id: String,
    pub title: String,
    /// What it says, in order.
    pub sections: Vec<DialogSection>,
    /// What can be chosen in it. Empty when it only informs.
    pub choices: Vec<DialogChoice>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DialogSection {
    pub heading: Option<String>,
    pub rows: Vec<DialogRow>,
}

/// A line of a dialog: a sentence, or a term (a key, a command, a label) and
/// what it means.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DialogRow {
    pub term: Option<String>,
    pub text: String,
}

/// A row that can be chosen. `value` is both what is shown and what the page
/// sends back to choose it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DialogChoice {
    pub value: String,
    /// The one in use now.
    pub current: bool,
}

/// The slash commands, for the page's `/` menu. Its own region because it does
/// not change while a reply streams, so it is sent once and not with every
/// token.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Commands {
    pub items: Vec<Command>,
    /// The headings a menu groups them under, in the order it shows them
    /// (`ahma_tui/SPEC.md` R-UI.7).
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Command {
    /// As advertised, with its argument placeholders: `/mcp add http <url> [name]`.
    pub command: String,
    /// What a menu calls it: `Add an HTTP MCP server`.
    pub title: String,
    pub about: String,
    /// One of `Commands::categories`.
    pub category: String,
    /// Another spelling of a command also listed (`/?` for `/help`). A menu
    /// shows a command once; what can be typed lists every spelling.
    pub alias: bool,
    /// Why this session does not run it, and where it is done (SPEC R-GUI.9).
    /// `None`: it runs here. The page shows a refused command, disabled, with
    /// this beside it; whether it runs is decided where the text is parsed.
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Header {
    pub workspace: String,
    /// The per-user hub answers.
    pub hub: bool,
    /// The MCP server answers.
    pub server: bool,
    pub transport: String,
    pub sandbox: Sandbox,
    pub model: Option<String>,
    pub counts: Counts,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Sandbox {
    /// What the sandbox is, in the words every surface uses.
    pub label: String,
    pub enforced: bool,
    /// ahma is the only thing confining commands.
    pub sole_authority: bool,
    /// The loud disclosure when it is not (SPEC R7).
    pub disclosure: Option<String>,
    pub note: Option<String>,
    pub write: Vec<String>,
    pub read: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Counts {
    pub running: usize,
    pub queued: usize,
    pub succeeded: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Work {
    /// Every project, not just the one this session was opened in.
    pub all_projects: bool,
    pub project: Option<String>,
    pub sections: Vec<Section>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Section {
    /// Stable across re-registration: what an intent names.
    pub key: String,
    /// `client`, `hooks`, `ended` or `local`.
    pub kind: &'static str,
    pub title: String,
    pub scope: String,
    pub running: bool,
    pub counts: Counts,
    pub latest: Option<Latest>,
    pub open: bool,
    /// Only for the open section.
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Latest {
    pub title: String,
    pub status: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Row {
    /// The operation's id, and the instance that ran it: together what an
    /// intent about it names (SPEC R24.10.6).
    pub id: String,
    pub instance: Option<String>,
    pub title: String,
    pub status: &'static str,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<u64>,
    /// Ran outside the sandbox (SPEC R-HUB.9); shown wherever the row is.
    pub unsandboxed: bool,
    pub denial: Option<Denial>,
    pub cancellable: bool,
    pub expanded: bool,
    /// The tail of its output, for the expanded row.
    pub output: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Denial {
    pub path: String,
    /// `read-only` or `read-write`.
    pub access: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Chat {
    pub entries: Vec<Entry>,
    pub turn: Option<Turn>,
    /// Which window the next turn goes to, by its key; `None` is ahma.
    pub target: Option<String>,
    /// What the work list calls that window (`ahma_tui/SPEC.md` R-UI.8).
    pub target_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Turn {
    /// `loading`, `reading`, `thinking`, `writing`, `tool` or `awaiting-you`.
    pub phase: &'static str,
    pub tool: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        id: u64,
        text: String,
    },
    Assistant {
        id: u64,
        blocks: Vec<Block>,
        streaming: bool,
    },
    Thinking {
        id: u64,
        text: String,
        streaming: bool,
    },
    Tool {
        id: u64,
        name: String,
        title: String,
        args: String,
        result: Option<String>,
        failed: bool,
    },
    Notice {
        id: u64,
        text: String,
    },
}

/// A reply, parsed in Rust into blocks and spans, so the page never sees markup
/// it could be made to interpret (SPEC R-GUI.5).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Block {
    Para {
        spans: Vec<Span>,
    },
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    Code {
        lang: Option<String>,
        text: String,
    },
    List {
        ordered: bool,
        start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    Quote {
        blocks: Vec<Block>,
    },
    /// A table: one alignment per column, the header's cells, then each row's.
    /// A cell is spans, never blocks: Markdown allows nothing else in one.
    Table {
        align: Vec<Align>,
        head: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Rule,
}

/// How a table column's cells line up. `None` is a column whose rule has no
/// colon: the page's own default, not "left".
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Span {
    Text {
        s: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        em: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        strong: bool,
        /// Struck out by the writer (`~~text~~`): text they took back.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        strike: bool,
    },
    Code {
        s: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        strike: bool,
    },
    /// Shown with its destination; never followed by the page.
    Link {
        s: String,
        href: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        strike: bool,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Log {
    pub lines: Vec<LogLine>,
    pub files: Vec<String>,
    pub active: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogLine {
    pub ts: String,
    /// `info`, `warn` or `error`.
    pub level: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Gates {
    /// Questions waiting, the one shown included.
    pub waiting: usize,
    pub top: Option<Gate>,
}

/// The question a human is being asked, with every answer it offers.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Gate {
    /// A sandbox-scope question (SPEC R-PERM.3.4): the body is the one every
    /// surface shows.
    Scope {
        decision_id: String,
        title: String,
        sections: Vec<GateSection>,
        options: Vec<GateOption>,
        advice: Option<String>,
        confirm: Option<GateConfirm>,
    },
    /// A web-egress question.
    Web {
        decision_id: String,
        domain: String,
        url: String,
        tool: Option<String>,
        options: Vec<GateOption>,
        confirm: Option<GateConfirm>,
    },
    /// A link a hooked command was refused (SPEC R-LINK.6), asked here before
    /// the harness dialog would: the question every surface shows.
    Link {
        decision_id: String,
        /// The site, on a line of its own (ASCII; R-LINK.7).
        site: String,
        /// The repo the refused command ran in: what a session answer is bound to.
        workspace: String,
        /// `links::policy::LinkQuestion::text`: the site, the address, its notes
        /// and the guidance (R-LINK.7).
        text: String,
        /// That nothing waits on the command, so an answer applies when it runs
        /// again.
        note: String,
        options: Vec<GateOption>,
        confirm: Option<GateConfirm>,
    },
    /// The chat's tool-approval gate.
    Tool {
        op_id: String,
        tool: String,
        description: String,
        note: Option<String>,
        options: Vec<GateOption>,
        confirm: Option<GateConfirm>,
    },
}

/// The second step of a saving answer (SPEC R-GUI.16): what the answer writes
/// and where, in the session's words (`ahma_tui::controller::save_step`).
/// Present only after that answer was pressed once, in a session that may
/// save. The page draws it under the answers and composes none of it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GateConfirm {
    /// The [`GateOption::value`] the step is for. Saving sends that answer
    /// again.
    pub value: String,
    /// What `text` is, as a title above it.
    pub heading: String,
    /// What the answer writes and where, as the terminal shows it. May hold
    /// newlines.
    pub text: String,
    /// What to read before it: the any-site warning of a link question.
    pub warning: Option<String>,
    /// The label of the button that saves.
    pub save_label: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GateSection {
    pub heading: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GateOption {
    /// What an intent names (`read-write-session`, `once`, `reject`).
    pub value: String,
    pub label: String,
    /// Takes access rather than refusing it.
    pub granting: bool,
    /// This session may give it. A saved answer is not given in a session
    /// that may not save, and says where it is (SPEC R-GUI.9).
    pub allowed: bool,
    pub hint: Option<String>,
}

// ── Page → server ────────────────────────────────────────────────────────────

/// What the page may ask. A strict subset of [`ahma_tui::controller::Intent`]:
/// no host command and no setting is expressible, and a field the server does
/// not know is refused rather than ignored. An answer that is saved is
/// expressible (SPEC R-GUI.16); the session it is sent to decides whether it
/// may be given (R-GUI.9).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireIntent {
    Submit {
        text: String,
    },
    // Struct variants, even with no fields: serde does not deny unknown fields on
    // a unit variant of an internally tagged enum, and an intent that carries
    // something this server does not know is refused, not ignored.
    CancelTurn {},
    AnswerScopeGrant {
        decision_id: String,
        option: String,
    },
    ToggleScopeGrantDetail {
        decision_id: String,
    },
    AnswerWebApproval {
        decision_id: String,
        answer: WireWebAnswer,
    },
    AnswerLinkAsk {
        decision_id: String,
        answer: WireLinkAnswer,
    },
    AnswerToolApproval {
        op_id: String,
        answer: WireToolAnswer,
    },
    CancelOp {
        id: String,
        instance: Option<String>,
    },
    ReRaiseGrant {
        id: String,
        instance: Option<String>,
    },
    /// "Ask about this" on a work row (`ahma_tui/SPEC.md` R-UI.9).
    AskAbout {
        id: String,
        instance: Option<String>,
    },
    OpenSection {
        key: Option<String>,
    },
    ChatWith {
        key: String,
    },
    /// Back to ahma from a window's chat (`ahma_tui/SPEC.md` R-UI.8).
    ChatWithAhma {},
    ToggleOpOutput {
        id: String,
        instance: Option<String>,
    },
    ToggleProjectFilter {},
    /// Close the dialog a command opened.
    CloseDialog {
        id: String,
    },
    /// Choose a row of a picker (`/model`, `/provider`, a step of `/connect`)
    /// by its text.
    ChooseInDialog {
        id: String,
        value: String,
    },
}

/// `always` is saved to settings: it is refused in a session that may not save
/// (SPEC R-GUI.9), and where it may be given it takes a second step
/// (R-GUI.16).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireWebAnswer {
    Deny,
    Once,
    Session,
    Always,
}

/// The answers a hooked command's refused link takes (SPEC R-LINK.6), spelled
/// as `links::policy::LinkChoice::value` spells them. There is no "this time",
/// since nothing waits on the command. The four lasting answers are held to
/// the same rules as `always` in [`WireWebAnswer`].
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WireLinkAnswer {
    Deny,
    Session,
    AlwaysSiteThisRepo,
    AlwaysSiteAllRepos,
    AlwaysDomainThisRepo,
    #[serde(rename = "always-any-site-this-repo")]
    AlwaysAnyThisRepo,
}

/// `always` is saved, as for [`WireWebAnswer`].
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireToolAnswer {
    Reject,
    Once,
    Always,
}

/// What a tab asks to see of the workspace's files (SPEC R-GUI.14): the
/// names walked down from the workspace, never a path of its own making.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WireFilesRequest {
    pub path: Vec<String>,
}

/// One folder, as the tab that asked for it shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WireFolder {
    pub entries: Vec<WireFileEntry>,
    /// There are more entries than these.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WireFileEntry {
    /// The name as it is, to ask for the entry with. Never shown.
    pub name: String,
    /// The name as it is shown: cleaned, on one line.
    pub label: String,
    pub is_dir: bool,
    /// A file's size as a person reads it; a folder has none.
    pub size: Option<String>,
}

/// What a tab asks to find among the workspace's files (SPEC R-GUI.14): part
/// of a file's name as it is typed. It names no place: the whole workspace is
/// searched, and the worker looks for the text in the paths it would list.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WireFilesFind {
    pub query: String,
}

/// The files a search found, as the tab that asked for them lists them.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WireFound {
    pub files: Vec<WireFoundFile>,
    /// More files matched than these.
    pub truncated: bool,
}

/// One file a search found. A file whose path would have to be cleaned to be
/// shown is not sent at all, so `path` is shown as it is.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WireFoundFile {
    /// Its path below the workspace, with `/` between its parts.
    pub path: String,
    /// What naming the file in a message writes: the path, between backticks
    /// when it holds white space (`ahma_tui` R24.17.3).
    pub written: String,
    /// Its size as a person reads it.
    pub size: String,
}

/// One document, as the tab that asked for it shows it: Markdown as the tree
/// a reply is (SPEC R-GUI.5), any other text cleaned.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireDocument {
    Markdown { blocks: Vec<Block> },
    Text { text: String },
}

/// What a tab tells the server about what it is showing.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireReport {
    /// The question is on screen, in a visible, focused document.
    GateVisible { decision_id: String },
    /// The tab can no longer be read: hidden, blurred or the question went.
    GateHidden { decision_id: String },
    /// Whether the text of the open step of a saving answer is wholly on
    /// screen, in a visible, focused document (SPEC R-GUI.16).
    GateSaveLine { decision_id: String, visible: bool },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The bytes of what the page sends are fixed, and anything else is
    /// refused: an unknown intent, an extra field, an answer no question has.
    #[test]
    fn the_page_can_say_only_what_the_allow_list_names() {
        let ok = |v: serde_json::Value| serde_json::from_value::<WireIntent>(v);
        // Who the next message goes to: a window by its key, or ahma.
        assert_eq!(
            ok(json!({"type": "chat_with", "key": "w"})).unwrap(),
            WireIntent::ChatWith { key: "w".into() }
        );
        assert_eq!(
            ok(json!({"type": "chat_with_ahma"})).unwrap(),
            WireIntent::ChatWithAhma {}
        );
        assert!(ok(json!({"type": "chat_with_ahma", "key": "w"})).is_err());
        // Asking about an operation names it as cancelling does.
        assert_eq!(
            ok(json!({"type": "ask_about", "id": "op_1", "instance": "a"})).unwrap(),
            WireIntent::AskAbout {
                id: "op_1".into(),
                instance: Some("a".into())
            }
        );
        assert!(ok(json!({"type": "ask_about"})).is_err());
        assert_eq!(
            ok(json!({"type": "submit", "text": "hello"})).unwrap(),
            WireIntent::Submit {
                text: "hello".into()
            }
        );
        assert_eq!(
            ok(json!({"type": "answer_scope_grant", "decision_id": "d", "option": "read-write-session"}))
                .unwrap(),
            WireIntent::AnswerScopeGrant {
                decision_id: "d".into(),
                option: "read-write-session".into()
            }
        );
        assert_eq!(
            ok(json!({"type": "answer_web_approval", "decision_id": "d", "answer": "session"}))
                .unwrap(),
            WireIntent::AnswerWebApproval {
                decision_id: "d".into(),
                answer: WireWebAnswer::Session
            }
        );
        assert_eq!(
            ok(json!({"type": "close_dialog", "id": "help"})).unwrap(),
            WireIntent::CloseDialog { id: "help".into() }
        );
        assert_eq!(
            ok(json!({"type": "choose_in_dialog", "id": "model", "value": "ollama / llama3"}))
                .unwrap(),
            WireIntent::ChooseInDialog {
                id: "model".into(),
                value: "ollama / llama3".into()
            }
        );
        for refused in [
            json!({"type": "close_dialog"}),
            json!({"type": "close_dialog", "id": "help", "save": true}),
            json!({"type": "choose_in_dialog", "id": "model", "index": 0}),
            json!({"type": "answer_web_approval", "decision_id": "d", "answer": "forever"}),
            json!({"type": "answer_tool_approval", "op_id": "o", "answer": "session"}),
            json!({"type": "run_host_command", "command": "id"}),
            json!({"type": "submit", "text": "x", "persist": true}),
            json!({"type": "cancel_turn", "extra": 1}),
            json!({"text": "no type"}),
            json!("a string"),
        ] {
            assert!(ok(refused.clone()).is_err(), "{refused} must be refused");
        }
    }

    /// SPEC R-GUI.16: an answer that is saved can be said, in the one spelling
    /// its question has, and nothing rides along with it: there is no field
    /// that says "confirmed". Saving is the same answer sent a second time.
    /// Whether either is taken is the session's to decide (R-GUI.9), not the
    /// shape of the bytes.
    #[test]
    fn a_saved_answer_can_be_said_and_carries_nothing_else() {
        let ok = |v: serde_json::Value| serde_json::from_value::<WireIntent>(v);
        assert_eq!(
            ok(json!({"type": "answer_web_approval", "decision_id": "d", "answer": "always"}))
                .unwrap(),
            WireIntent::AnswerWebApproval {
                decision_id: "d".into(),
                answer: WireWebAnswer::Always
            }
        );
        assert_eq!(
            ok(json!({"type": "answer_tool_approval", "op_id": "o", "answer": "always"})).unwrap(),
            WireIntent::AnswerToolApproval {
                op_id: "o".into(),
                answer: WireToolAnswer::Always
            }
        );
        for refused in [
            json!({"type": "answer_web_approval", "decision_id": "d", "answer": "Always"}),
            json!({"type": "answer_web_approval", "decision_id": "d", "answer": "always", "confirmed": true}),
            json!({"type": "answer_tool_approval", "op_id": "o", "answer": "always", "confirmed": true}),
            json!({"type": "answer_scope_grant", "decision_id": "d", "option": "read-write", "confirmed": true}),
        ] {
            assert!(ok(refused.clone()).is_err(), "{refused} must be refused");
        }
    }

    /// SPEC R-LINK.6: the answer to a hooked command's refused link is deny,
    /// this site for this session, or one of the four lasting answers, each
    /// spelled as `LinkChoice::value` spells it. "This time" is not one, since
    /// nothing waits on the command, and a value an older build sent with
    /// another meaning is not one either.
    #[test]
    fn a_link_answer_is_one_the_question_has_in_its_one_spelling() {
        let ok = |v: serde_json::Value| serde_json::from_value::<WireIntent>(v);
        for (raw, answer) in [
            ("deny", WireLinkAnswer::Deny),
            ("session", WireLinkAnswer::Session),
            ("always-site-this-repo", WireLinkAnswer::AlwaysSiteThisRepo),
            ("always-site-all-repos", WireLinkAnswer::AlwaysSiteAllRepos),
            (
                "always-domain-this-repo",
                WireLinkAnswer::AlwaysDomainThisRepo,
            ),
            (
                "always-any-site-this-repo",
                WireLinkAnswer::AlwaysAnyThisRepo,
            ),
        ] {
            assert_eq!(
                ok(json!({"type": "answer_link_ask", "decision_id": "l", "answer": raw})).unwrap(),
                WireIntent::AnswerLinkAsk {
                    decision_id: "l".into(),
                    answer
                }
            );
        }
        for refused in [
            "once",
            "always",
            "always-site",
            "always-any-site",
            "always-any-this-repo",
            "always_site_this_repo",
        ] {
            assert!(
                ok(json!({"type": "answer_link_ask", "decision_id": "l", "answer": refused}))
                    .is_err(),
                "{refused} must be refused"
            );
        }
        assert!(
            ok(json!({"type": "answer_link_ask", "decision_id": "l", "answer": "deny", "x": 1}))
                .is_err()
        );
    }

    /// SPEC R-GUI.16: the step of a saving answer is data beside the answers.
    /// A question with none says so with a null and never leaves the field
    /// out: the page reads it on every question.
    #[test]
    fn a_questions_step_is_sent_beside_its_answers() {
        let gate = |confirm| Gate::Tool {
            op_id: "o".into(),
            tool: "list_dir".into(),
            description: "list the folder".into(),
            note: None,
            options: vec![],
            confirm,
        };
        let none = serde_json::to_value(gate(None)).unwrap();
        assert_eq!(none.get("confirm"), Some(&json!(null)));
        let step = serde_json::to_value(gate(Some(GateConfirm {
            value: "always".into(),
            heading: "The same answer again".into(),
            text: "always allows `list_dir`".into(),
            warning: None,
            save_label: "Save: Always allow this tool".into(),
        })))
        .unwrap();
        assert_eq!(
            step.get("confirm"),
            Some(&json!({
                "value": "always",
                "heading": "The same answer again",
                "text": "always allows `list_dir`",
                "warning": null,
                "save_label": "Save: Always allow this tool"
            }))
        );
    }

    #[test]
    fn a_report_names_what_a_tab_shows_and_nothing_else() {
        let ok = |v: serde_json::Value| serde_json::from_value::<WireReport>(v);
        assert_eq!(
            ok(json!({"type": "gate_visible", "decision_id": "d"})).unwrap(),
            WireReport::GateVisible {
                decision_id: "d".into()
            }
        );
        assert!(ok(json!({"type": "gate_visible"})).is_err());
        assert!(
            ok(json!({"type": "gate_save_line", "decision_id": "d", "visible": true, "x": 1}))
                .is_err()
        );
    }

    /// The Tools panel's bytes (SPEC R-GUI.13): a group has no field that
    /// could carry an address or a command line.
    #[test]
    fn a_tool_group_is_a_name_a_switch_how_it_is_reached_and_its_tools() {
        let tools = Tools {
            summary: "ahma's tools on".to_string(),
            groups: vec![ToolGroup {
                key: "server:search".to_string(),
                title: "search".to_string(),
                on: true,
                reached: "https://mcp.example.com".to_string(),
                status: "1 tool".to_string(),
                tools: vec![Tool {
                    name: "search::web".to_string(),
                    about: None,
                    mark: Some(ToolMark {
                        kind: "allowed",
                        label: "always allowed here",
                    }),
                }],
            }],
        };
        assert_eq!(
            serde_json::to_string(&tools).unwrap(),
            r#"{"summary":"ahma's tools on","groups":[{"key":"server:search","title":"search","on":true,"reached":"https://mcp.example.com","status":"1 tool","tools":[{"name":"search::web","about":null,"mark":{"kind":"allowed","label":"always allowed here"}}]}]}"#
        );
    }

    /// Only the regions that changed are sent, and the protocol is always there.
    #[test]
    fn a_view_carries_only_the_regions_it_updates() {
        let view = View {
            protocol: PROTOCOL,
            rev: 7,
            gates: Some(Gates {
                waiting: 0,
                top: None,
            }),
            ..View::default()
        };
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            json!({"protocol": 1, "rev": 7, "gates": {"waiting": 0, "top": null}})
        );
    }

    /// The text of a reply is data in a tree, tagged so the page can build
    /// nodes from it and never has to read markup.
    #[test]
    fn a_reply_is_a_tree_of_blocks_and_spans() {
        let block = Block::List {
            ordered: false,
            start: None,
            items: vec![vec![Block::Para {
                spans: vec![
                    Span::Text {
                        s: "a ".into(),
                        em: false,
                        strong: true,
                        strike: false,
                    },
                    Span::Code {
                        s: "b".into(),
                        strike: false,
                    },
                    Span::Link {
                        s: "c".into(),
                        href: "https://example.com".into(),
                        strike: true,
                    },
                ],
            }]],
        };
        assert_eq!(
            serde_json::to_value(&block).unwrap(),
            json!({"t": "list", "ordered": false, "start": null, "items": [[
                {"t": "para", "spans": [
                    {"t": "text", "s": "a ", "strong": true},
                    {"t": "code", "s": "b"},
                    {"t": "link", "s": "c", "href": "https://example.com", "strike": true}
                ]}
            ]]})
        );
    }
}
