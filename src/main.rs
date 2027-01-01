// Windows GUI subsystem (regression): double-clicking the exe
// opens only the app window, no black console behind it.
// CLI commands re-attach to the parent terminal in main()
// (attach_parent_console) so their output still lands there.
// A no-GUI build stays a plain console program.
#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]

#[cfg(feature = "gui")]
mod gui;

use ineedspace::acp::AgentEvent;
use ineedspace::extras;
use ineedspace::harness;
use ineedspace::mailbox;
use ineedspace::skills;
use ineedspace::team;
use ineedspace::store::Store;
use ineedspace::turn::{run_turn, run_turn_background, TurnControl};
use std::io::{BufRead, Write};

fn unknown_sub(cmd: &str, sub: &str, usage: &str) -> ! {
    eprintln!("Unknown {cmd} subcommand '{sub}'. Use: {usage}");
    std::process::exit(2);
}

/// Resolve a CLI agent selector or exit plainly. Unknown and
/// duplicate names are errors here, exactly like the team API:
/// silently picking the first same-name agent (or queueing mail
/// for a typo nobody wakes) is how work lands on the wrong agent.
fn resolve_agent_or_exit(store: &Store, selector: &str) -> ineedspace::store::Agent {
    match store.resolve_agent(selector) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// Mail/channel sender from the CLI: "owner", or a known agent
/// (canonicalized to its id, so name-vs-id self-mail and channel
/// sender exclusion cannot be dodged by spelling). Anything else
/// is refused instead of forging a sender nobody can reply to.
fn resolve_sender_or_exit(store: &Store, from: &str) -> String {
    if from.trim().eq_ignore_ascii_case("owner") {
        return "owner".into();
    }
    resolve_agent_or_exit(store, from).id
}

/// Pre-store CLI syntax validation (regression): extra/missing
/// args are usage errors BEFORE the data folder is created or
/// any action runs. Returns Some(usage) on error.
fn validate_cli(cmd: &str, args: &[String]) -> Option<String> {
    let n = args.len();
    let sub = args.get(1).map(|s| s.as_str());
    let bad = |u: &str| Some(u.to_string());
    // help forms are exact
    if matches!(cmd, "--help" | "-h" | "help") {
        return if n > 2 { bad("ineedspace help [command]") } else { None };
    }
    if matches!(sub, Some("--help" | "-h" | "help")) {
        return if n > 2 { bad("ineedspace <command> --help") } else { None };
    }
    match cmd {
        "create" => {
            if args[1..].iter().any(|a| matches!(a.as_str(), "--help" | "-h" | "help")) {
                return bad("ineedspace create [name] [harness] [model]");
            }
            None
        }
        "stop" => {
            // stop [--agent X]: only the selector, nothing else.
            let mut i = 1;
            let mut seen = false;
            while i < n {
                if args[i] == "--agent" && !seen { seen = true; i += 2; }
                else if args[i].starts_with("--agent=") && !seen {
                    seen = true; i += 1;
                } else {
                    return bad("ineedspace stop [--agent <id-or-name>]");
                }
            }
            if i > n { return bad("ineedspace stop [--agent <id-or-name>]"); }
            None
        }
        "chat" => {
            // Strip --agent selector, rest is prompt/reserved.
            let mut rest: Vec<&str> = Vec::new();
            let mut i = 1;
            while i < n {
                if args[i] == "--agent" { i += 2; }
                else if args[i].starts_with("--agent=") { i += 1; }
                else { rest.push(&args[i]); i += 1; }
            }
            if rest.is_empty() {
                return bad("ineedspace chat [--agent X] <prompt...> | chat clear|threads|open <id>");
            }
            match rest[0] {
                "clear" | "threads" if rest.len() != 1 =>
                    bad("ineedspace chat clear|threads [--agent X]"),
                "open" if rest.len() != 2 =>
                    bad("ineedspace chat open <archive-id> [--agent X]"),
                _ => None,
            }
        }
        "channel" => match sub {
            Some("read") if n > 3 => bad("ineedspace channel read [channel]"),
            None if n > 1 => bad("ineedspace channel read [channel]"),
            Some("post") if n < 5 => bad("ineedspace channel post <from> <channel> <text...>"),
            Some("read" | "post") | None => None,
            Some(o) => bad(&format!("unknown channel subcommand '{o}'")),
        },
        "routine" => match sub {
            Some("delete") if n != 3 => bad("ineedspace routine delete <id>"),
            Some("list") if n != 2 => bad("ineedspace routine list"),
            Some("add") if n < 5 => bad("ineedspace routine add <agent> <minutes> <text...>"),
            Some("add" | "delete" | "list") | None => None,
            Some(o) => bad(&format!("unknown routine subcommand '{o}'")),
        },
        "workflow" => match sub {
            Some("delete" | "run") if n != 3 => bad("ineedspace workflow run|delete <name>"),
            Some("list") if n != 2 => bad("ineedspace workflow list"),
            Some("add") if n < 4 => bad("ineedspace workflow add <name> <agent:prompt>..."),
            Some("add" | "delete" | "run" | "list") | None => None,
            Some(o) => bad(&format!("unknown workflow subcommand '{o}'")),
        },
        "plugins" => match sub {
            Some("list") if n != 2 => bad("ineedspace plugins list"),
            Some("call") if !(4..=5).contains(&n) =>
                bad("ineedspace plugins call <name> <tool> [json-args]"),
            Some("enable" | "disable") if n != 4 =>
                bad("ineedspace plugins enable|disable <agent> <plugin>"),
            Some("list" | "call" | "enable" | "disable") | None => None,
            Some(o) => bad(&format!("unknown plugins subcommand '{o}'")),
        },
        "outbox" => match sub {
            Some("send") if !(n == 2 || (n == 3 && args[2] == "--force")) =>
                bad("ineedspace outbox send [--force]"),
            Some("list") if n != 2 => bad("ineedspace outbox list"),
            Some("queue") if n < 5 => bad("ineedspace outbox queue <adapter> <to> <text...>"),
            Some("retry") if n != 3 => bad("ineedspace outbox retry <id>"),
            Some("send" | "list" | "queue" | "retry") | None => None,
            Some(o) => bad(&format!("unknown outbox subcommand '{o}'")),
        },
        "voice" => match sub {
            Some("doctor") if n != 2 => bad("ineedspace voice doctor"),
            Some("record") if n > 3 => bad("ineedspace voice record [secs]"),
            Some("transcribe") if n != 3 => bad("ineedspace voice transcribe <audio>"),
            Some("speak") if n < 3 => bad("ineedspace voice speak <text...>"),
            Some("doctor" | "record" | "transcribe" | "speak") => None,
            _ => bad("ineedspace voice doctor|record|transcribe|speak"),
        },
        "crm" => match sub {
            Some("add") if !(3..=5).contains(&n) => bad("ineedspace crm add <name> [email] [plan]"),
            Some("list") if n != 2 => bad("ineedspace crm list"),
            Some("pay") if n < 4 => bad("ineedspace crm pay <name> <cents> [note]"),
            Some("note") if n < 4 => bad("ineedspace crm note <name> <text...>"),
            Some("add" | "list" | "pay" | "note") | None => None,
            Some(o) => bad(&format!("unknown crm subcommand '{o}'")),
        },
        "catalog" => match sub {
            Some("install") if n != 3 => bad("ineedspace catalog install <slug>"),
            Some("pin") if n != 4 => bad("ineedspace catalog pin <slug> <version>"),
            Some("install" | "pin" | "list" | "search") | None => None,
            Some(o) => bad(&format!("unknown catalog subcommand '{o}'")),
        },
        "cua" => match sub {
            Some("screenshot") if n != 2 => bad("ineedspace cua screenshot"),
            Some("click") if !(n == 4 || (n == 5 && args[4] == "--yes")) =>
                bad("ineedspace cua click <x> <y> [--yes]"),
            Some("key") if !(n == 3 || (n == 4 && args[3] == "--yes"))
                || args.get(2).map(|s| s.as_str()) == Some("--yes") =>
                bad("ineedspace cua key <key> [--yes]"),
            Some("type") if n < 3 => bad("ineedspace cua type <text...> [--yes]"),
            Some("screenshot" | "click" | "key" | "type") => None,
            _ => bad("ineedspace cua screenshot|click|type|key"),
        },
        "remote" => match sub {
            Some("pair" | "pending" | "capture") if n != 2 =>
                bad("ineedspace remote pair|pending|capture"),
            Some("redeem" | "approve" | "reject") if n != 3 =>
                bad("ineedspace remote redeem <code> | approve|reject <id>"),
            Some("frames") if n > 3 => bad("ineedspace remote frames [after]"),
            Some("stream") => match args.get(2).map(|s| s.as_str()) {
                Some("start" | "stop" | "status") if n == 3 => None,
                _ => bad("ineedspace remote stream start|stop|status"),
            },
            Some("pair" | "pending" | "capture" | "redeem" | "approve"
                 | "reject" | "frames") => None,
            _ => bad("ineedspace remote pair|redeem|stream|capture|frames|pending|approve|reject"),
        },
        "custom-harness" => match sub {
            Some("list") if n != 2 => bad("ineedspace custom-harness list"),
            Some("add") if n < 4 => bad("ineedspace custom-harness add <label> <command...>"),
            Some("list" | "add") | None => None,
            Some(o) => bad(&format!("unknown custom-harness subcommand '{o}'")),
        },
        "mail" => match sub {
            Some("send") if n < 5 => bad("ineedspace mail send <from> <to> <text...>"),
            Some("send" | "inbox" | "compact") | None => None,
            Some(o) => bad(&format!("unknown mail subcommand '{o}'")),
        },
        _ => None,
    }
}

/// Does this invocation want a terminal? Everything except the
/// GUI itself: CLI, help, serve/background, and the stdio
/// servers (their pipes are already valid handles, so attaching
/// only fills handles that are missing, never replaces pipes).
fn wants_console(cmd: &str) -> bool {
    cmd != "gui"
}

/// Windows GUI-subsystem processes start with no console and
/// null std handles. For a CLI invocation from a terminal,
/// attach to that terminal and point any missing std handle at
/// it, before the first println (std caches handles on first
/// use). Handles the parent already gave us (pipes, redirected
/// files) are left exactly as they are. When there is no parent
/// console (double-click, shortcut) AttachConsole fails and we
/// stay silent, which is the point. Trade-off, by design: the
/// shell prompt returns immediately for a GUI-subsystem exe and
/// CLI output can land after it; output itself is not lost.
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(pid: u32) -> i32;
        fn GetStdHandle(which: i32) -> isize;
        fn SetStdHandle(which: i32, handle: isize) -> i32;
        fn SetConsoleOutputCP(cp: u32) -> i32;
        fn SetConsoleCP(cp: u32) -> i32;
        fn CreateFileW(
            name: *const u16, access: u32, share: u32,
            sec: *const core::ffi::c_void, disp: u32,
            flags: u32, template: isize,
        ) -> isize;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_INPUT: i32 = -10;
    const STD_OUTPUT: i32 = -11;
    const STD_ERROR: i32 = -12;
    unsafe {
        let missing = |which: i32| {
            let h = GetStdHandle(which);
            h == 0 || h == -1
        };
        if !missing(STD_INPUT) && !missing(STD_OUTPUT) && !missing(STD_ERROR) {
            return; // pipes/redirection already wired
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return; // no parent terminal: stay windowless
        }
        // Rust writes UTF-8; an OEM-codepage console would
        // mojibake em dashes and non-ASCII agent text.
        SetConsoleOutputCP(65001);
        SetConsoleCP(65001);
        // CONIN$/CONOUT$ name the console we just attached to.
        let open = |name: &str, access: u32| -> isize {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            CreateFileW(wide.as_ptr(), access, 0x1 | 0x2,
                        core::ptr::null(), 3, 0, 0)
        };
        if missing(STD_INPUT) {
            let h = open("CONIN$", 0x8000_0000); // GENERIC_READ
            if h != -1 { SetStdHandle(STD_INPUT, h); }
        }
        for which in [STD_OUTPUT, STD_ERROR] {
            if missing(which) {
                let h = open("CONOUT$", 0x4000_0000); // GENERIC_WRITE
                if h != -1 { SetStdHandle(which, h); }
            }
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

/// Fatal GUI errors have no console to print to on Windows:
/// show them in a message box instead of vanishing. No-op
/// elsewhere (stderr already reaches the person).
fn fatal_dialog(msg: &str) {
    eprintln!("{msg}");
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16,
                           caption: *const u16, kind: u32) -> i32;
        }
        let text: Vec<u16> = msg.encode_utf16().chain([0]).collect();
        let cap: Vec<u16> = "ineedspace".encode_utf16().chain([0]).collect();
        unsafe {
            // MB_OK | MB_ICONERROR | MB_SETFOREGROUND
            MessageBoxW(0, text.as_ptr(), cap.as_ptr(), 0x10 | 0x1_0000);
        }
    }
}

/// Attempts/backoff suffix for outbox list/send (regression).
fn outbox_retry_note(i: &team::OutboxItem) -> String {
    let mut note = String::new();
    if i.attempts > 0 {
        note += &format!(" (attempts: {})", i.attempts);
    }
    let now = ineedspace::store::now_ms();
    if i.next_retry_ms > now {
        note += &format!(" (retry in {}s, or outbox send --force)",
            (i.next_retry_ms - now).div_ceil(1000));
    }
    note
}

fn main() {
    // Piping CLI output into `head` must exit quietly, not panic with
    // "failed printing to stdout: Broken pipe". Rust ignores SIGPIPE
    // by default; restore the OS default on unix.
    #[cfg(unix)]
    unsafe {
        extern "C" { fn signal(signum: i32, handler: usize) -> usize; }
        signal(13, 0); // SIGPIPE, SIG_DFL
    }
    let args: Vec<String> = std::env::args_os().skip(1)
        .map(|a| a.to_string_lossy().to_string()).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("gui");
    if wants_console(cmd) {
        attach_parent_console();
    } else {
        // GUI mode, no console on Windows: a main-thread panic
        // would vanish silently, so surface it in a dialog.
        #[cfg(windows)]
        {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                prev(info);
                if std::thread::current().name() == Some("main") {
                    fatal_dialog(&format!(
                        "ineedspace hit an internal error and has to close.\n\n{info}"));
                }
            }));
        }
    }
    const COMMANDS: &[&str] = &["gui","doctor","harness","agents","create","chat","mail","channel","routine","workflow","serve","plugins","catalog","outbox","voice","capture","crm","cua","remote","usage","skills","custom-harness","background","stop","mock-acp","mcp-browser","--help","-h","help"];
    if !COMMANDS.contains(&cmd) {
        eprintln!("Unknown command '{cmd}'. Use: gui, doctor, harness, agents, create, chat, mail, channel, routine, workflow, serve, plugins, catalog, outbox, voice, capture, crm, cua, remote, usage, skills, custom-harness, background, stop");
        std::process::exit(2);
    }
    // Help anywhere as first arg after a known command: usage,
    // exit 0, zero side effects (before Store::open/seed).
    // `create --help` must never create an agent named --help,
    // `capture --help` must never capture the screen.
    let usage = |c: &str| -> String {
        match c {
            "create" => "ineedspace create [name] [harness] [model]".into(),
            "chat" => "ineedspace chat [--agent <id-or-name>] [prompt...]  |  chat clear [--agent X] (new chat, archives history)".into(),
            "serve" => "ineedspace serve [port]".into(),
            "gui" => "ineedspace gui".into(),
            "doctor" => "ineedspace doctor".into(),
            "agents" => "ineedspace agents".into(),
            "harness" => "ineedspace harness".into(),
            "usage" => "ineedspace usage".into(),
            "skills" => "ineedspace skills list [--agent <id-or-name>]".into(),
            "capture" => "ineedspace capture".into(),
            "background" => "ineedspace background [--once]  (routines + mailbox wake without the GUI)".into(),
            "stop" => "ineedspace stop [--agent <id-or-name>]  (stop a running turn, even from another window/process)".into(),
            "mail" => "ineedspace mail send <from> <to> <text...>  |  mail inbox <agent>  |  mail compact (drop dead event-log history, unread mail is kept)".into(),
            "mcp-browser" => "ineedspace mcp-browser --agent <id> [--data <folder>]  (built-in browser MCP server; started by the app, not by hand)".into(),
            other => format!("ineedspace {other} [subcommand] (try: ineedspace {other} list)"),
        }
    };
    if let Some(u) = validate_cli(cmd, &args) {
        eprintln!("Usage: {u}");
        std::process::exit(2);
    }
    if matches!(cmd, "--help" | "-h" | "help") {
        if let Some(c) = args.get(1).map(|s| s.as_str()) {
            if COMMANDS.contains(&c) && !matches!(c, "--help" | "-h" | "help") {
                println!("{}", usage(c));
                return;
            }
            eprintln!("Unknown command '{c}'");
            std::process::exit(2);
        }
        println!("ineedspace — agent workspace");
        println!("Use: gui, doctor, harness, agents, create, chat, mail, channel, routine, workflow, serve, plugins, catalog, outbox, voice, capture, crm, cua, remote, usage, skills, custom-harness, background, stop");
        println!("No command opens the GUI. Start with: ineedspace doctor");
        return;
    }
    if matches!(args.get(1).map(|s| s.as_str()), Some("--help" | "-h" | "help")) {
        println!("{}", usage(cmd));
        return;
    }
    // Fixed-arity commands reject extra args instead of ignoring.
    let max_args = match cmd {
        "gui" | "doctor" | "harness" | "agents" | "usage" | "capture" | "mock-acp" => Some(1),
        "serve" => Some(2),
        "create" => Some(4),
        _ => None,
    };
    if let Some(m) = max_args {
        if args.len() > m {
            eprintln!("Too many arguments. Use: {}", usage(cmd));
            std::process::exit(2);
        }
    }
    if cmd == "create" {
        if let Some(name) = args.get(1) {
            if name.trim().is_empty() || name.starts_with('-') {
                eprintln!("Agent name must not be empty or start with '-'. Use: {}", usage(cmd));
                std::process::exit(2);
            }
        }
    }
    if cmd == "mcp-browser" {
        // Built-in browser MCP server (regression): stdio only,
        // started by an agent harness mid-turn. Strict args;
        // stdout is the protocol, errors go to stderr.
        let mut agent_id: Option<String> = None;
        let mut data: Option<String> = None;
        let mut rest = args[1..].iter();
        while let Some(a) = rest.next() {
            let slot = match a.as_str() {
                "--agent" => &mut agent_id,
                "--data" => &mut data,
                other => {
                    eprintln!("Unknown mcp-browser argument '{other}'. Use: {}", usage(cmd));
                    std::process::exit(2);
                }
            };
            if slot.is_some() {
                eprintln!("{a} given twice. Use: {}", usage(cmd));
                std::process::exit(2);
            }
            match rest.next() {
                Some(v) if !v.trim().is_empty() => *slot = Some(v.clone()),
                _ => {
                    eprintln!("{a} needs a value. Use: {}", usage(cmd));
                    std::process::exit(2);
                }
            }
        }
        let Some(agent_id) = agent_id else {
            eprintln!("mcp-browser needs --agent <id>. Use: {}", usage(cmd));
            std::process::exit(2);
        };
        let root = data.map(std::path::PathBuf::from)
            .unwrap_or_else(Store::default_root);
        let store = match Store::open(root) {
            Ok(s) => s,
            Err(e) => { eprintln!("Could not open the data folder: {e}"); std::process::exit(1); }
        };
        if let Err(e) = ineedspace::browser_mcp::serve(&store, &agent_id) {
            eprintln!("mcp-browser: {e}");
            std::process::exit(1);
        }
        return;
    }
    let store = match Store::open(Store::default_root()) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!(
                "Could not open the data folder: {e}\nCheck the folder is writable, then run: ineedspace doctor");
            if cmd == "gui" { fatal_dialog(&msg); } else { eprintln!("{msg}"); }
            std::process::exit(1);
        }
    };
    let _ = skills::seed_skills(&store.root);

    match cmd {
        "doctor" => { if !doctor(&store) { std::process::exit(1); } }
        "harness" => {
            for s in harness::statuses() {
                println!(
                    "{:<14} {:<32} {}",
                    s.def.id,
                    s.def.label,
                    s.resolved
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| format!("not installed ({})", s.def.install_hint))
                );
            }
        }
        "agents" => {
            match store.agents_checked() {
                Ok(_) => {}
                Err(e) => { eprintln!("PROBLEM roster: {e}"); std::process::exit(1); }
            }
            for a in store.agents() {
                println!("{}  {}  harness={} model={}", a.id, a.name, a.harness, a.model);
            }
        }
        "create" => {
            let name = args.get(1).map(|s| s.as_str()).unwrap_or("Scout");
            let harness_id = args.get(2).map(|s| s.as_str()).unwrap_or("embedded");
            let def = harness::find(harness_id);
            if def.is_none()
                && !harness::custom_harnesses(&store.root).iter().any(|c| c.id == harness_id)
            {
                eprintln!("Unknown harness '{harness_id}'. Run: ineedspace harness");
                std::process::exit(2);
            }
            let model = args
                .get(3)
                .map(|s| s.as_str())
                .unwrap_or_else(|| def.map(|d| d.default_model).unwrap_or(""));
            let used: Vec<u8> = store.agents().iter().map(|a| a.avatar).collect();
            let avatar = (0..7u8).find(|i| !used.contains(i)).unwrap_or((used.len() % 7) as u8);
            match store.create_agent(name, avatar, harness_id, model, None) {
                Ok(a) => println!("created {} ({})", a.name, a.id),
                Err(e) => {
                    eprintln!("Could not create agent: {e}");
                    std::process::exit(1);
                }
            }
        }
        "stop" => {
            // Headless Stop (regression): write the turn-bound
            // stop request, then confirm the lock actually
            // freed. Exit 0 only when confirmed stopped.
            let mut selector: Option<String> = None;
            let mut rest = args[1..].iter();
            while let Some(a) = rest.next() {
                if a == "--agent" {
                    match rest.next() {
                        Some(v) if !v.trim().is_empty() => selector = Some(v.clone()),
                        _ => { eprintln!("--agent needs an agent id or name"); std::process::exit(2); }
                    }
                } else if let Some(v) = a.strip_prefix("--agent=") {
                    if v.trim().is_empty() {
                        eprintln!("--agent needs one non-empty agent id or name");
                        std::process::exit(2);
                    }
                    selector = Some(v.to_string());
                }
            }
            let agent = match &selector {
                Some(sel) => resolve_agent_or_exit(&store, sel),
                None => {
                    // No selector: the one running agent, else
                    // the only agent, else ask plainly.
                    let agents = match store.agents_checked() {
                        Ok(a) => a,
                        Err(e) => {
                            eprintln!("Agent list is damaged: {e}");
                            std::process::exit(1);
                        }
                    };
                    let running: Vec<_> = agents.iter()
                        .filter(|a| ineedspace::turn::turn_running_elsewhere(&store, &a.id))
                        .cloned().collect();
                    match running.len() {
                        1 => running.into_iter().next().unwrap(),
                        0 if agents.len() == 1 => agents.into_iter().next().unwrap(),
                        0 => {
                            eprintln!("No turn is running. Use: ineedspace stop --agent <id-or-name>");
                            std::process::exit(1);
                        }
                        _ => {
                            eprintln!("Several turns are running; pick one with --agent: {}",
                                running.iter().map(|a| format!("{} ({})", a.name, a.id))
                                    .collect::<Vec<_>>().join(", "));
                            std::process::exit(2);
                        }
                    }
                }
            };
            match ineedspace::turn::request_turn_stop(&store, &agent) {
                Ok(tid) => {
                    // Confirm by turn_id, not lock alone
                    // (regression audit): the next turn for this
                    // agent may already hold the lock.
                    let deadline = std::time::Instant::now()
                        + std::time::Duration::from_secs(15);
                    while std::time::Instant::now() < deadline {
                        let gone = ineedspace::turn::read_turn_state(&store, &agent.id)
                            .map(|i| i.turn_id != tid).unwrap_or(true);
                        if gone {
                            println!("Stopped {}'s turn.", agent.name);
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    eprintln!("Stop requested for {}, but the turn has not ended yet. Check again, or end that process.", agent.name);
                    std::process::exit(1);
                }
                Err(e) => { eprintln!("{e}"); std::process::exit(1); }
            }
        }
        "chat" => {
            // chat [--agent <id-or-name>] [prompt...]
            let mut selector: Option<String> = None;
            let mut prompt_parts: Vec<String> = Vec::new();
            let mut rest = args[1..].iter();
            while let Some(a) = rest.next() {
                if a == "--agent" {
                    if selector.is_some() { eprintln!("--agent given twice"); std::process::exit(2); }
                    match rest.next() {
                        Some(v) if !v.trim().is_empty() => selector = Some(v.clone()),
                        _ => { eprintln!("--agent needs an agent id or name"); std::process::exit(2); }
                    }
                } else if let Some(v) = a.strip_prefix("--agent=") {
                    if selector.is_some() || v.trim().is_empty() {
                        eprintln!("--agent needs one non-empty agent id or name");
                        std::process::exit(2);
                    }
                    selector = Some(v.to_string());
                } else {
                    prompt_parts.push(a.clone());
                }
            }
            let agent = match &selector {
                Some(sel) => resolve_agent_or_exit(&store, sel),
                None => {
                    let agents = store.agents();
                    match agents.len() {
                        1 => agents.into_iter().next().unwrap(),
                        0 => {
                            eprintln!("No agent yet. Run: ineedspace create Scout embedded");
                            std::process::exit(1);
                        }
                        _ => {
                            eprintln!("Several agents exist; pick one with --agent <id-or-name>: {}",
                                agents.iter().map(|a| format!("{} ({})", a.name, a.id))
                                    .collect::<Vec<_>>().join(", "));
                            std::process::exit(2);
                        }
                    }
                }
            };
            // chat threads [--agent X]: current + archived chats.
            if prompt_parts.len() == 1 && prompt_parts[0] == "threads" {
                for t in store.threads(&agent.id) {
                    println!("{} {} ({} messages){}", t.id, t.title, t.messages,
                        if t.current { " [current]" } else { "" });
                }
                return;
            }
            // chat open <archive-id> [--agent X]: swap thread in.
            if prompt_parts.len() == 2 && prompt_parts[0] == "open" {
                match ineedspace::turn::open_thread(&store, &agent, &prompt_parts[1]) {
                    Ok(msg) => println!("{msg}"),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                }
                return;
            }
            // chat clear [--agent X]: new chat, archive history.
            if prompt_parts.len() == 1 && prompt_parts[0] == "clear" {
                match ineedspace::turn::clear_context(&store, &agent) {
                    Ok(msg) => println!("{msg}"),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                }
                return;
            }
            let prompt = prompt_parts.join(" ");
            println!("[{} via {} / {}]", agent.name, agent.harness, agent.model);
            let control = TurnControl::new();
            control.set_permission_surface(ineedspace::turn::PermissionSurface::Terminal);
            let mut on_event = |ev: AgentEvent| match ev {
                AgentEvent::Text(t) => print!("{t}"),
                AgentEvent::Reasoning(t) => eprintln!("[reasoning] {t}"),
                AgentEvent::Tool(t) => eprintln!("[tool] {t}"),
                AgentEvent::Plan(entries) => {
                    for (text, status) in entries {
                        eprintln!("[todo:{status}] {text}");
                    }
                }
                AgentEvent::TakeoverRequest(reason) => {
                    eprintln!("[takeover] agent asks a person to take the tab: {reason} (open the GUI to handle it)");
                }
            };
            match run_turn(&store, &agent, &prompt, &control, &mut on_event) {
                Ok(text) => {
                    if !text.ends_with('\n') {
                        println!();
                    }
                }
                Err(e) => {
                    eprintln!("\n{e}");
                    std::process::exit(1);
                }
            }
        }
        "mail" => {
            // mail send <from> <to> <text...> | mail inbox <agent> | mail compact
            match args.get(1).map(|s| s.as_str()) {
                Some("send") => {
                    let from = args.get(2).map(|s| s.as_str()).unwrap_or("owner");
                    let to = args.get(3).map(|s| s.as_str()).unwrap_or("");
                    let text = args[4.min(args.len())..].join(" ");
                    if to.trim().is_empty() || text.trim().is_empty() {
                        eprintln!("Use: ineedspace mail send <from> <to> <text...>");
                        std::process::exit(2);
                    }
                    let from_id = resolve_sender_or_exit(&store, from);
                    let to_agent = resolve_agent_or_exit(&store, to);
                    match mailbox::deliver(&store, &from_id, &to_agent.id, &text) {
                        Ok(ev) => println!("delivered #{} to {} ({})", ev.id, to_agent.name, to_agent.id),
                        Err(e) => { eprintln!("Could not deliver: {e}"); std::process::exit(1); }
                    }
                }
                Some("compact") => {
                    if args.len() > 2 {
                        eprintln!("Use: ineedspace mail compact");
                        std::process::exit(2);
                    }
                    match mailbox::compact(&store) {
                        Ok(r) => println!(
                            "event log compacted: {} -> {} events ({} dropped), {} -> {} bytes; unread mail kept",
                            r.events_before, r.events_after, r.dropped,
                            r.bytes_before, r.bytes_after),
                        Err(e) => { eprintln!("Could not compact the event log: {e}"); std::process::exit(1); }
                    }
                }
                Some("inbox") | None => {
                    let agent = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    if agent.trim().is_empty() || args.len() > 3 {
                        eprintln!("Use: ineedspace mail inbox <agent>");
                        std::process::exit(2);
                    }
                    let agent = resolve_agent_or_exit(&store, agent);
                    let inbox = match mailbox::inbox_checked(&store, &agent.id) {
                        Ok(v) => v,
                        Err(e) => { eprintln!("Event log damaged: {e}"); std::process::exit(1); }
                    };
                    for ev in inbox {
                        println!("#{} from {}: {}", ev.id, ev.from, ev.text);
                    }
                }
                Some(other) => unknown_sub("mail", other, "mail send <from> <to> <text...>, mail inbox <agent>, mail compact"),
            }
        }
        "channel" => {
            // channel post <from> <channel> <text...> | channel read <channel>
            match args.get(1).map(|s| s.as_str()) {
                Some("post") => {
                    let from = args.get(2).map(|s| s.as_str()).unwrap_or("owner");
                    let ch = args.get(3).map(|s| s.as_str()).unwrap_or("hunt");
                    let text = args[4.min(args.len())..].join(" ");
                    let from_id = resolve_sender_or_exit(&store, from);
                    match mailbox::channel_post_waking(&store, &from_id, ch, &text) {
                        Ok((_, waking)) => println!("posted to #{ch}; waking {} agent(s)", waking.len()),
                        Err(e) => { eprintln!("Could not post: {e}"); std::process::exit(1); }
                    }
                }
                Some("read") | None => {
                    let ch = args.get(2).map(|s| s.as_str()).unwrap_or("hunt");
                    let posts = match mailbox::channel_read_checked(&store, ch) {
                        Ok(v) => v,
                        Err(e) => { eprintln!("Event log damaged: {e}"); std::process::exit(1); }
                    };
                    for ev in posts {
                        println!("{}: {}", ev.from, ev.text);
                    }
                }
                Some(other) => unknown_sub("channel", other, "channel post <from> <channel> <text...>, channel read <channel>"),
            }
        }
        "routine" => {
            // routine add <agent> <every_minutes> <text...> | routine list
            match args.get(1).map(|s| s.as_str()) {
                Some("add") => {
                    let agent = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let every: u64 = match args.get(3) {
                        Some(v) => match v.parse::<u64>() { Ok(n) if n>0 => n, _ => { eprintln!("Routine interval must be minutes > 0"); std::process::exit(2); } },
                        None => 60,
                    };
                    let text = args[4.min(args.len())..].join(" ");
                    let agent = resolve_agent_or_exit(&store, agent);
                    match mailbox::routine_create(&store, &agent.id, &text, every) {
                        Ok(ev) => println!("routine #{} every {every}m for {} ({})", ev.id, agent.name, agent.id),
                        Err(e) => { eprintln!("Could not create routine: {e}"); std::process::exit(1); }
                    }
                }
                Some("delete") => {
                    let id: u128 = match args.get(2).and_then(|v| v.parse().ok()) {
                        Some(n) => n,
                        None => { eprintln!("routine delete needs a routine id number"); std::process::exit(2); }
                    };
                    match mailbox::routine_delete(&store, id) {
                        Ok(()) => println!("routine #{id} deleted"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("list") | None => {
                    let routines = match mailbox::routines_checked(&store) {
                        Ok(v) => v,
                        Err(e) => { eprintln!("Event log damaged: {e}"); std::process::exit(1); }
                    };
                    for r in routines {
                        println!("#{} {} every {}m: {}", r.id, r.to, r.every_minutes, r.text);
                    }
                }
                Some(other) => unknown_sub("routine", other, "routine add <agent> <every_minutes> <text...>, routine list"),
            }
        }
        "workflow" => {
            // workflow add <name> <agent:prompt>... | workflow list | workflow run <name>
            match args.get(1).map(|s| s.as_str()) {
                Some("add") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let mut steps: Vec<mailbox::WorkflowStep> = Vec::new();
                    for l in &args[3.min(args.len())..] {
                        match l.split_once(':') {
                            Some((a, t)) if !a.trim().is_empty() && !t.trim().is_empty() => {
                                // Canonical id at create time: a typo
                                // or duplicate name fails now, not at
                                // run time on the wrong agent.
                                let agent = resolve_agent_or_exit(&store, a);
                                steps.push(mailbox::WorkflowStep { agent: agent.id, prompt: t.trim().into() });
                            }
                            _ => { eprintln!("Workflow step must be agent:prompt, got '{l}'"); std::process::exit(2); }
                        }
                    }
                    match mailbox::workflow_create(&store, name, steps) {
                        Ok(_) => println!("workflow {name} created"),
                        Err(e) => { eprintln!("Could not create workflow: {e}"); std::process::exit(1); }
                    }
                }
                Some("delete") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    match mailbox::workflow_delete(&store, name) {
                        Ok(()) => println!("workflow {name} deleted"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("run") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let control = TurnControl::new();
                    let mut runner = |agent_id: &str, text: &str| -> Result<String, String> {
                        let agent = store.resolve_agent(agent_id)?;
                        let mut sink = |_ev: AgentEvent| {};
                        run_turn_background(&store, &agent, text, &control, &mut sink)
                    };
                    match mailbox::workflow_run(&store, name, &mut runner) {
                        Ok(out) => {
                            let mut any_failed = false;
                            for (step, res) in out {
                                if res.is_err() { any_failed = true; }
                                println!("[{}] {}", step.agent, res.unwrap_or_else(|e| format!("failed: {e}")));
                            }
                            if any_failed { std::process::exit(1); }
                        },
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("list") | None => {
                    let workflows = match mailbox::workflows_checked(&store) {
                        Ok(v) => v,
                        Err(e) => { eprintln!("Event log damaged: {e}"); std::process::exit(1); }
                    };
                    for wf in workflows {
                        println!("{} ({} steps)", wf.name, wf.steps.len());
                        for (i, st) in wf.steps.iter().enumerate() {
                            println!("  {}. {}: {}", i + 1, st.agent, st.prompt);
                        }
                    }
                }
                Some(other) => unknown_sub("workflow", other, "workflow add <name> <agent:prompt>..., workflow list, workflow run <name>"),
            }
        }
        "background" => {
            // background [--once]: routines + mailbox wake with
            // no GUI window (regression). Default keeps polling
            // every 5 s until Ctrl-C; --once runs one pass.
            let once = match args.get(1).map(|s| s.as_str()) {
                None => false,
                Some("--once") => true,
                Some(other) => {
                    eprintln!("Unknown background option '{other}'. Use: ineedspace background [--once]");
                    std::process::exit(2);
                }
            };
            if args.len() > 2 {
                eprintln!("Too many arguments. Use: ineedspace background [--once]");
                std::process::exit(2);
            }
            // One watcher per data folder: claims are atomic
            // anyway, but two pollers just burn turns racing.
            if ineedspace::store::FileLock::is_locked(&store.root.join("background.lock")) {
                eprintln!("Another ineedspace background/serve watcher already holds this data folder; not starting a second one.");
                std::process::exit(1);
            }
            let _watch_lock = match ineedspace::store::FileLock::acquire(
                &store.root.join("background.lock")) {
                Ok(l) => l,
                Err(_) => {
                    eprintln!("Another ineedspace background/serve watcher already holds this data folder; not starting a second one.");
                    std::process::exit(1);
                }
            };
            let control = TurnControl::new();
            if !once {
                println!("ineedspace background: routines + mailbox wake every 5 s, no GUI needed. Ctrl-C stops.");
            }
            loop {
                for note in ineedspace::turn::background_pass(&store, &control) {
                    println!("[background] {note}");
                }
                if once { break; }
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
        "serve" => {
            let port: u16 = match args.get(1) {
                Some(v) => match v.parse::<u16>() { Ok(p) if p > 0 => p, _ => { eprintln!("Port must be a number 1-65535"); std::process::exit(2); } },
                None => 18787,
            };
            match Store::open(&store.root).map_err(|e| e.to_string()).and_then(|st| team::serve(st, port)) {
                Ok((actual, handle)) => {
                    println!("ineedspace API on http://127.0.0.1:{actual} (localhost only)");
                    // Wake without GUI (regression): serve also polls
                    // routines + mailbox as background turns.
                    {
                        let root = store.root.clone();
                        std::thread::spawn(move || {
                            // One watcher per data folder, but
                            // retry forever (regression): if the
                            // background CLI held the lock at
                            // serve start, the old one-shot
                            // acquire killed this thread and
                            // routines/mail stranded silently
                            // until serve restarted.
                            let mut announced_wait = false;
                            let _lock = loop {
                                match ineedspace::store::FileLock::try_acquire(
                                    &root.join("background.lock")) {
                                    Ok(lock) => {
                                        if announced_wait {
                                            println!("[background] watcher lock acquired; routines + mailbox polling");
                                        }
                                        break lock;
                                    }
                                    Err(e) => {
                                        if !announced_wait {
                                            println!("[background] another watcher holds this data folder ({e}); will take over when it stops");
                                            announced_wait = true;
                                        }
                                        std::thread::sleep(
                                            std::time::Duration::from_secs(5));
                                    }
                                }
                            };
                            let control = TurnControl::new();
                            let mut last_open_err = String::new();
                            loop {
                                match Store::open(&root) {
                                    Ok(st) => {
                                        last_open_err.clear();
                                        // A panicking pass must not
                                        // kill the watcher silently.
                                        let notes = std::panic::catch_unwind(
                                            std::panic::AssertUnwindSafe(|| {
                                                ineedspace::turn::background_pass(&st, &control)
                                            }));
                                        match notes {
                                            Ok(notes) => for note in notes {
                                                println!("[background] {note}");
                                            },
                                            Err(_) => eprintln!(
                                                "[background] pass panicked; watcher continues"),
                                        }
                                    }
                                    Err(e) => {
                                        let msg = e.to_string();
                                        if msg != last_open_err {
                                            eprintln!("[background] data folder unavailable: {msg}");
                                            last_open_err = msg;
                                        }
                                    }
                                }
                                std::thread::sleep(std::time::Duration::from_secs(5));
                            }
                        });
                    }
                    println!("token file: {}", team::token_path(&store).display());
                    if handle.join().is_err() {
                        eprintln!("API server stopped unexpectedly");
                        std::process::exit(1);
                    }
                }
                Err(e) => { eprintln!("{e}"); std::process::exit(1); }
            }
        }
        "plugins" => {
            // plugins call <name> <tool> [json-args] | plugins list
            match args.get(1).map(|s| s.as_str()) {
                None | Some("list") | Some("call")
                | Some("enable") | Some("disable") => {}
                Some(other) => unknown_sub("plugins", other, "plugins list, plugins call <name> <tool> [json-args], plugins enable|disable <agent> <plugin>"),
            }
            if matches!(args.get(1).map(|s| s.as_str()), Some("enable") | Some("disable")) {
                // Per-agent opt-in (regression) bound to the
                // manifest hash (regression): enabling is the
                // consent that hands this exact manifest (and
                // its env secrets) to that one agent's turns.
                // mutate_agent applies it to the fresh record,
                // so a concurrent settings save cannot undo it.
                let enable = args[1] == "enable";
                let agent = resolve_agent_or_exit(&store, &args[2]);
                let plugin = args[3].trim().to_string();
                if enable {
                    let (ok, _) = team::plugins(&store);
                    let Some(pl) = ok.iter()
                        .find(|pl| pl.name.eq_ignore_ascii_case(&plugin)) else {
                        eprintln!("No installed plugin '{plugin}'. Run: ineedspace plugins list");
                        std::process::exit(1);
                    };
                    let (name, hash) = (pl.name.clone(), team::manifest_hash(pl));
                    // Consent surface: exactly what will run
                    // and which secrets it gets, before binding.
                    println!("runs: {} {}", pl.command, pl.args.join(" "));
                    if !pl.needs_env.trim().is_empty() {
                        println!("env it receives: {}", pl.needs_env);
                    }
                    if extras::plugin_pinned_version(&pl.command, &pl.args).is_none()
                        && matches!(pl.command.as_str(), "npx" | "uvx") {
                        println!("warning: unpinned, first run fetches the latest package; pin it: ineedspace catalog pin {} <version>", pl.name);
                    }
                    match store.mutate_agent(&agent.id, |a| {
                        a.set_plugin_consent(&name, &hash);
                    }) {
                        Ok(a) => println!("Plugin {} enabled for {} (consent bound to the current manifest; editing it needs a re-enable).", pl.name, a.name),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                } else {
                    match store.mutate_agent(&agent.id, |a| a.clear_plugin(&plugin)) {
                        Ok(a) => println!("Plugin {plugin} disabled for {}.", a.name),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                return;
            }
            if args.get(1).map(|s| s.as_str()) == Some("call") {
                let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                let tool = args.get(3).map(|s| s.as_str()).unwrap_or("");
                let a: serde_json::Value = match args.get(4) {
                    Some(v) => match serde_json::from_str(v) {
                        Ok(a) => a,
                        Err(e) => { eprintln!("Plugin args must be valid JSON: {e}"); std::process::exit(2); }
                    },
                    None => serde_json::json!({}),
                };
                // Owner-explicit call needs no agent consent,
                // but never run a manifest blind.
                if let Some(pl) = team::plugins(&store).0.iter()
                    .find(|p| p.name.eq_ignore_ascii_case(name)) {
                    eprintln!("runs: {} {}{}", pl.command, pl.args.join(" "),
                        if pl.needs_env.trim().is_empty() { String::new() }
                        else { format!(" (env: {})", pl.needs_env) });
                }
                match team::plugin_call_named(&store, name, tool, a) {
                    Ok(out) => println!("{out}"),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                }
                return;
            }
            let (ok, bad) = team::plugins(&store);
            for pl in ok {
                let pin = extras::plugin_pinned_version(&pl.command, &pl.args)
                    .map(|v| format!("pinned {v}"))
                    .unwrap_or_else(|| "unpinned (latest)".into());
                let hash = team::manifest_hash(&pl);
                let agents = store.agents();
                let enabled_for: Vec<String> = agents.iter()
                    .filter(|a| a.plugin_consented(&pl.name, &hash))
                    .map(|a| a.name.clone()).collect();
                // Ticked once but the manifest moved (or the
                // tick predates hash binding): not enabled,
                // named so the owner re-ticks deliberately.
                let stale_for: Vec<String> = agents.iter()
                    .filter(|a| a.plugin_enabled(&pl.name)
                        && !a.plugin_consented(&pl.name, &hash))
                    .map(|a| {
                        let legacy = a.plugin_entry(&pl.name)
                            .map(|e| ineedspace::store::plugin_entry_parts(e).1.is_none())
                            .unwrap_or(false);
                        if legacy { format!("{} (pre-consent-binding)", a.name) }
                        else { a.name.clone() }
                    }).collect();
                let extras_line = [
                    (!pl.needs_env.trim().is_empty())
                        .then(|| format!("env: {}", pl.needs_env)),
                    (!pl.tool.is_empty()).then(|| format!("tool: {}", pl.tool)),
                    (!pl.keywords.is_empty())
                        .then(|| format!("keywords: {}", pl.keywords.join(","))),
                ].into_iter().flatten().collect::<Vec<_>>().join("  ");
                println!("{}  {} {}  [{}]  {}{}  enabled for: {}{}", pl.name, pl.command, pl.args.join(" "), pin, pl.description,
                    if extras_line.is_empty() { String::new() } else { format!("  {extras_line}") },
                    if enabled_for.is_empty() { "no agent (opt-in in Settings > Plugins)".into() }
                    else { enabled_for.join(", ") },
                    if stale_for.is_empty() { String::new() }
                    else { format!("  needs re-enable (manifest changed) for: {}", stale_for.join(", ")) });
            }
            let had_bad = !bad.is_empty();
            for b in bad { eprintln!("bad manifest: {b}"); }
            if team::plugins(&store).0.is_empty() {
                println!("No plugins yet. Drop MCP manifest JSON files into {}", store.root.join("plugins").display());
            }
            if had_bad { std::process::exit(1); }
        }
        "outbox" => {
            // outbox queue <adapter> <to> <text...> | outbox list
            match args.get(1).map(|s| s.as_str()) {
                Some("send") => {
                    // --force is the person's override of the
                    // backoff window (regression); plain send
                    // skips items not yet due.
                    let force = args.get(2).map(|a| a == "--force").unwrap_or(false);
                    let items = if force { team::outbox_send_force(&store) }
                        else { team::outbox_send(&store) };
                    let mut any_failed = false;
                    for i in &items {
                        if i.status.starts_with("failed") || i.status.starts_with("dead") { any_failed = true; }
                        println!("[{}] [{}] {} -> {}: {}{}", i.id, i.status, i.adapter, i.to, i.text,
                            outbox_retry_note(i));
                    }
                    if any_failed { std::process::exit(1); }
                }
                Some("queue") => {
                    let adapter = args.get(2).map(|s| s.as_str()).unwrap_or("webhook");
                    let to = args.get(3).map(|s| s.as_str()).unwrap_or("");
                    let text = args[4.min(args.len())..].join(" ");
                    match team::outbox_queue(&store, adapter, to, &text) {
                        Ok(item) => println!("queued {} for {adapter}; adapter ready: {}", item.id, team::adapter_ready(adapter)),
                        Err(e) => { eprintln!("Could not queue: {e}"); std::process::exit(1); }
                    }
                }
                Some("retry") => {
                    let id = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    match team::outbox_retry(&store, id) {
                        Ok(item) => println!("requeued {} ({} -> {}); run outbox send", item.id, item.adapter, item.to),
                        Err(e) => { eprintln!("Could not retry: {e}"); std::process::exit(1); }
                    }
                }
                Some("list") | None => {
                    let (items, raw) = match team::outbox_list_checked(&store) {
                        Ok(pair) => pair,
                        Err(e) => {
                            eprintln!("outbox could not be read ({e}); queue left untouched");
                            std::process::exit(1);
                        }
                    };
                    for i in &items {
                        let id = if i.id.is_empty() { "no-id-yet" } else { &i.id };
                        println!("[{id}] [{}] {} -> {}: {}{}", i.status, i.adapter, i.to, i.text,
                            outbox_retry_note(&i));
                    }
                    // Damaged lines are preserved by rewrites;
                    // show them (capped) instead of pretending
                    // the queue is clean (regression).

                    for line in &raw {
                        let shown: String = line.chars().take(200).collect();
                        eprintln!("[damaged] {shown}");
                    }
                    if !raw.is_empty() { std::process::exit(1); }
                }
                Some(other) => unknown_sub("outbox", other, "outbox queue <adapter> <to> <text...>, outbox list, outbox send [--force], outbox retry <id>"),
            }
        }
        "voice" => {
            // voice doctor | voice transcribe <audio> | voice speak <text...>
            match args.get(1).map(|s| s.as_str()) {
                Some("doctor") => println!("{}", extras::driver_status()),
                Some("record") => {
                    let secs: u32 = match args.get(2) {
                        Some(v) => match v.parse::<u32>() { Ok(n) if (1..=120).contains(&n) => n,
                            _ => { eprintln!("voice record seconds must be 1-120"); std::process::exit(2); } },
                        None => 5,
                    };
                    let cmd = std::env::var("INEEDSPACE_MIC_CMD").ok();
                    match extras::voice_record(&store, secs, cmd.as_deref()) {
                        Ok((path, info, kept)) => {
                            println!("recorded {} ({} Hz, {} ms speech kept)", path.display(), info.sample_rate, kept);
                            match team::transcribe(&path) {
                                Ok(t) if !t.is_empty() => println!("transcript: {t}"),
                                Ok(_) => println!("transcript empty; set INEEDSPACE_STT_CMD for speech-to-text"),
                                Err(e) => println!("{e}"),
                            }
                        }
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("transcribe") => {
                    let path = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    match team::transcribe(std::path::Path::new(path)) {
                        Ok(t) => println!("{t}"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("speak") => {
                    let text = args[2.min(args.len())..].join(" ");
                    match team::speak(&text) {
                        Ok(_) => println!("spoken"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some(other) => unknown_sub("voice", other, "voice doctor, voice record [secs], voice transcribe <audio>, voice speak <text...>"),
                None => unknown_sub("voice", "", "voice doctor, voice record [secs], voice transcribe <audio>, voice speak <text...>"),
            }
        }
        "crm" => {
            // crm add <name> [email] [plan] | crm pay <name> <cents> [note] | crm note <name> <text> | crm list
            match args.get(1).map(|s| s.as_str()) {
                Some("add") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    match extras::crm_add_customer(&store, name,
                        args.get(3).map(|s| s.as_str()).unwrap_or(""),
                        args.get(4).map(|s| s.as_str()).unwrap_or("")) {
                        Ok(_) => println!("customer {name} added"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("pay") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let cents: i64 = match args.get(3).and_then(|v| v.parse::<i64>().ok()) {
                        Some(n) => n,
                        None => { eprintln!("crm pay needs cents as a number, e.g. crm pay Name 1500"); std::process::exit(2); }
                    };
                    let note = args[4.min(args.len())..].join(" ");
                    match extras::crm_record_payment(&store, name, cents, &note) {
                        Ok(_) => println!("payment {cents} cents recorded for {name}"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("note") => {
                    let name = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let note = args[3.min(args.len())..].join(" ");
                    match extras::crm_activity(&store, name, &note) {
                        Ok(_) => println!("activity noted for {name}"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("list") | None => for (name, email, plan, paid) in extras::crm_customers(&store) {
                    println!("{name}  {email}  plan={plan}  paid={paid} cents");
                },
                Some(other) => unknown_sub("crm", other, "crm add <name> [email] [plan], crm pay <name> <cents> [note], crm note <name> <text>, crm list"),
            }
        }
        "catalog" => {
            // catalog list [query] | catalog install <slug>
            match args.get(1).map(|s| s.as_str()) {
                Some("install") => {
                    let slug = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    match extras::catalog_install(&store, slug) {
                        Ok(p) => {
                            println!("installed manifest {}", p.display());
                            if let Some(e) = extras::catalog().into_iter().find(|e| e.slug == slug) {
                                if !e.needs_env.is_empty() {
                                    println!("set {} yourself before use; the app never stores it", e.needs_env);
                                }
                            }
                            if let Some(e) = extras::catalog().into_iter().find(|e| e.slug == slug) {
                                if e.verified { println!("package verified on its registry 2027-01-01"); }
                                else { println!("UNVERIFIED; first run will likely fail"); }
                            }
                            println!("version unpinned (latest at first run); pin it: ineedspace catalog pin {slug} <version>");
                            println!("installed is not enabled: tick it per agent in Settings > Plugins, or: ineedspace plugins enable <agent> {slug}");
                        }
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("list") | Some("search") | None => {
                    // All words are the query: `catalog list google
                    // drive` used to search only "google".
                    let q = args[2.min(args.len())..].join(" ");
                    for e in extras::catalog_search(&q) {
                        println!("{:<12} {:<9} {:<10} {}", e.slug, e.category, if e.verified {"verified"} else {"unverified"}, e.description);
                    }
                }
                Some("pin") => {
                    let slug = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let version = args.get(3).map(|s| s.as_str()).unwrap_or("");
                    match extras::catalog_pin(&store, slug, version) {
                        Ok((p, carried)) => {
                            println!("pinned {slug} to {version} in {}", p.display());
                            if carried.is_empty() {
                                println!("no agent consent carried over; enable per agent (Settings > Plugins, or: ineedspace plugins enable <agent> {slug})");
                            } else {
                                println!("consent carried to the pinned manifest for: {}", carried.join(", "));
                            }
                        }
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some(other) => unknown_sub("catalog", other, "catalog list [query], catalog install <slug>, catalog pin <slug> <version>"),
            }
        }
        "capture" => {
            let cmd = std::env::var("INEEDSPACE_CAPTURE_CMD").ok();
            match extras::capture_screen(&store, cmd.as_deref()) {
                Ok((path, w, h)) => println!("captured {} {w}x{h}", path.display()),
                Err(e) => { eprintln!("{e}"); std::process::exit(1); }
            }
        }
        "cua" => {
            // cua screenshot | cua click <x> <y> --yes | cua type <text> --yes | cua key <key> --yes
            let confirmed = args.last().map(|a| a == "--yes").unwrap_or(false);
            let coord = |i: usize| -> i32 {
                match args.get(i).and_then(|v| v.parse::<i32>().ok()) {
                    Some(n) if n >= 0 => n,
                    _ => { eprintln!("cua click needs numeric x y, e.g. cua click 100 200 --yes"); std::process::exit(2); }
                }
            };
            let action = match args.get(1).map(|s| s.as_str()) {
                Some("click") => extras::CuaAction::Click { x: coord(2), y: coord(3) },
                Some("type") => extras::CuaAction::Type {
                    text: {
                        let parts = &args[2.min(args.len())..];
                        let parts = if confirmed && !parts.is_empty() { &parts[..parts.len()-1] } else { parts };
                        parts.join(" ")
                    },
                },
                Some("key") => extras::CuaAction::Key { key: args.get(2).cloned().unwrap_or_default() },
                Some("screenshot") | None => extras::CuaAction::Screenshot,
                Some(other) => unknown_sub("cua", other, "cua screenshot, cua click <x> <y> --yes, cua type <text> --yes, cua key <key> --yes"),
            };
            match extras::cua_run(&store, &action, confirmed) {
                Ok(out) => println!("{out}"),
                Err(e) => { eprintln!("{e}"); std::process::exit(1); }
            }
        }
        "remote" => {
            // remote pair | redeem <code> | stream start|stop|status
            match args.get(1).map(|s| s.as_str()) {
                Some("stream") => match args.get(2).map(|s| s.as_str()) {
                    Some("start") => match extras::remote_stream_start(&store) {
                        Ok(()) => println!("remote streaming live"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    },
                    Some("stop") => match extras::remote_stream_stop(&store) {
                        Ok(()) => println!("remote streaming stopped"),
                        Err(e) => { eprintln!("remote stop incomplete: {e}"); std::process::exit(1); }
                    }
                    Some("status") | None => println!("remote streaming {}", if extras::remote_stream_live(&store) { "live" } else { "off" }),
                    Some(other) => unknown_sub("remote stream", other, "remote stream start, remote stream stop, remote stream status"),
                },
                Some("redeem") => {
                    let code = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    if let Some(token) = extras::remote_pair_redeem_scoped(&store, code) {
                        println!("paired");
                        println!("scoped session token (frames/input only, 30 min): {token}");
                        println!("viewer: ineedspace serve, then http://127.0.0.1:18787/remote/viewer");
                    } else {
                        eprintln!("pairing code wrong, expired, or already used");
                        std::process::exit(1);
                    }
                }
                Some("pending") => {
                    let pending = extras::remote_pending_inputs(&store);
                    if pending.is_empty() { println!("no remote input waiting"); }
                    for p in pending {
                        println!("{} {} {} (owner: remote approve {} | remote reject {})", p.id, p.label, p.preview, p.id, p.id);
                    }
                }
                Some("approve") | Some("reject") => {
                    let approve = args.get(1).map(|s| s.as_str()) == Some("approve");
                    let id = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    if id.is_empty() {
                        eprintln!("remote {} needs an id from: remote pending", if approve {"approve"} else {"reject"});
                        std::process::exit(2);
                    }
                    match extras::remote_input_decide(&store, id, approve) {
                        Ok(out) => println!("{out}"),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("capture") => match extras::remote_capture_frame(&store) {
                    Ok(f) => println!("frame {} pushed ({} bytes base64)", f.seq, f.data.len()),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                },
                Some("frames") => {
                    let after: u64 = match args.get(2) {
                        Some(v) => match v.parse() { Ok(n) => n, Err(_) => { eprintln!("remote frames needs a numeric after-seq"); std::process::exit(2); } },
                        None => 0,
                    };
                    for f in extras::remote_frames_since(&store, after) {
                        println!("frame {} {} {} bytes", f.seq, f.kind, f.data.len());
                    }
                    println!("viewer: ineedspace serve, then http://127.0.0.1:18787/remote/viewer");
                }
                Some("pair") | None => match extras::remote_pair_create(&store) {
                    Ok(p) => println!("pairing code {} (one-time, 10 minutes)", p.code),
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                },
                Some(other) => unknown_sub("remote", other, "remote pair, remote redeem <code>, remote stream start|stop|status, remote capture, remote frames [after], remote pending, remote approve <id>, remote reject <id>"),
            }
        }
        "usage" => {
            let text = std::fs::read_to_string(store.root.join("usage.jsonl")).unwrap_or_default();
            let mut turns = 0u64; let mut ok = 0u64; let mut ms = 0u64;
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    turns += 1;
                    if v["ok"].as_bool().unwrap_or(false) { ok += 1; }
                    ms += v["duration_ms"].as_u64().unwrap_or(0);
                    println!("{} {} {}ms ok={}", v["agent"].as_str().unwrap_or("?"),
                        v["harness"].as_str().unwrap_or("?"),
                        v["duration_ms"].as_u64().unwrap_or(0), v["ok"]);
                }
            }
            println!("{turns} turns, {ok} ok, {}s total", ms / 1000);
        }
        "custom-harness" => {
            // custom-harness add <label> <command...> | custom-harness list
            match args.get(1).map(|s| s.as_str()) {
                Some("add") => {
                    let label = args.get(2).map(|s| s.as_str()).unwrap_or("");
                    let cmdline = args[3.min(args.len())..].join(" ");
                    match harness::add_custom_harness(&store.root, label, &cmdline) {
                        Ok(h) => println!("custom harness {} ({}) added: {} {}", h.label, h.id, h.command, h.args.join(" ")),
                        Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                    }
                }
                Some("list") | None => match harness::custom_harnesses_checked(&store.root) {
                    Ok(list) => for h in list {
                        println!("{}  {}  {} {}", h.id, h.label, h.command, h.args.join(" "));
                    },
                    Err(e) => { eprintln!("{e}"); std::process::exit(1); }
                },
                Some(other) => unknown_sub("custom-harness", other, "custom-harness add <label> <command...>, custom-harness list"),
            }
        }
        "skills" => {
            // skills list [--agent <id-or-name>]
            // Without --agent: global skills. With: that agent's
            // effective set (its own skills shadow globals).
            match args.get(1).map(|s| s.as_str()) {
                Some("list") | None => {
                    let mut selector: Option<String> = None;
                    let mut rest = args[2.min(args.len())..].iter();
                    while let Some(a) = rest.next() {
                        if a == "--agent" {
                            match rest.next() {
                                Some(v) if selector.is_none() && !v.trim().is_empty() =>
                                    selector = Some(v.clone()),
                                _ => { eprintln!("Use: ineedspace skills list [--agent <id-or-name>]"); std::process::exit(2); }
                            }
                        } else if let Some(v) = a.strip_prefix("--agent=") {
                            if selector.is_some() || v.trim().is_empty() {
                                eprintln!("Use: ineedspace skills list [--agent <id-or-name>]");
                                std::process::exit(2);
                            }
                            selector = Some(v.to_string());
                        } else {
                            eprintln!("Use: ineedspace skills list [--agent <id-or-name>]");
                            std::process::exit(2);
                        }
                    }
                    let agent_dir = match &selector {
                        Some(sel) => Some(store.agent_dir(
                            &resolve_agent_or_exit(&store, sel).id)),
                        None => None,
                    };
                    for (name, scope) in skills::list_skills(&store.root, agent_dir.as_deref()) {
                        println!("{name}  ({})", scope.label());
                    }
                    match &agent_dir {
                        Some(dir) => println!("Add a skill for this agent only: {}/<name>/SKILL.md",
                            dir.join("skills").display()),
                        None => println!("Add a skill for every agent: {}/<name>/SKILL.md",
                            store.root.join("skills").display()),
                    }
                }
                Some(other) => unknown_sub("skills", other, "skills list [--agent <id-or-name>]"),
            }
        }
        "mock-acp" => mock_acp(),
        "gui" => {
            #[cfg(feature = "gui")]
            {
                if let Err(e) = gui::run_gui(store) {
                    fatal_dialog(&e);
                    std::process::exit(1);
                }
            }
            #[cfg(not(feature = "gui"))]
            {
                eprintln!("This build has no GUI. Rebuild with default features, or use: ineedspace chat");
                std::process::exit(1);
            }
        }
        other => {
            eprintln!("Unknown command '{other}'. Use: gui, doctor, harness, agents, create, chat, mail, channel, routine, workflow, serve, plugins, catalog, outbox, voice, capture, crm, cua, remote, usage, skills, custom-harness");
            std::process::exit(2);
        }
    }
}

fn doctor(store: &Store) -> bool {
    println!("ineedspace doctor");
    println!("data: {}", store.root.display());
    let mut healthy = true;
    match store.agents_checked() {
        Ok(a) => println!("agents: {}", a.len()),
        Err(e) => { println!("PROBLEM roster: {e}"); healthy = false; }
    }
    if let Err(e) = harness::custom_harnesses_checked(&store.root) {
        println!("PROBLEM {e}");
        healthy = false;
    }
    for h in harness::custom_harnesses(&store.root) {
        match harness::resolve(&h.command) {
            Some(p) => println!("ok   {:<14} {}", h.id, p.display()),
            None => println!("miss {:<14} command '{}' not found", h.id, h.command),
        }
    }
    let mut first_problem: Option<String> = None;
    for s in harness::statuses() {
        match &s.resolved {
            Some(p) => println!("ok   {:<14} {}", s.def.id, p.display()),
            None => {
                println!("miss {:<14} {}", s.def.id, s.def.install_hint);
                if s.def.id == "embedded" && first_problem.is_none() {
                    first_problem = Some(format!(
                        "The embedded core is missing, so free models cannot run yet.\nfix: {}\nthen run: ineedspace doctor",
                        s.def.install_hint
                    ));
                }
            }
        }
    }
    match ineedspace::browser::find_chromium() {
        Some(p) => println!("ok   browser        {}", p.display()),
        None => println!("miss browser        install Chrome or Chromium for the browser pane"),
    }
    if let Some(p) = first_problem {
        println!("\n{p}");
        healthy = false;
    } else {
        println!("\nEmbedded core ready. Next: ineedspace gui");
    }
    healthy
}

/// Mock model tool call: spawn the ineedspace-browser MCP
/// server from session/new's mcpServers, initialize, list
/// tools, call browser_text with the URL, then again without
/// (same session/tab). Returns a short proof string.
fn mock_browser_mcp(servers: &[serde_json::Value], url: &str) -> String {
    use std::process::{Command, Stdio};
    let Some(srv) = servers.iter().find(|s|
        s.get("name").and_then(|v| v.as_str()) == Some("ineedspace-browser"))
    else { return "missing-server".into() };
    let command = srv.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let args: Vec<String> = srv.get("args").and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let mut cmd = Command::new(command);
    ineedspace::harness::clean_env(&mut cmd);
    cmd.args(&args);
    if let Some(env) = srv.get("env").and_then(|v| v.as_array()) {
        for e in env {
            if let (Some(k), Some(v)) = (
                e.get("name").and_then(|x| x.as_str()),
                e.get("value").and_then(|x| x.as_str())) {
                cmd.env(k, v);
            }
        }
    }
    let mut child = match ineedspace::child::no_window(&mut cmd)
        .stdin(Stdio::piped()).stdout(Stdio::piped())
        .stderr(Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => return format!("spawn-failed:{e}"),
    };
    let mut cin = child.stdin.take().unwrap();
    let mut cout = std::io::BufReader::new(child.stdout.take().unwrap());
    let rpc = |cin: &mut std::process::ChildStdin,
                   cout: &mut std::io::BufReader<std::process::ChildStdout>,
                   msg: serde_json::Value| -> serde_json::Value {
        let _ = writeln!(cin, "{msg}");
        let _ = cin.flush();
        if msg.get("id").is_none() { return serde_json::Value::Null; }
        let mut line = String::new();
        let _ = cout.read_line(&mut line);
        serde_json::from_str(&line).unwrap_or_default()
    };
    let init = rpc(&mut cin, &mut cout, serde_json::json!({
        "jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2024-11-05","capabilities":{},
                  "clientInfo":{"name":"mock","version":"0"}}}));
    rpc(&mut cin, &mut cout, serde_json::json!({
        "jsonrpc":"2.0","method":"notifications/initialized"}));
    let list = rpc(&mut cin, &mut cout, serde_json::json!({
        "jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let tools = list.pointer("/result/tools").and_then(|v| v.as_array())
        .map(|a| a.len()).unwrap_or(0);
    let call = |cin: &mut std::process::ChildStdin,
                cout: &mut std::io::BufReader<std::process::ChildStdout>,
                id: u64, arguments: serde_json::Value| {
        rpc(cin, cout, serde_json::json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"browser_text","arguments":arguments}}))
    };
    let first = call(&mut cin, &mut cout, 3,
                     serde_json::json!({"url": url}));
    let second = call(&mut cin, &mut cout, 4, serde_json::json!({}));
    let _ = child.kill();
    let _ = child.wait();
    let text_of = |v: &serde_json::Value| v
        .pointer("/result/content/0/text")
        .and_then(|t| t.as_str()).unwrap_or("").to_string();
    format!("init={} tools={} first_has={} second_has={}",
        init.pointer("/result/serverInfo/name")
            .and_then(|v| v.as_str()).unwrap_or("none"),
        tools,
        text_of(&first).contains("halo browser tool"),
        text_of(&second).contains("halo browser tool"))
}

/// Tiny ACP agent used by tests and offline demos. Echoes with a plan,
/// a reasoning chunk, a tool chunk, then the answer text.
fn mock_acp() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut lines = stdin.lock().lines();
    let mut authed = false;
    let mut sid = "mock-session".to_string();
    let mut mcp_servers: Vec<serde_json::Value> = Vec::new();
    while let Some(line) = lines.next() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let id = msg.get("id").cloned();
        let reply = |out: &mut std::io::Stdout, id: &serde_json::Value, result: serde_json::Value| {
            let _ = writeln!(
                out,
                "{}",
                serde_json::json!({"jsonrpc":"2.0","id":id,"result":result})
            );
            let _ = out.flush();
        };
        match method {
            "initialize" => {
                if let Some(id) = id {
                    reply(&mut out, &id, serde_json::json!({
                        "protocolVersion":1,
                        "agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true}},
                        "authMethods":[{"id":"mock-login","name":"Mock login"}]
                    }));
                }
            }
            "authenticate" => {
                authed = true;
                if let Some(id) = id {
                    reply(&mut out, &id, serde_json::json!({}));
                }
            }
            "session/load" => {
                if let Some(id) = id {
                    let saved = msg.pointer("/params/sessionId").and_then(|v| v.as_str()).unwrap_or("");
                    if !authed {
                        let _ = writeln!(out, "{}", serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"auth required"}}));
                        let _ = out.flush();
                    } else if saved.starts_with("mock-session") {
                        sid = saved.to_string();
                        mcp_servers = msg.pointer("/params/mcpServers")
                            .and_then(|v| v.as_array()).cloned().unwrap_or_default();
                        reply(&mut out, &id, serde_json::json!({}));
                    } else {
                        let _ = writeln!(out, "{}", serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"unknown session"}}));
                        let _ = out.flush();
                    }
                }
            }
            "session/new" => {
                if let Some(id) = id {
                    if !authed {
                        let _ = writeln!(out, "{}", serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"auth required"}}));
                        let _ = out.flush();
                    } else {
                        mcp_servers = msg.pointer("/params/mcpServers")
                            .and_then(|v| v.as_array()).cloned().unwrap_or_default();
                        let mcp = mcp_servers.len();
                        sid = if mcp > 0 { format!("mock-session-mcp{mcp}") } else { "mock-session".to_string() };
                        reply(&mut out, &id, serde_json::json!({"sessionId":sid}));
                    }
                }
            }
            "session/prompt" => {
                let text = msg
                    .pointer("/params/prompt/0/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if text.contains("PARTIAL") {
                    // Stream one chunk, then stall: Stop must
                    // persist the partial chunk (regression test).
                    let _ = writeln!(out, "{}", serde_json::json!({
                        "jsonrpc":"2.0","method":"session/update",
                        "params":{"sessionId":sid,"update":{
                            "sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text":"partial-marker "}}}
                    }));
                    let _ = out.flush();
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                }
                if text.contains("STALL") {
                    // Long stall: headless Stop / watchdog
                    // must cut it (regression tests).
                    std::thread::sleep(std::time::Duration::from_secs(30));
                }
                if text.contains("SLOW") {
                    std::thread::sleep(std::time::Duration::from_millis(600));
                }
                let mut permission_note = String::new();
                let image_blocks = msg.pointer("/params/prompt")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter(|b| b.get("type")
                        .and_then(|t| t.as_str()) == Some("image")).count())
                    .unwrap_or(0);
                if image_blocks > 0 {
                    permission_note = format!(" images={image_blocks}");
                }
                if text.contains("BROWSER_MCP") {
                    // Call the built-in browser MCP tool
                    // mid-turn, like a real model would.
                    let url = text.split_whitespace()
                        .skip_while(|w| !w.contains("BROWSER_MCP"))
                        .nth(1).unwrap_or("").to_string();
                    permission_note = format!(" browser_mcp={}",
                        mock_browser_mcp(&mcp_servers, &url));
                }
                if text.contains("TAKEOVER") {
                    // Agent itself asks a person to take the tab.
                    let _ = writeln!(out, "{}", serde_json::json!({
                        "jsonrpc":"2.0","id":901,"method":"session/request_takeover",
                        "params":{"sessionId":sid,"reason":"captcha"}
                    }));
                    let _ = out.flush();
                    if let Some(Ok(resp_line)) = lines.next() {
                        let resp: serde_json::Value = serde_json::from_str(&resp_line).unwrap_or_default();
                        let outcome = resp.pointer("/result/outcome").and_then(|v| v.as_str()).unwrap_or("none");
                        permission_note = format!(" takeover={outcome}");
                    }
                }
                if text.contains("PERMISSION") {
                    // Ask the person first, like a real agent before a tool.
                    let _ = writeln!(out, "{}", serde_json::json!({
                        "jsonrpc":"2.0","id":900,"method":"session/request_permission",
                        "params":{"sessionId":sid,
                          "toolCall":{"toolCallId":"t1","title":"Run shell command","kind":"execute","rawInput":{"command":"ls -la"}},
                          "options":[
                            {"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
                            {"optionId":"allow_always","name":"Always allow","kind":"allow_always"},
                            {"optionId":"reject_once","name":"Reject","kind":"reject_once"}]}
                    }));
                    let _ = out.flush();
                    if let Some(Ok(resp_line)) = lines.next() {
                        let resp: serde_json::Value = serde_json::from_str(&resp_line).unwrap_or_default();
                        let oid = resp.pointer("/result/outcome/optionId").and_then(|v| v.as_str()).unwrap_or("cancelled");
                        permission_note = format!(" permission={oid}");
                    }
                }
                let updates = [
                    serde_json::json!({"sessionUpdate":"plan","entries":[{"content":"Read the request","status":"completed"},{"content":"Answer","status":"in_progress"}]}),
                    serde_json::json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"mock thinking"}}),
                    serde_json::json!({"sessionUpdate":"tool_call","title":"mock_tool","status":"completed"}),
                    serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("mock agent answering: {text}{permission_note}")}}),
                ];
                for update in updates {
                    let _ = writeln!(
                        out,
                        "{}",
                        serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":update}})
                    );
                }
                let _ = out.flush();
                if let Some(id) = id {
                    reply(&mut out, &id, serde_json::json!({"stopReason":"end_turn"}));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wants_console;

    #[test]
    fn only_gui_stays_windowless() {
        // Double-click / `gui`: no console attach, no black box.
        assert!(!wants_console("gui"));
        // Everything a person runs in a terminal (or a harness
        // spawns over pipes) keeps its output channel.
        for cmd in ["doctor", "chat", "serve", "background",
                    "mcp-browser", "mock-acp", "--help", "bogus"] {
            assert!(wants_console(cmd), "{cmd}");
        }
    }
}
