//! What a browser session may do (SPEC R-GUI.9).
//!
//! The terminal runs as the human, outside every sandbox, so it may do anything.
//! A browser tab is reached by a socket on this machine, and what it is trusted
//! with is less: it watches, chats, and answers questions for the length of the
//! session. Anything that writes a setting, stores a command that ahma will run
//! later, or runs one outside the sandbox stays in the terminal. The one
//! exception is `/mcp refresh`: it starts again the stdio MCP servers already
//! configured, which a session starts anyway when it begins, and can name no
//! new program.
//!
//! `ahma desktop`'s own window is not a browser tab. It is one process with
//! its server, which accepts no pairing code, so it is the human's own as a
//! terminal is, and is given the host shell and the commands that save
//! ([`desktop_capabilities`], SPEC R-DESK.4).
//!
//! This is enforced where text is parsed (`ahma_tui::controller`), not by what
//! the page shows: a `!` or a `/setup` typed into chat reaches the same parser.
//! And it is an allow-list, so a command the TUI gains later is closed to the
//! browser until someone decides it is not dangerous here.

use ahma_tui::state::{Capabilities, CommandPolicy, CommandRefusal, CommandRule};

const fn rule(head: &'static str) -> CommandRule {
    CommandRule {
        head,
        refuse_first_arg: &[],
        only_first_arg: &[],
    }
}

// An Agent Skill needs no rule: typed as `/<name>` it runs wherever `/skill`
// does, and only when the name is no command decided here or in `REFUSED`.

/// The slash commands a browser session may run.
pub const COMMANDS: &[CommandRule] = &[
    rule("/help"),
    rule("/?"),
    rule("/intro"),
    rule("/getting-started"),
    // `/tasks`, `/chat` and `/log` are not here: they move the terminal's panes
    // and focus, and a page has none to move (see `REFUSED`).
    rule("/scope"),
    rule("/clear"),
    rule("/compact"),
    rule("/resume"),
    rule("/export"),
    rule("/model"),
    // `/provider add` and `/provider numctx` write the user's configuration.
    CommandRule {
        head: "/provider",
        refuse_first_arg: &["add", "numctx"],
        only_first_arg: &[],
    },
    rule("/tools"),
    rule("/skills"),
    rule("/skill"),
    rule("/analyze"),
    // What the work list's own buttons do, by name: the filter, Cancel, and
    // "Ask again" on a command that was denied access.
    rule("/projects"),
    rule("/cancel"),
    rule("/access"),
    // `/doctor fix` applies a change to the user's files.
    CommandRule {
        head: "/doctor",
        refuse_first_arg: &["fix"],
        only_first_arg: &[],
    },
    // A tool call in the session's own sandboxed MCP session, like chat.
    rule("/run"),
    // One form of `/mcp` only. It starts again the stdio servers already
    // configured, the same programs a session starts when it begins, and
    // takes no argument, so it can name no new one. Every other form changes
    // which servers ahma uses and stays refused (`REFUSED`).
    CommandRule {
        head: "/mcp",
        refuse_first_arg: &[],
        only_first_arg: &["refresh"],
    },
];

const fn refusal(head: &'static str, why: &'static str) -> CommandRefusal {
    CommandRefusal {
        head,
        first_args: &[],
        why,
    }
}

/// What to do instead, said once so every refusal names the same place.
macro_rules! in_the_terminal {
    ($why:literal) => {
        concat!($why, " Run it in `ahma tui`.")
    };
}

/// Why each command a browser session may not run is refused, in the words the
/// human reads after "is not available here: " (SPEC R-GUI.9). Every command
/// the TUI advertises is in `COMMANDS` or here, and so is every form `COMMANDS`
/// refuses; the tests below hold both. A command in neither is one ahma does
/// not know, and is answered as unknown, not as forbidden.
pub const REFUSED: &[CommandRefusal] = &[
    refusal(
        "/setup",
        in_the_terminal!("it changes ahma's settings and applies what it proposes."),
    ),
    // Ahma's own window runs it too (`DESKTOP_COMMANDS`), so both are named.
    refusal(
        "/connect",
        "it saves an LLM provider to your configuration. Run it in `ahma tui` or `ahma desktop`.",
    ),
    refusal(
        "/sync",
        in_the_terminal!("it saves the execution mode to your settings."),
    ),
    refusal(
        "/async",
        in_the_terminal!("it saves the execution mode to your settings."),
    ),
    refusal(
        "/minimize",
        in_the_terminal!("it saves a reply-length setting."),
    ),
    // The page lists the servers itself, without their addresses or command
    // lines (SPEC R-GUI.13), so the answer is where, not "go to the terminal".
    CommandRefusal {
        head: "/mcp",
        first_args: &["list"],
        why: "your MCP servers and their tools are on this page, in the Tools panel.",
    },
    refusal(
        "/mcp",
        in_the_terminal!(
            "it changes which MCP servers ahma uses, and can store a command ahma runs later."
        ),
    ),
    // The page has them in its Files panel (SPEC R-GUI.15), so the answer is
    // where, not "go to the terminal".
    refusal(
        "/files",
        "this workspace's files are on this page, in the Files panel.",
    ),
    CommandRefusal {
        head: "/agent",
        first_args: &["list"],
        why: in_the_terminal!(
            "it only reads your agent profiles, but this surface does not show them yet."
        ),
    },
    refusal(
        "/agent",
        in_the_terminal!("it saves, loads or deletes an agent profile."),
    ),
    refusal(
        "/settings",
        in_the_terminal!("it opens the settings editor, which this surface does not have."),
    ),
    refusal(
        "/approve",
        "a question is answered with its own buttons, at the top of this page.",
    ),
    refusal(
        "/reject",
        "a question is answered with its own buttons, at the top of this page.",
    ),
    refusal("/quit", "closing this tab or window ends the session."),
    refusal("/exit", "closing this tab or window ends the session."),
    refusal("/q", "closing this tab or window ends the session."),
    CommandRefusal {
        head: "/log",
        first_args: &["file"],
        why: in_the_terminal!("it starts a log monitor on a path you name."),
    },
    // What only moves the terminal's panes. The page shows all three at once,
    // so the answer is where, not "go to the terminal".
    refusal(
        "/log",
        "ahma's log is always on this page, in the Log panel at the bottom.",
    ),
    refusal("/tasks", "the work list is always on this page."),
    refusal("/chat", "the conversation is always on this page."),
    refusal("/pin", "pins are not shown on this page."),
    CommandRefusal {
        head: "/provider",
        first_args: &["add", "numctx"],
        why: in_the_terminal!("it writes your provider configuration."),
    },
    CommandRefusal {
        head: "/doctor",
        first_args: &["fix"],
        why: in_the_terminal!("it applies a change to your files."),
    },
];

/// What a browser session may do.
pub const fn capabilities() -> Capabilities {
    Capabilities {
        host_commands: false,
        persistent_answers: false,
        wait_for_presentation: true,
        terminal_views: false,
        commands: CommandPolicy::Only {
            allow: COMMANDS,
            refused: REFUSED,
        },
    }
}

/// The slash commands ahma's own window may run (SPEC R-DESK.4): every one
/// a browser session runs, and the ones that save a setting, a provider, a
/// profile or an MCP server. What is left out is in `DESKTOP_REFUSED`, each
/// because the page cannot show what the command opens, not because the
/// window is not trusted with it.
pub const DESKTOP_COMMANDS: &[CommandRule] = &[
    rule("/help"),
    rule("/?"),
    rule("/intro"),
    rule("/getting-started"),
    rule("/scope"),
    rule("/clear"),
    rule("/compact"),
    rule("/resume"),
    rule("/export"),
    rule("/model"),
    rule("/provider"),
    // Its two steps are pickers, which the page draws as one dialog
    // (`project::dialog`). A key is read from the window's environment,
    // never typed, so it needs nothing the page lacks. `/setup llm`, the
    // same wizard by another name, stays refused with `/setup`.
    rule("/connect"),
    rule("/tools"),
    rule("/skills"),
    rule("/skill"),
    rule("/analyze"),
    rule("/projects"),
    rule("/cancel"),
    rule("/access"),
    // `/doctor fix` asks before it changes a file, in a question the page
    // has no way to show yet.
    CommandRule {
        head: "/doctor",
        refuse_first_arg: &["fix"],
        only_first_arg: &[],
    },
    rule("/run"),
    // Every form that changes a server, `/mcp add stdio` among them: it
    // stores a program ahma will start, which is the window's to do as `!`
    // is. `/mcp list` is the page's Tools panel.
    CommandRule {
        head: "/mcp",
        refuse_first_arg: &["list"],
        only_first_arg: &[],
    },
    rule("/agent"),
    rule("/sync"),
    rule("/async"),
    rule("/minimize"),
    // A log monitor on a path the human names. The forms that move the
    // terminal's log pane change nothing a page shows.
    CommandRule {
        head: "/log",
        refuse_first_arg: &[],
        only_first_arg: &["file"],
    },
];

/// Why the window does not run a command: the page cannot show what it opens
/// yet, or already does the thing another way. Never because it saves.
pub const DESKTOP_REFUSED: &[CommandRefusal] = &[
    refusal(
        "/setup",
        in_the_terminal!("it opens the setup view, which this window does not show yet."),
    ),
    refusal(
        "/settings",
        in_the_terminal!("it opens the settings editor, which this surface does not have."),
    ),
    CommandRefusal {
        head: "/doctor",
        first_args: &["fix"],
        why: in_the_terminal!(
            "it asks before it changes a file, and this window cannot ask that yet."
        ),
    },
    CommandRefusal {
        head: "/mcp",
        first_args: &["list"],
        why: "your MCP servers and their tools are on this page, in the Tools panel.",
    },
    refusal(
        "/approve",
        "a question is answered with its own buttons, at the top of this page.",
    ),
    refusal(
        "/reject",
        "a question is answered with its own buttons, at the top of this page.",
    ),
    refusal("/quit", "closing this tab or window ends the session."),
    refusal("/exit", "closing this tab or window ends the session."),
    refusal("/q", "closing this tab or window ends the session."),
    refusal(
        "/log",
        "ahma's log is always on this page, in the Log panel at the bottom.",
    ),
    refusal("/tasks", "the work list is always on this page."),
    refusal("/chat", "the conversation is always on this page."),
    refusal("/pin", "pins are not shown on this page."),
    // The page has them in its Files panel (SPEC R-GUI.15), so the answer is
    // where, not "go to the terminal".
    refusal(
        "/files",
        "this workspace's files are on this page, in the Files panel.",
    ),
];

/// What ahma's own window may do (SPEC R-DESK.4). It is the human's own, as a
/// terminal is: one process with its server, which accepts no pairing code,
/// so nothing but that window can send it a word (R-DESK.2). It runs the host
/// shell and the commands that save.
///
/// It does not save an *answer* yet. The page draws the step that shows what
/// a saved answer writes and asks for it a second time (SPEC R-GUI.16), and
/// the page's server holds that step to its tab, but no session is given the
/// answer until that has been checked by hand in the window; the folder-trust
/// question is not on the page either.
pub const fn desktop_capabilities() -> Capabilities {
    Capabilities {
        host_commands: true,
        persistent_answers: false,
        wait_for_presentation: true,
        terminal_views: false,
        commands: CommandPolicy::Only {
            allow: DESKTOP_COMMANDS,
            refused: DESKTOP_REFUSED,
        },
    }
}

/// What a session on `surface` may do. Only ahma's own window is given more
/// than a browser session; anything else served from here gets the least.
pub const fn capabilities_for(surface: ahma_common::hub::Surface) -> Capabilities {
    match surface {
        ahma_common::hub::Surface::Desktop => desktop_capabilities(),
        ahma_common::hub::Surface::Web | ahma_common::hub::Surface::Tui => capabilities(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command the TUI advertises is decided: either the browser may run
    /// it, or it is refused for a reason. A command added to the TUI fails this
    /// until someone puts it in one list or the other, which is the point.
    #[test]
    fn every_advertised_command_is_decided_for_the_browser() {
        let caps = capabilities();
        let mut heads: Vec<&str> = ahma_tui::commands::COMMANDS
            .iter()
            .filter_map(|c| c.usage.split_whitespace().next())
            .collect();
        heads.sort_unstable();
        heads.dedup();
        for head in heads {
            let rule = COMMANDS.iter().find(|r| r.head == head);
            // A rule that opens only some forms (`/mcp refresh`) leaves the
            // command itself refused, so it needs the general reason too.
            let allowed = rule.is_some_and(|r| r.only_first_arg.is_empty());
            let refused = REFUSED
                .iter()
                .any(|r| r.head == head && r.first_args.is_empty());
            assert!(
                allowed ^ refused,
                "{head} is advertised by the TUI but not decided for the browser (or decided \
                 twice): add it to COMMANDS or to REFUSED here, with why"
            );
            assert_eq!(caps.allows_command(head), allowed, "{head}");
            assert_eq!(caps.refusal(head).is_some(), refused, "{head}");
            for form in rule.map_or(&[][..], |r| r.only_first_arg) {
                let cmd = format!("{head} {form}");
                assert!(caps.allows_command(&cmd), "{cmd}");
                assert!(caps.refusal(&cmd).is_none(), "{cmd}");
            }
        }
    }

    /// A form `COMMANDS` refuses of a command it otherwise runs has words of its
    /// own, so `/doctor fix` is told what it would change and is not left to a
    /// generic line.
    #[test]
    fn every_refused_form_of_an_allowed_command_says_why() {
        let caps = capabilities();
        for rule in COMMANDS {
            for arg in rule.refuse_first_arg {
                let cmd = format!("{} {arg} x", rule.head);
                let said = caps
                    .refusal(&cmd)
                    .unwrap_or_else(|| panic!("{cmd} is refused with no reason in REFUSED"));
                assert!(said.first_args.contains(arg), "{cmd} got the general line");
            }
        }
    }

    /// A refusal is a sentence a human reads: it ends, it says where the thing
    /// is done or what to do instead (SPEC R-GUI.9), and a form that only reads
    /// is not told it writes.
    #[test]
    fn a_refusal_says_why_and_where() {
        let caps = capabilities();
        for r in REFUSED {
            assert!(r.why.ends_with('.'), "{}: {}", r.head, r.why);
            assert!(
                r.why.contains("`ahma tui`")
                    || r.why.contains("buttons")
                    || r.why.contains("closing this")
                    || r.why.contains("on this page"),
                "{} does not say where: {}",
                r.head,
                r.why
            );
        }
        for (cmd, reads) in [
            // The page shows the servers itself (R-GUI.13): see below.
            ("/mcp list", false),
            ("/agent list", true),
            ("/mcp add stdio rm -rf /", false),
            ("/mcp", false),
            ("/agent save a", false),
        ] {
            let why = caps.refusal(cmd).expect(cmd).why;
            assert_eq!(why.contains("only reads"), reads, "{cmd}: {why}");
        }
        // Nothing is said about a command that runs, or one ahma does not know.
        assert!(caps.refusal("/help").is_none());
        assert!(caps.refusal("/doctor why").is_none());
        assert!(caps.refusal("/unknown-skill do something").is_none());
        assert!(Capabilities::terminal().refusal("/setup").is_none());
    }

    /// The allow-list is what is enforced; the command table says the most each
    /// command can do (`ahma_tui/SPEC.md` R-UI.7). A browser session goes no
    /// higher than the workspace: nothing that writes the human's settings,
    /// and nothing that starts a program outside the sandbox except the one
    /// command named below. What it is refused below that line is refused
    /// for a reason about the page. Both lists are spelled out here, so a new
    /// exception above the line, or a new refusal of something harmless, is a
    /// decision and not an accident.
    #[test]
    fn what_runs_above_the_workspace_and_what_is_refused_below_it_is_named() {
        use ahma_tui::commands::{Authority, COMMANDS as TABLE, get};
        let caps = capabilities();
        let mut refused_below = Vec::new();
        let mut allowed_above = Vec::new();
        for row in TABLE {
            let command = get(row.usage).expect(row.usage);
            let allowed = caps.allows_command(command.name());
            if allowed && command.authority > Authority::Workspace {
                allowed_above.push(command.name());
            }
            if !allowed {
                assert!(
                    caps.refusal(command.name()).is_some(),
                    "{} is refused without a reason",
                    command.usage
                );
                if command.authority <= Authority::Workspace {
                    refused_below.push(command.name());
                }
            }
        }
        assert_eq!(
            refused_below,
            [
                // The page shows the servers in its Tools panel (R-GUI.13).
                "/mcp list",
                // The page shows these all the time.
                "/tasks",
                "/chat",
                "/log",
                // They change how the terminal's log pane shows it.
                "/log wrap",
                "/log files",
                "/log filter",
                // Read through the worker, and the page has no panel for it yet.
                "/files",
                // A tool call, but on any path the human names.
                "/log file",
                // Read, and not shown on the page yet.
                "/agent list",
                // The page's work list has no pins to show.
                "/pin",
                // Closing the tab is how a page is left.
                "/quit",
            ]
        );
        // The one thing above the workspace that runs here, by decision. It
        // starts again the stdio MCP servers already configured: programs
        // outside the sandbox, but the same ones a session starts when it
        // begins, so a tab that can open a session gains nothing by it. It
        // takes no argument and can name no new program; `/mcp add stdio`,
        // which can, stays in the terminal.
        assert_eq!(allowed_above, ["/mcp refresh"]);
        assert_eq!(get("/mcp refresh").unwrap().authority, Authority::Host);
        // The questions are answered on the page, with their own buttons.
        for answer in ["/approve", "/reject"] {
            assert_eq!(get(answer).unwrap().authority, Authority::Answers);
            assert!(!caps.allows_command(answer));
        }
    }

    /// `/tasks`, `/chat` and `/log` move the terminal's panes and focus. The page
    /// has no panes to move: run there they changed nothing a human could see.
    /// So they are refused, each saying where on the page the thing already
    /// is, and not sent to the terminal for something this page shows.
    #[test]
    fn a_command_that_only_moves_the_terminals_panes_says_where_the_page_shows_it() {
        let caps = capabilities();
        for (cmd, shows) in [
            ("/tasks", "work list"),
            ("/chat", "conversation"),
            ("/log", "Log panel"),
        ] {
            assert!(!caps.allows_command(cmd), "{cmd} does nothing in a page");
            let why = caps.refusal(cmd).expect(cmd).why;
            assert!(
                why.contains(shows) && why.contains("on this page"),
                "{cmd}: {why}"
            );
            assert!(
                !why.contains("ahma tui"),
                "{cmd} is not a reason to leave: {why}"
            );
        }
        // The other form of `/log` keeps its own reason.
        let file = caps.refusal("/log file /var/log/system.log").unwrap().why;
        assert!(file.contains("log monitor"), "{file}");
    }

    /// The page has the workspace's files in its Files panel (SPEC R-GUI.15),
    /// so `/files` typed there says where that is, in a browser tab and in
    /// ahma's own window alike, and is not a reason to leave for a terminal.
    #[test]
    fn files_says_where_the_page_shows_the_workspaces_files() {
        for caps in [capabilities(), desktop_capabilities()] {
            for typed in ["/files", "/files docs"] {
                assert!(!caps.allows_command(typed), "{typed}");
                let why = caps.refusal(typed).expect(typed).why;
                assert!(
                    why.contains("Files panel") && why.contains("on this page"),
                    "{typed}: {why}"
                );
                assert!(!why.contains("ahma tui"), "{typed}: {why}");
            }
        }
    }

    /// In a terminal `/mcp list` prints each server with its whole address or
    /// command line. The page lists the servers in its Tools panel, without
    /// what could hold a credential (SPEC R-GUI.13), so the command says
    /// where that is and is not a reason to leave. The forms that change a
    /// server keep their own reason.
    #[test]
    fn mcp_list_says_where_the_page_shows_the_servers() {
        let caps = capabilities();
        assert!(!caps.allows_command("/mcp list"));
        let why = caps.refusal("/mcp list").unwrap().why;
        assert!(
            why.contains("Tools panel") && why.contains("on this page"),
            "{why}"
        );
        assert!(!why.contains("ahma tui"), "{why}");
        // Refreshing changes no server: it is the one form that runs here.
        assert!(caps.allows_command("/mcp refresh"));
        for changes in ["/mcp add http http://x y", "/mcp remove y", "/mcp off"] {
            let why = caps.refusal(changes).expect(changes).why;
            assert!(
                why.contains("changes which MCP servers"),
                "{changes}: {why}"
            );
        }
    }

    /// The commands that take a dangerous first argument are refused in that
    /// form and allowed in the others.
    #[test]
    fn a_safe_command_is_not_a_way_to_a_dangerous_one() {
        let caps = capabilities();
        for (cmd, ok) in [
            ("/log", false),
            ("/log file /var/log/system.log", false),
            ("/doctor", true),
            ("/doctor why is the sandbox off", true),
            ("/doctor fix 1", false),
            ("/provider", true),
            ("/provider add x http://y", false),
            ("/provider numctx 4096", false),
            // One form of `/mcp` runs; the command alone and the rest do not.
            ("/mcp refresh", true),
            ("/mcp", false),
            ("/mcp on", false),
            ("/mcp add stdio rm -rf /", false),
            ("/mcp add http http://x y", false),
            ("/mcp remove y", false),
            ("/export markdown", true),
            // Things that are not commands at all.
            ("/", false),
            ("", false),
            ("/unknown-skill do something", false),
        ] {
            assert_eq!(caps.allows_command(cmd), ok, "{cmd:?}");
        }
        assert!(!caps.host_commands && !caps.persistent_answers);
        assert!(
            !caps.terminal_views,
            "the page draws none of the terminal's own questions"
        );
        assert!(caps.wait_for_presentation);
    }

    // ── ahma's own window ──────────────────────────────────────────────────

    /// The window is the human's own: it is given the host shell, which no
    /// browser session is (SPEC R-DESK.4). Which one a session is follows
    /// from the surface, and the surface from the server having no pairing
    /// (`crate::surface_for`).
    #[test]
    fn the_window_runs_the_host_shell_and_a_browser_session_does_not() {
        use ahma_common::hub::Surface;
        assert!(capabilities_for(Surface::Desktop).host_commands);
        assert!(!capabilities_for(Surface::Web).host_commands);
        // A terminal is never served by this crate; asked anyway, it gets the
        // least, not the most.
        assert!(!capabilities_for(Surface::Tui).host_commands);
        for surface in [Surface::Web, Surface::Tui] {
            assert!(
                !capabilities_for(surface).allows_command("/mcp add stdio sh -c x"),
                "{surface:?}"
            );
        }
    }

    /// Every command the TUI advertises is decided for the window too: it
    /// runs, or it is refused with a reason. One added later is closed there
    /// until someone decides.
    #[test]
    fn every_advertised_command_is_decided_for_the_window() {
        let caps = desktop_capabilities();
        let mut heads: Vec<&str> = ahma_tui::commands::COMMANDS
            .iter()
            .filter_map(|c| c.usage.split_whitespace().next())
            .collect();
        heads.sort_unstable();
        heads.dedup();
        for head in heads {
            let rule = DESKTOP_COMMANDS.iter().find(|r| r.head == head);
            let allowed = rule.is_some_and(|r| r.only_first_arg.is_empty());
            let refused = DESKTOP_REFUSED
                .iter()
                .any(|r| r.head == head && r.first_args.is_empty());
            assert!(
                allowed ^ refused,
                "{head} is advertised by the TUI but not decided for the window (or decided \
                 twice): add it to DESKTOP_COMMANDS or to DESKTOP_REFUSED, with why"
            );
            assert_eq!(caps.allows_command(head), allowed, "{head}");
            assert_eq!(caps.refusal(head).is_some(), refused, "{head}");
        }
        for rule in DESKTOP_COMMANDS {
            for arg in rule.refuse_first_arg {
                let cmd = format!("{} {arg} x", rule.head);
                let said = caps
                    .refusal(&cmd)
                    .unwrap_or_else(|| panic!("{cmd} is refused with no reason"));
                assert!(said.first_args.contains(arg), "{cmd} got the general line");
            }
        }
    }

    /// The window is never given less than a browser tab.
    #[test]
    fn the_window_runs_everything_a_browser_session_runs() {
        let (browser, window) = (capabilities(), desktop_capabilities());
        let table = ahma_tui::commands::COMMANDS
            .iter()
            .map(|row| ahma_tui::commands::get(row.usage).expect(row.usage).name());
        for cmd in table.chain(["/mcp refresh", "/doctor why", "/provider", "/run x"]) {
            if browser.allows_command(cmd) {
                assert!(window.allows_command(cmd), "{cmd}");
            }
        }
        assert!(browser.runs_bare_skill_names() && window.runs_bare_skill_names());
    }

    /// What the window runs that a browser session does not: the commands that
    /// save a setting, a provider, a profile or an MCP server, the one that
    /// stores a program ahma will start, and a log monitor on a path the
    /// human names.
    #[test]
    fn the_window_saves_what_a_browser_session_may_not() {
        let (browser, window) = (capabilities(), desktop_capabilities());
        for cmd in [
            "/connect",
            "/sync",
            "/async",
            "/minimize on",
            "/provider add x http://y m",
            "/provider numctx 4096",
            "/agent list",
            "/agent save a",
            "/agent load a",
            "/agent delete a",
            "/mcp add stdio node server.js",
            "/mcp add http http://x y",
            "/mcp remove y",
            "/mcp on",
            "/mcp off",
            "/log file build.log",
        ] {
            assert!(!browser.allows_command(cmd), "{cmd} in a browser");
            assert!(window.allows_command(cmd), "{cmd} in the window");
            assert!(window.refusal(cmd).is_none(), "{cmd}");
        }
    }

    /// `/connect` runs in ahma's own window (SPEC R-DESK.4): its two steps are
    /// a dialog the page draws, and a key is never typed. A browser session
    /// still refuses it, for saving a provider (R-GUI.9). `/setup llm`, the
    /// same wizard by its older name, is refused on both with `/setup`: a
    /// command's forms are decided by the command's one rule.
    #[test]
    fn the_window_runs_connect_and_a_browser_session_does_not() {
        let (browser, window) = (capabilities(), desktop_capabilities());
        assert!(window.allows_command("/connect"));
        assert!(window.refusal("/connect").is_none());

        assert!(!browser.allows_command("/connect"));
        let why = browser.refusal("/connect").expect("a reason").why;
        assert!(
            why.contains("saves an LLM provider") && why.contains("`ahma tui` or `ahma desktop`"),
            "it says why, and both places that run it: {why}"
        );

        for (surface, caps) in [("a browser", browser), ("the window", window)] {
            assert!(!caps.allows_command("/setup llm"), "{surface}");
            assert!(caps.refusal("/setup llm").is_some(), "{surface}");
        }
    }

    /// What the window does not run, every one named, and none of them for a
    /// reason about trust: each opens something the page cannot show yet, or
    /// is something the page already does another way. So the list is what
    /// is left to build, and a command added to it is a decision.
    #[test]
    fn what_the_window_does_not_run_is_named_and_is_about_the_page() {
        use ahma_tui::commands::{COMMANDS as TABLE, get};
        let caps = desktop_capabilities();
        let refused: Vec<&str> = TABLE
            .iter()
            .map(|row| get(row.usage).expect(row.usage).name())
            .filter(|name| !caps.allows_command(name))
            .collect();
        assert_eq!(
            refused,
            [
                // It opens a view only the terminal draws.
                "/setup",
                // On the page already.
                "/mcp list",
                "/tasks",
                "/chat",
                "/log",
                "/log wrap",
                "/log files",
                "/log filter",
                // Read through the worker, and the page has no panel for it yet.
                "/files",
                // Answered with the question's own buttons.
                "/approve",
                "/reject",
                // A view or a question only the terminal draws, again.
                "/doctor fix",
                "/settings",
                // The page's work list has no pins to show.
                "/pin",
                // Closing the window is how it is left.
                "/quit",
            ]
        );
        for r in DESKTOP_REFUSED {
            assert!(r.why.ends_with('.'), "{}: {}", r.head, r.why);
            assert!(
                r.why.contains("`ahma tui`")
                    || r.why.contains("buttons")
                    || r.why.contains("closing this")
                    || r.why.contains("on this page"),
                "{} does not say where: {}",
                r.head,
                r.why
            );
            for trust in [
                "saves",
                "writes",
                "changes ahma's settings",
                "changes which",
            ] {
                assert!(
                    !r.why.contains(trust),
                    "{}: the window may do that, so it is no reason: {}",
                    r.head,
                    r.why
                );
            }
        }
        for (cmd, says) in [
            ("/setup", "does not show"),
            ("/setup set tools.timeout_secs 1", "does not show"),
            // The model wizard by its other name is refused with `/setup`.
            ("/setup llm", "does not show"),
            ("/settings", "does not have"),
            ("/doctor fix 1", "cannot ask"),
            ("/mcp list", "Tools panel"),
            ("/log", "Log panel"),
        ] {
            let why = caps.refusal(cmd).expect(cmd).why;
            assert!(why.contains(says), "{cmd}: {why}");
        }
    }

    /// Saved answers are not the window's yet: the page has no way to give
    /// one (it cannot show the line that says what is saved, nor ask twice).
    /// Until it has, an `always` is refused there as in a browser, so no
    /// button on the page is one that fails.
    #[test]
    fn the_window_does_not_save_an_answer_yet() {
        let caps = desktop_capabilities();
        assert!(!caps.persistent_answers);
        assert!(
            !caps.terminal_views,
            "nor does the window draw the terminal's own questions"
        );
        assert!(caps.wait_for_presentation);
    }
}
