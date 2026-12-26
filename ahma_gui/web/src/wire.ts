// What crosses between the server and this page. Hand-written mirror of
// ahma_gui/src/dto.rs (protocol 1); that file is the source of truth.
//
// Rust `Option<T>` is `T | null` here (always present on the wire). A View's
// regions are *absent* when unchanged (`skip_serializing_if`), hence optional.

export const PROTOCOL = 1;

// ── Server → page ──

export interface View {
  protocol: number;
  rev: number;
  header?: Header;
  work?: Work;
  chat?: Chat;
  log?: Log;
  gates?: Gates;
  commands?: Commands;
  dialog?: Dialogs;
  tools?: Tools;
}

/** What ahma can call: its own tools, then each external MCP server. */
export interface Tools {
  /** The panel in one line, for when it is closed. */
  summary: string;
  groups: ToolGroup[];
}

/** One folder of the workspace, as `POST /api/files/list` answers (SPEC R-GUI.14). */
export interface Folder {
  entries: FileEntry[];
  /** There are more entries than these. */
  truncated: boolean;
}

export interface FileEntry {
  /** The name as it is, to ask for the entry with. Never shown. */
  name: string;
  /** The name as it is shown: cleaned by the server, on one line. */
  label: string;
  is_dir: boolean;
  /** A file's size as a person reads it; a folder has none. */
  size: string | null;
}

/** The files a search found, as `POST /api/files/find` answers (SPEC R-GUI.14). */
export interface Found {
  files: FoundFile[];
  /** More files matched than these. */
  truncated: boolean;
}

export interface FoundFile {
  /** Its path below the workspace, `/` between its parts. One the server would have to clean is not sent, so it is shown as it is. */
  path: string;
  /** What naming the file in a message writes: the path, between backticks when it holds white space. */
  written: string;
  /** Its size as a person reads it. */
  size: string;
}

/** One document, as `POST /api/files/read` answers: Markdown as the tree a reply is. */
export type FileDocument = { kind: "markdown"; blocks: Block[] } | { kind: "text"; text: string };

/**
 * ahma itself, or one external MCP server. A server's address and command
 * line are never sent: `reached` is all the page is told of either.
 */
export interface ToolGroup {
  key: string;
  title: string;
  /** For ahma: the model is given these tools. For a server: it is enabled. */
  on: boolean;
  /** `built in`, a scheme and host, or a program's file name. */
  reached: string;
  /** `12 tools`, `no tools found yet`, `off`. */
  status: string;
  tools: Tool[];
}

export interface Tool {
  /** As it is called: `server::tool` for a server's. */
  name: string;
  /** The first line of its description. */
  about: string | null;
  /** What the saved answers or team policy say about a call to it here. */
  mark: ToolMark | null;
}

/** A mark on a tool: which one (`allowed`, `forbidden`), and its words. */
export interface ToolMark {
  kind: string;
  label: string;
}

/** The dialog a command opened, or none. */
export interface Dialogs {
  open: Dialog | null;
}

/** A dialog as data: the page draws it, the server decides what a choice does. */
export interface Dialog {
  /** Names it in `close_dialog` and `choose_in_dialog`. */
  id: string;
  title: string;
  sections: DialogSection[];
  /** What can be chosen; empty when it only informs. */
  choices: DialogChoice[];
}

export interface DialogSection {
  heading: string | null;
  rows: DialogRow[];
}

/** A sentence, or a term (a key, a command, a label) and what it means. */
export interface DialogRow {
  term: string | null;
  text: string;
}

/** A row to choose: `value` is shown, and sent back to choose it. */
export interface DialogChoice {
  value: string;
  /** The one in use now. */
  current: boolean;
}

/** The slash commands, for the `/` menu. Sent once: it does not change with the chat. */
export interface Commands {
  items: Command[];
  /** The headings a menu groups them under, in the order it shows them. */
  categories: string[];
}

export interface Command {
  /** As advertised, with its argument placeholders: `/mcp add http <url> [name]`. */
  command: string;
  /** What a menu calls it: `Add an HTTP MCP server`. */
  title: string;
  about: string;
  /** One of `Commands.categories`. */
  category: string;
  /** Another spelling of a command also listed. A menu shows a command once. */
  alias: boolean;
  /** Why this session does not run it, and where it is done; null when it runs here. */
  refused: string | null;
}

export interface Header {
  workspace: string;
  hub: boolean;
  server: boolean;
  transport: string;
  sandbox: Sandbox;
  model: string | null;
  counts: Counts;
}

export interface Sandbox {
  label: string;
  enforced: boolean;
  sole_authority: boolean;
  disclosure: string | null;
  note: string | null;
  write: string[];
  read: string[];
}

export interface Counts {
  running: number;
  queued: number;
  succeeded: number;
  failed: number;
}

export interface Work {
  all_projects: boolean;
  project: string | null;
  sections: Section[];
}

export type SectionKind = "client" | "hooks" | "ended" | "local";

export interface Section {
  key: string;
  kind: SectionKind;
  title: string;
  scope: string;
  running: boolean;
  counts: Counts;
  latest: Latest | null;
  open: boolean;
  rows: Row[];
}

export interface Latest {
  title: string;
  status: string;
}

export interface Row {
  id: string;
  instance: string | null;
  title: string;
  status: string;
  exit_code: number | null;
  duration_ms: number | null;
  unsandboxed: boolean;
  denial: Denial | null;
  cancellable: boolean;
  expanded: boolean;
  output: string[];
}

export interface Denial {
  path: string;
  /** `read-only` or `read-write`. */
  access: string;
}

export interface Chat {
  entries: Entry[];
  turn: Turn | null;
  /** The key of the window the next message goes to; null is ahma. */
  target: string | null;
  /** What the work list calls that window. */
  target_title: string | null;
}

export interface Turn {
  /** `loading`, `reading`, `thinking`, `writing`, `tool` or `awaiting-you`. */
  phase: string;
  tool: string | null;
}

export type Entry =
  | { kind: "user"; id: number; text: string }
  | { kind: "assistant"; id: number; blocks: Block[]; streaming: boolean }
  | { kind: "thinking"; id: number; text: string; streaming: boolean }
  | {
      kind: "tool";
      id: number;
      name: string;
      title: string;
      args: string;
      result: string | null;
      failed: boolean;
    }
  | { kind: "notice"; id: number; text: string };

export type Block =
  | { t: "para"; spans: Span[] }
  | { t: "heading"; level: number; spans: Span[] }
  | { t: "code"; lang: string | null; text: string }
  | { t: "list"; ordered: boolean; start: number | null; items: Block[][] }
  | { t: "quote"; blocks: Block[] }
  | { t: "table"; align: Align[]; head: Span[][]; rows: Span[][][] }
  | { t: "rule" };

/** How a table column lines up; `none` is a column that did not say. */
export type Align = "none" | "left" | "center" | "right";

/** `strike` is text the writer struck out: something they took back. */
export type Span =
  | { t: "text"; s: string; em?: boolean; strong?: boolean; strike?: boolean }
  | { t: "code"; s: string; strike?: boolean }
  | { t: "link"; s: string; href: string; strike?: boolean };

export interface Log {
  lines: LogLine[];
  files: string[];
  active: string | null;
}

export interface LogLine {
  ts: string;
  /** `info`, `warn` or `error`. */
  level: string;
  text: string;
}

export interface Gates {
  waiting: number;
  top: Gate | null;
}

export type Gate =
  | {
      kind: "scope";
      decision_id: string;
      title: string;
      sections: GateSection[];
      options: GateOption[];
      advice: string | null;
      confirm: GateConfirm | null;
    }
  | {
      kind: "web";
      decision_id: string;
      domain: string;
      url: string;
      tool: string | null;
      options: GateOption[];
      confirm: GateConfirm | null;
    }
  | {
      kind: "link";
      decision_id: string;
      /** The site, on a line of its own. */
      site: string;
      /** The repo the refused command ran in. */
      workspace: string;
      /** The question every surface shows, ending with the guidance. */
      text: string;
      note: string;
      options: GateOption[];
      confirm: GateConfirm | null;
    }
  | {
      kind: "tool";
      op_id: string;
      tool: string;
      description: string;
      note: string | null;
      options: GateOption[];
      confirm: GateConfirm | null;
    };

export interface GateSection {
  heading: string;
  body: string;
}

/**
 * The second step of a saving answer (SPEC R-GUI.16): what the answer writes
 * and where, in the server's words. Present only after that answer was pressed
 * once. Every string here is the server's; the page writes none of them.
 */
export interface GateConfirm {
  /** The `GateOption.value` the step is for. Saving sends that answer again. */
  value: string;
  heading: string;
  /** May hold newlines. */
  text: string;
  /** What to read before the text. */
  warning: string | null;
  /** The label of the button that saves. */
  save_label: string;
}

export interface GateOption {
  value: string;
  label: string;
  granting: boolean;
  allowed: boolean;
  hint: string | null;
}

// ── Page → server ──

// An answer that is saved (`always`, a lasting link answer) can be said; the
// server decides whether this session may give it (SPEC R-GUI.9), and where it
// may, it takes a second step (R-GUI.16).
export type WireWebAnswer = "deny" | "once" | "session" | "always";
/** A hooked command's refused link. Nothing waits for "this time", so it is not an answer. */
export type WireLinkAnswer =
  | "deny"
  | "session"
  | "always-site-this-repo"
  | "always-site-all-repos"
  | "always-domain-this-repo"
  | "always-any-site-this-repo";
export type WireToolAnswer = "reject" | "once" | "always";

export type WireIntent =
  | { type: "submit"; text: string }
  | { type: "cancel_turn" }
  | { type: "answer_scope_grant"; decision_id: string; option: string }
  | { type: "toggle_scope_grant_detail"; decision_id: string }
  | { type: "answer_web_approval"; decision_id: string; answer: WireWebAnswer }
  | { type: "answer_link_ask"; decision_id: string; answer: WireLinkAnswer }
  | { type: "answer_tool_approval"; op_id: string; answer: WireToolAnswer }
  | { type: "cancel_op"; id: string; instance?: string | null }
  | { type: "re_raise_grant"; id: string; instance?: string | null }
  | { type: "ask_about"; id: string; instance?: string | null }
  | { type: "open_section"; key: string | null }
  | { type: "chat_with"; key: string }
  | { type: "chat_with_ahma" }
  | { type: "toggle_op_output"; id: string; instance?: string | null }
  | { type: "toggle_project_filter" }
  | { type: "close_dialog"; id: string }
  | { type: "choose_in_dialog"; id: string; value: string };

export type WireReport =
  | { type: "gate_visible"; decision_id: string }
  | { type: "gate_hidden"; decision_id: string }
  | { type: "gate_save_line"; decision_id: string; visible: boolean };

/** Body of every non-2xx answer: `{"error":{"code","message"}}`. */
export interface ErrorBody {
  error: { code: string; message: string };
}
