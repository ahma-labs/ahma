# ahma_gui Crate Specification

* **Status**: Approved (Experimental feature)
* **License**: AGPL-3.0
* **Depends on**: `ahma_tui` (the controller, session and `Frontend` trait), `ahma_core`, `ahma_mcp`, `ahma_common`
* **Used by**: `ahma_bin` (`ahma web`, `ahma desktop`)

A SPEC states what the crate does now and why. Open work in the whole product is listed once,
in the root SPEC's Known gaps (§11).

## 1. User Story / Problem Statement

*As someone supervising agents, I want the work view, the chat and the permission questions in a
browser tab so that I can watch and answer from a window I already have open, without giving
that window any more authority than the terminal has.*

The terminal UI is the one place a human watches agent work and answers approval questions.
`ahma web` is a second surface on the same session and the same rules: it is a `Frontend`
(`ahma_tui::session`) over a loopback web server and a page. The rules that decide whether an
answer is taken live once in `ahma_tui::controller` (root R-UI); this crate decides only who
may talk to the server and how a session's state is drawn.

## 2. Acceptance Criteria

Criteria in the root SPEC are cited by id, not restated.

- **Loopback only (R-GUI.1)**: the sockets are `127.0.0.1` and `[::1]` on one port; a
  non-loopback peer is refused.
- **Pairing (R-GUI.2)**: the code is written to the controlling terminal and, unless
  `--no-copy`, the clipboard (`clipboard.rs`, the system's own tools); it expires after two
  minutes; in clipboard mode a spent code used again revokes every tab and stops the server
  (`auth::PairingPolicy`); a tab holds a per-tab token in memory; at most four tabs.
- **Same-origin guard (R-GUI.3)**: Host by name, exact Origin, `Sec-Fetch-Site`, method
  allow-list, all before the token is read.
- **Fixed policy on every response (R-GUI.4)**: CSP with Trusted Types, `nosniff`,
  `no-referrer`, `no-store`.
- **Nothing untrusted is markup (R-GUI.5)**: Markdown is a Rust-built tree; control and bidi
  characters are escaped in the server; the wire takes an allow-listed intent set. The tree's
  blocks are paragraph, heading, code, list, quote, table and rule (`dto::Block`); a table is
  its columns' alignment, its header and its rows, each cell a run of spans, and the page
  turns an alignment into one of two fixed class names, never a style. A span is text (plain,
  emphasised or strong), code or a link, and any of them may be marked struck out; the page
  must draw that mark, since struck-out text shown plain reads as the opposite.
- **Dialogs are data (R-GUI.9)**: `project::dialog` sends the dialog a command opened
  (`/help`, `/intro`, `/scope`, `/model`, `/provider`) as its own region: a title, rows of
  text, and for a picker its rows to choose from. The page draws it under the pinned question
  and sends back `close_dialog` or `choose_in_dialog` by name; what either does is the
  controller's (`ahma_tui::controller`). The help and tour text is the page's own
  (`guide.rs`), held by tests to commands a browser session runs. In ahma's own window
  `/connect` is one more (R-DESK.4): its two steps are one dialog, `connect`, each a picker
  with one section above its rows. That section is the session's sentence
  (`ahma_tui::controller::picker_note`), not the page's or this crate's: where a cloud
  provider's key is read from, then what choosing a model writes, said only when it writes.
  Nothing is read from disk to project it.
- **The workspace's files (R-GUI.15)**: the Files panel (`web/src/view/files.ts`) is not a
  region: the server publishes nothing for it. Its state is the page's (`web/src/files.ts`):
  the folders walked into, the folder's listing, the open document, and the number of the
  newest request of each kind, which is what makes a late answer a no-op. `api.ts` takes a
  200 only when it has the shape asked for (`asFolder`, `asDocument`).
- **The `@` file list (R-GUI.17)**: `web/src/mention.ts` holds its rules with no DOM in them:
  where a typed `@` starts a name, what is typed of it, the one search on its way, the rows
  that match what is typed, what a key does, and the edit that choosing makes.
  `web/src/view/chat.ts` wires the message box's events to them and draws the list above the
  box, where the `/` menu opens. What a chosen file is written as comes from the server
  (`WireFoundFile.written`, from `ahma_tui::mention::written`), so the page holds no quoting
  rule of its own. Like the Files panel, the list is not a region.
- **What ahma can call (R-GUI.13)**: `project::tools` sends ahma's own tools and each configured
  external MCP server as its own region, from what the session already holds (it reads no file
  and asks no server). `dto::ToolGroup` has no field for an address or a command line:
  `origin_of` and `program_of` reduce each to a scheme and host or a program's file name, and
  an address that is not plainly one is shown as `HTTP`. The labels (`summary`, `status`) are
  the server's; the page's own part is which groups are open and its filter (`tools.ts`).
- **Gate safety (R-GUI.6, R-PERM.3.5)**: a grant waits until the tab reports the question
  visible and focused and the arming delay has passed. A tool approval is one of these
  questions, reported and held to its report by its operation's id.
- **A saving answer (R-GUI.9, R-GUI.16)**: it can be said on the wire (`dto::WireWebAnswer`,
  `WireToolAnswer`, `WireLinkAnswer`, and a scope answer by its value), and whether it is taken
  is decided twice. `frontend::may_give` refuses it for a session that may not save before the
  controller is called, so no step opens and nothing of the session changes; the controller
  refuses it again if it is reached. Both use `ahma_tui::controller::is_saving_answer`, so
  they cannot disagree about which answers save. No session of this crate may save yet
  (`policy::capabilities`, `policy::desktop_capabilities`), so every one is refused and shown
  disabled. Where a session may, the first press opens a step: `project::gates` sends it
  beside the question as `dto::GateConfirm` (the answer it is for, a heading, what the answer
  writes and where, a warning, the label of the button that saves), every string the
  session's and cleaned, and the page draws it under the answers with a button of its own
  (`view/gate.ts`, `confirm.ts`) and composes none of it. The page reports when all of the
  step is on screen in a visible, focused document, and when it stops being. `frontend.rs`
  keeps that per tab (`TabEdge::save_line_since`) only for the step that is open and only
  from a tab that shows the question, and takes the second press only from a tab whose report
  is at least the arming delay old. It drops the record when the text leaves the screen, the
  question leaves the tab, the tab closes, or the step closes or becomes another answer's.
- **A hooked command's refused link (root R-LINK.6)**: the session reads it as the terminal
  does, and `project::gates` draws it as `Gate::Link` — behind a scope or web question, as in
  the terminal — with the question and guidance every surface shows, the line that nothing
  waits, and every answer the TUI offers in its order. Only deny and this site for this session
  are enabled (`HarnessLinkAsk::unsaved_choices`); each saving answer is shown disabled with the
  `ahma permissions grant open-url` line that gives it. The page can say every answer but
  "this time" (`WireLinkAnswer`, spelled as `LinkChoice::value` spells them), and sends only
  one the session marked as allowed; a saving one is refused as every saving answer is. The
  session answer counts only from a tab that has read the question (R-GUI.6), and is the
  hook-side session grant, audited as `web` or `desktop` (R-GUI.7).
- **Its own audit name (R-GUI.7)**, **subscribes only while watched (R-GUI.8)**,
  **no host commands in a browser session (R-GUI.9)**.
- **The window's own policy (R-DESK.4)**: `policy::capabilities_for(surface)` gives ahma's own
  window the host shell and the commands that save (`DESKTOP_COMMANDS`), and a browser session
  what it had. `surface_for(pairing)` makes a session the window's only on a linked server.
  `/connect` runs there and is refused in a browser session; `/setup llm` is refused in both,
  with `/setup`. Saved answers are not the window's yet: the step that shows what one writes
  is built (R-GUI.16) and has not been checked by hand in the window.
- **First-party page, committed build (R-GUI.10)**.
- **Disclosure on every start (R-GUI.11)**.
- **`ahma desktop` (R-DESK)**: `desktop.rs` holds the window (wry and tao, compiled for macOS
  and Windows only) and the pure policy beside it: the init script, the origin check, why there
  is no window. `main_thread.rs` hands the window to the process's real main thread.
  `auth::PairingPolicy::pairing_closed` and `Auth::mint_tab` give the window its token.
- **Returns to the prompt, stops when unused (R-GUI.12)**: `launch.rs` starts the background
  server and reads its one ready line; `idle.rs` stops a server with no open stream.
- `ahma web [PATH] [--port N] [--no-open] [--no-copy] [--idle-timeout S]` launches a
  background server (`--foreground --ready-pipe`), prints the address and code, copies the
  code, opens the browser and returns. `--foreground` keeps today's attached server: codes on
  the terminal, Enter unlocks. Either stops on Ctrl-C (attached), SIGTERM, a lock or expiry
  in the background, a burned code, or the idle timeout: every open event stream is sent
  `bye` and ends (graceful shutdown would otherwise wait on an open tab forever), the session
  closes its hub MCP session so the hub stops that session's worker at once, the clipboard is
  cleared of an unused code, and the whole stop is bounded. A second Ctrl-C exits at once.

## 3. Requirements Owned Here

The requirement ids are R-GUI in the root SPEC, because they bind any surface like this one.
What follows is how this crate meets them.

### Routes

- `GET /`, `/app.css`, `/favicon.png`, `/dist/**/*.js`: the embedded first-party files
  (`assets.rs`). Nothing is read from disk at run time.
- `POST /api/pair`: the only route that needs no token; it takes the typed code and returns a
  tab's token (`auth.rs`).
- `GET /api/events`: Server-Sent Events, read by the page with `fetch` so the token travels in
  a header. A full snapshot on connect, then only the regions whose revision changed, and a
  `bye` event when the server stops.
- `POST /api/intent`: one `WireIntent` (`dto.rs`, `deny_unknown_fields`) becomes a controller
  `Intent`. Taken, it answers 204. A refusal is returned as a typed error with a sentence the
  page shows. The first press of a saving answer is neither (R-GUI.16): it answers 202 with no
  body, nothing was saved, and the step it opened arrives as the changed `gates` region. A
  press that would save before the tab has had the step's text on screen for the arming delay
  is a refusal, 409 `save_line_not_read`.
- `POST /api/report`: what this tab showed. `GateVisible` and `GateHidden` are what start and
  end a grant's arming delay (R-GUI.6). `GateSaveLine` says whether all of an open step's text
  is on screen, which is what the second press of a saving answer waits for (R-GUI.16).
- `POST /api/files/list`, `POST /api/files/read`: a folder or a document of the workspace, for
  the tab that asked (R-GUI.14). The body is `{"path": [names]}`. The handler checks the names,
  hands the request to the session thread with a one-shot reply (`WebInput::Files`), and the
  session asks its worker (`ahma_tui::app::ask_worker_for_files`). The handler turns the
  worker's text into `WireFolder` or `WireDocument` (`dto.rs`); Markdown is parsed on the
  blocking pool. Errors: `bad_request` (400), `not_shown` (422, the worker's sentence),
  `bad_answer` (502), `busy` (503). The page's Files panel is what calls them (R-GUI.15).
- `POST /api/files/find`: the workspace's files whose path has what was typed, for the tab
  that asked (R-GUI.14). The body is `{"query": text}`, at most 200 characters, and names no
  place: the whole workspace is searched. It goes to the session as the two routes above do
  (`WebInput::Files`, with `Want::Search` and no names), and the handler turns the worker's
  listing into `WireFound` (`dto.rs`): each file's path, what naming it in a message writes
  (`ahma_tui::mention::written`, the terminal's own rule) and its size. A file whose path
  would have to be cleaned to be shown is left out. The errors are the same four. The page's
  `@` list is what calls it (R-GUI.17).
- **A request's body is parsed in one place** (`server::parse_body`). A body is at most 64 KiB:
  the router refuses a longer one before a handler runs, and the function checks the length
  again. It is parsed into the route's own type, which refuses a field it does not name
  (`deny_unknown_fields`) and holds no trait object. A body that is too long or is not that
  type is answered with a typed error, never unwrapped. No handler parses a body for itself; a
  test in `server.rs` fails if one does, and another sends every body-reading route a body over
  the cap. Why one place: the cap and the strict type are what make it safe to parse what a
  page sends, and a route that parsed for itself could leave either out without anyone seeing.

### Threads

The session's state is not `Send`, so it lives on its own thread with a current-thread
runtime; the server talks to it through bounded channels (`frontend.rs`). A slow tab skips
states instead of queueing them. A prompt names the session's own MCP session, so the hub
runs it on the worker scoped to the launch directory even when an editor session is
attached too (root SPEC R-HUB.6).

## 4. Non-Functional Requirements

- **Security**: the request guard, pairing and headers (R-GUI.1–R-GUI.4) are unit tested
  without a socket and again over a real loopback socket (`listen.rs`); a route inventory test
  asserts every `/api` route but `/pair` answers 401 without a token.
- **Page**: `npm test` (Node's built-in runner, no test dependency) covers the pure modules:
  the SSE parser, the reducer, the formatters, the intent an answer sends (`answer.ts`), which
  step of a saving answer is drawn, whether it is wholly on screen and what the server is told
  of it (`confirm.ts`), and the rules of the `/` menu and of a dialog's keys (`slash.ts`,
  `dialog.ts`), the Tools panel's filter (`tools.ts`), and the Files panel's steps, its late
  answers and the requests it sends (`files.ts`, `api.ts` against a stubbed `fetch`), and the
  `@` list's rules and the answer it takes (`mention.ts`).
  The DOM layer has no automated test; no browser driver is a dependency (Out of Scope).
- **Speed**: the server sends only changed regions; the page updates only regions whose
  revision advanced, batched per animation frame.

## 5. Out of Scope

- Listening on any non-loopback address, or serving more than one human.
- In a browser session, anything R-GUI.9 refuses: host commands, settings or proposals,
  persistent answers.
- A built-in login, accounts or TLS: the person's own SSH forward is the remote story.
- A web framework, bundler, or any runtime package in the page.
- Automated tests in a real browser.
