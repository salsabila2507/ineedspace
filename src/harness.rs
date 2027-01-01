use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HarnessKind {
    Embedded,
    Acp,
    Freepi,
}

#[derive(Clone, Debug)]
pub struct HarnessDef {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: HarnessKind,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// Shown in the UI; installation runs only when the user clicks Install.
    pub install_hint: &'static str,
    /// Exact installer argv run on Install click, when one command does it.
    pub install_cmd: Option<&'static [&'static str]>,
    /// Official page opened on Install click when there is no one command.
    pub install_url: Option<&'static str>,
    pub default_model: &'static str,
}

/// Order is a product decision: embedded core with free models first,
/// then omp, then freepi, then the other ACP CLIs. Each CLI keeps its
/// own login; this app never holds their credentials.
pub fn registry() -> Vec<HarnessDef> {
    vec![
        HarnessDef {
            id: "embedded",
            label: "Embedded core (free models)",
            kind: HarnessKind::Embedded,
            command: "opencode",
            args: &["serve"],
            install_hint: "npm install -g opencode-ai",
            install_cmd: Some(&["npm", "install", "-g", "opencode-ai"]),
            install_url: None,
            default_model: "opencode/deepseek-v4.1-flash-free",
        },
        HarnessDef {
            id: "omp",
            label: "omp (ACP)",
            kind: HarnessKind::Acp,
            command: "omp",
            args: &["acp"],
            install_hint: "Install omp from its official release page",
            install_cmd: None,
            install_url: Some("https://github.com/can1357/oh-my-pi/releases"),
            default_model: "opencode/deepseek-v4.1-flash-free",
        },
        HarnessDef {
            id: "freepi",
            label: "freepi",
            kind: HarnessKind::Freepi,
            command: "freepi",
            args: &["acp"],
            install_hint: "Install freepi, then add its dashboard key in freepi itself",
            install_cmd: None,
            install_url: None,
            default_model: "deepseek-v4.1-flash",
        },
        HarnessDef {
            id: "codex",
            label: "Codex (ACP)",
            kind: HarnessKind::Acp,
            command: "codex-acp",
            args: &[],
            install_hint: "npm install -g @zed-industries/codex-acp",
            install_cmd: Some(&["npm", "install", "-g", "@zed-industries/codex-acp"]),
            install_url: None,
            default_model: "",
        },
        HarnessDef {
            id: "claude-code",
            label: "Claude Code (ACP)",
            kind: HarnessKind::Acp,
            command: "claude-code-acp",
            args: &[],
            install_hint: "npm install -g @zed-industries/claude-code-acp",
            install_cmd: Some(&["npm", "install", "-g", "@zed-industries/claude-code-acp"]),
            install_url: None,
            default_model: "",
        },
        HarnessDef {
            id: "opencode-acp",
            label: "opencode (ACP)",
            kind: HarnessKind::Acp,
            command: "opencode",
            args: &["acp"],
            install_hint: "npm install -g opencode-ai",
            install_cmd: Some(&["npm", "install", "-g", "opencode-ai"]),
            install_url: None,
            default_model: "opencode/deepseek-v4.1-flash-free",
        },
        HarnessDef {
            id: "vibe",
            label: "Mistral Vibe (ACP)",
            kind: HarnessKind::Acp,
            command: "vibe-acp",
            args: &[],
            install_hint: "Install Mistral Vibe from its official page",
            install_cmd: Some(&["uv", "tool", "install", "mistral-vibe"]),
            install_url: Some("https://docs.mistral.ai/mistral-vibe/introduction/install"),
            default_model: "",
        },
        HarnessDef {
            id: "antigravity",
            label: "Antigravity (ACP)",
            kind: HarnessKind::Acp,
            command: "agy",
            args: &["acp"],
            install_hint: "Install Antigravity CLI from its official page",
            install_cmd: None,
            install_url: Some("https://antigravity.google"),
            default_model: "",
        },
        HarnessDef {
            id: "muse",
            label: "muse (ACP)",
            kind: HarnessKind::Acp,
            command: "muse",
            args: &["acp"],
            install_hint: "Install muse from its official page",
            install_cmd: None,
            install_url: None,
            default_model: "",
        },
    ]
}

pub fn find(id: &str) -> Option<HarnessDef> {
    registry().into_iter().find(|h| h.id == id)
}

pub fn free_models() -> Vec<&'static str> {
    vec![
        "opencode/deepseek-v4.1-flash-free",
        "opencode/big-pickle",
        "opencode/flint-v1.1-free",
        "opencode/hy4-flash-free",
        "opencode/iceman-free",
        "opencode/mimo-v2.6-flash-free",
        "opencode/nemotron-3.5-lightning-free",
    ]
}

/// Extra places a CLI may live when it is not on PATH yet. On Windows the
/// omp binary shipped with its desktop shell sits under LocalAppData and
/// the running app may not see a refreshed PATH.
fn extra_candidates(command: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var(format!(
        "INEEDSPACE_{}_PATH",
        command.to_uppercase().replace('-', "_")
    )) {
        out.push(PathBuf::from(p));
    }
    if command == "omp" {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            out.push(
                PathBuf::from(local)
                    .join("Tern")
                    .join("omp")
                    .join("bin")
                    .join("omp.exe"),
            );
        }
    }
    // Windows: GUI apps often inherit a stale PATH. npm globals live in
    // %APPDATA%\npm as .cmd shims, bun/cargo/scoop under the profile.
    // These .exe/.cmd candidates come BEFORE any extensionless one:
    // npm also drops an extensionless shell script next to the .cmd,
    // and CreateProcess cannot run that script.
    if cfg!(windows) {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let npm = PathBuf::from(&appdata).join("npm");
        // Prefer a native exe inside the npm package over the .cmd shim.
        out.push(npm.join("node_modules").join(format!("{command}-ai")).join("bin").join(format!("{command}.exe")));
        out.push(npm.join(format!("{command}.exe")));
        out.push(npm.join(format!("{command}.cmd")));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        out.push(PathBuf::from(&local).join("Programs").join(command).join(format!("{command}.exe")));
        out.push(PathBuf::from(&local).join("Programs").join(command).join(format!("{command}.cmd")));
        out.push(PathBuf::from(&local).join(command).join(format!("{command}.exe")));
        out.push(PathBuf::from(&local).join(command).join(format!("{command}.cmd")));
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let home = PathBuf::from(profile);
        for dir in [".bun/bin", ".cargo/bin", "scoop/shims", ".local/bin"] {
            out.push(home.join(dir).join(format!("{command}.exe")));
            out.push(home.join(dir).join(format!("{command}.cmd")));
        }
    }
    }
    // Extensionless candidates last (the normal case off Windows).
    if let Ok(home) = std::env::var("HOME") {
        out.push(PathBuf::from(&home).join(".local/bin").join(command));
        out.push(PathBuf::from(&home).join(".bun/bin").join(command));
    }
    out
}

/// Extension order for a bare command name. On Windows .exe/.cmd
/// (then the rest of PATHEXT we can actually spawn) come before the
/// extensionless name: npm installs an extensionless shell script
/// beside the .cmd shim and CreateProcess cannot execute it, which
/// was a real "agent never answers" cause. A command that already
/// carries an extension is tried exactly as written.
fn ext_order(windows: bool, pathext: Option<&str>, command: &str) -> Vec<String> {
    if Path::new(command).extension().is_some() || !windows {
        return vec![String::new()];
    }
    let mut exts: Vec<String> = vec![".exe".into(), ".cmd".into()];
    if let Some(pathext) = pathext {
        for part in pathext.split(';') {
            let part = part.trim().to_lowercase();
            if part.is_empty() {
                continue;
            }
            let ext = if part.starts_with('.') { part } else { format!(".{part}") };
            // Only extensions this app can spawn (directly or via
            // cmd /C); PATHEXT's .vbs/.js/... would fail to launch.
            if [".com", ".exe", ".bat", ".cmd"].contains(&ext.as_str())
                && !exts.contains(&ext)
            {
                exts.push(ext);
            }
        }
    }
    if !exts.iter().any(|e| e == ".bat") {
        exts.push(".bat".into());
    }
    exts.push(String::new());
    exts
}

fn is_executable(p: &Path) -> bool {
    if !p.is_file() { return false; }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return std::fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false);
    }
    #[cfg(not(unix))]
    { true }
}

fn resolve_in_dirs(command: &str, dirs: &[PathBuf], exts: &[String]) -> Option<PathBuf> {
    for dir in dirs {
        for ext in exts {
            let cand = dir.join(format!("{command}{ext}"));
            // Windows-mode ext list (simulated in tests on unix):
            // .exe/.cmd files have no unix exec bit, accept as-is.
            let windows_mode = exts.iter().any(|e| e == ".exe");
            if cand.is_file() && (windows_mode || is_executable(&cand)) {
                return Some(cand);
            }
        }
    }
    None
}

/// A direct path may omit the extension on Windows
/// (`C:\tools\mycli` for mycli.exe/.cmd); try the same order.
fn resolve_direct(command: &str, windows: bool, pathext: Option<&str>) -> Option<PathBuf> {
    for ext in ext_order(windows, pathext, command) {
        let cand = PathBuf::from(format!("{command}{ext}"));
        // Explicit direct path the user named: accept the file.
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Quote one token for a cmd.exe command line. Tokens with spaces,
/// quotes, or cmd metacharacters get double quotes (embedded quotes
/// backslash-escaped, backslashes before them doubled).
#[cfg(any(windows, test))]
fn quote_windows_arg(arg: &str) -> String {
    let needs = arg.is_empty()
        || arg.chars().any(|c| matches!(c, ' ' | '\t' | '"' | '&' | '|' | '<' | '>' | '^'));
    if !needs {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The raw tail after `cmd /C`. The whole command is wrapped in an
/// extra pair of quotes: without it cmd /C strips the first/last
/// quote it sees and a shim path with spaces
/// (`C:\Users\A B\AppData\...\opencode.cmd`) breaks apart.
#[cfg(any(windows, test))]
fn cmd_c_command_line(program: &Path, args: &[&str]) -> String {
    let mut parts = vec![quote_windows_arg(&program.to_string_lossy())];
    parts.extend(args.iter().map(|a| quote_windows_arg(a)));
    format!("\"{}\"", parts.join(" "))
}

/// Build a Command for a resolved CLI. Windows .cmd/.bat shims cannot
/// be spawned directly (CreateProcess rejects them); route via cmd /C.
/// This was a real cause of "agent never answers" on Windows.
/// Child env allowlist (regression audit): agent CLIs and embedded
/// core must not inherit every secret in our environment (plugin
/// keys ride explicitly in MCP config instead). Login/config
/// locations (HOME/APPDATA/XDG) stay, so own-login still works.
pub fn clean_env(cmd: &mut std::process::Command) {
    cmd.env_clear();
    for key in ["PATH","HOME","USER","LOGNAME","SHELL","LANG","LC_ALL",
        "TERM","TMPDIR","TEMP","TMP","USERPROFILE","APPDATA",
        "LOCALAPPDATA","SystemRoot","ComSpec","PATHEXT",
        "NUMBER_OF_PROCESSORS","PROCESSOR_ARCHITECTURE",
        "XDG_CONFIG_HOME","XDG_DATA_HOME","XDG_CACHE_HOME",
        "DISPLAY","WAYLAND_DISPLAY","XDG_RUNTIME_DIR","DBUS_SESSION_BUS_ADDRESS",
        "INEEDSPACE_ACP_AUTH_METHOD"] {
        if let Ok(v) = std::env::var(key) { cmd.env(key, v); }
    }
}

pub fn command_for(program: &std::path::Path, args: &[&str]) -> std::process::Command {
    let ext = program.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C");
        // Raw, pre-quoted tail: std's per-arg quoting is not enough
        // for cmd /C when the shim path contains spaces.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.raw_arg(cmd_c_command_line(program, args));
        }
        crate::child::no_window(&mut c);
        c
    } else {
        let mut c = std::process::Command::new(program);
        c.args(args);
        crate::child::no_window(&mut c);
        c
    }
}

pub fn resolve(command: &str) -> Option<PathBuf> {
    let pathext = std::env::var("PATHEXT").ok();
    // Custom harnesses may name a path directly, not only a PATH binary.
    if command.contains('/') || command.contains('\\') {
        return resolve_direct(command, cfg!(windows), pathext.as_deref());
    }
    for cand in extra_candidates(command) {
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    let path = std::env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let exts = ext_order(cfg!(windows), pathext.as_deref(), command);
    resolve_in_dirs(command, &dirs, &exts)
}

#[derive(Clone, Debug)]
pub struct HarnessStatus {
    pub def: HarnessDef,
    pub resolved: Option<PathBuf>,
}

pub fn statuses() -> Vec<HarnessStatus> {
    registry()
        .into_iter()
        .map(|def| {
            let resolved = resolve(def.command);
            HarnessStatus { def, resolved }
        })
        .collect()
}

/// Run the installer for a harness. Called ONLY from an Install click.
/// Returns a plain result line; re-detect with `statuses()` afterwards.
pub fn run_install(def: &HarnessDef) -> Result<String, String> {
    if let Some(cmd) = def.install_cmd {
        return run_install_cmd(cmd, def.label);
    }
    if let Some(url) = def.install_url {
        open_url(url)?;
        return Ok(format!(
            "Opened the official {} install page. Install it there, then reopen Settings; detection refreshes on its own.",
            def.label
        ));
    }
    Err(format!(
        "No one-click installer for {} yet: {}. Then reopen Settings.",
        def.label, def.install_hint
    ))
}

pub fn run_install_cmd(cmd: &[&str], label: &str) -> Result<String, String> {
    let (program, args) = cmd.split_first().ok_or("Empty install command.")?;
    // On Windows npm/uv are .cmd shims; go through cmd.exe there.
    // Installers are slow but not infinite: 10 min deadline,
    // output capped (only the tail is ever shown).
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C").args(cmd);
        c
    } else {
        let mut c = std::process::Command::new(program);
        c.args(args);
        c
    };
    clean_env(&mut command);
    let output = crate::child::run_output(
        &mut command, &format!("{label} installer ({program})"),
        None, std::time::Duration::from_secs(600), 256 * 1024)
    .map_err(|e| format!("{e} Is {program} installed and on PATH?"))?;
    let tail = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if output.status.success() {
        Ok(format!(
            "{label} installed. {}",
            tail(&output.stdout)
        ))
    } else {
        Err(format!(
            "{label} installer failed ({}): {}",
            output.status,
            tail(&output.stderr)
        ))
    }
}

pub fn open_url(url: &str) -> Result<(), String> {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    clean_env(&mut cmd);
    crate::child::no_window(&mut cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open {url}: {e}. Open it manually."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_order_is_embedded_omp_freepi_then_acp() {
        let ids: Vec<&str> = registry().iter().map(|h| h.id).collect();
        assert_eq!(
            &ids[..3],
            &["embedded", "omp", "freepi"],
            "first three harnesses must keep the settled order"
        );
        assert!(ids.contains(&"codex"));
        assert!(ids.contains(&"claude-code"));
        assert!(ids.contains(&"muse"));
    }

    #[test]
    fn install_click_runs_exact_command_and_reports() {
        // The click path really executes argv, success and failure both plain.
        let ok = run_install_cmd(&["sh", "-c", "echo installed-ok"], "Test CLI").unwrap();
        assert!(ok.contains("installed-ok"), "{ok}");
        let err = run_install_cmd(&["sh", "-c", "echo nope >&2; exit 3"], "Test CLI")
            .unwrap_err();
        assert!(err.contains("nope"), "{err}");
        // Registry: npm harnesses carry a real command, page ones a URL.
        assert!(find("embedded").unwrap().install_cmd.is_some());
        assert!(find("codex").unwrap().install_cmd.is_some());
        assert!(find("omp").unwrap().install_url.is_some());
    }

    #[test]
    fn custom_harness_roundtrip_and_duplicate_rejected() {
        let dir = std::env::temp_dir().join(format!("ins-custom-{}", crate::store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let h = add_custom_harness(&dir, "My CLI", "my-cli acp --fast").unwrap();
        assert_eq!(h.id, "custom-my-cli");
        assert_eq!(h.args, vec!["acp", "--fast"]);
        assert_eq!(custom_harnesses(&dir).len(), 1);
        assert!(add_custom_harness(&dir, "My CLI", "x acp").is_err());
        assert!(add_custom_harness(&dir, "Empty", "  ").is_err());
        assert!(add_custom_harness(&dir, "  ", "x acp").is_err(), "blank label");
        assert!(add_custom_harness(&dir, "!!!", "x acp").is_err(), "symbol label");
        assert!(add_custom_harness(&dir, "Broken", "\"my cli acp").is_err(),
            "unterminated quote");
        assert_eq!(custom_harnesses(&dir).len(), 1, "rejects wrote nothing");
    }

    #[test]
    fn windows_ext_order_prefers_exe_cmd_over_extensionless() {
        let exts = ext_order(true, Some(".COM;.EXE;.BAT;.CMD;.VBS;.JS"), "opencode");
        assert_eq!(exts, vec![".exe", ".cmd", ".com", ".bat", ""]);
        // No PATHEXT: still exe/cmd/bat before extensionless.
        assert_eq!(ext_order(true, None, "omp"), vec![".exe", ".cmd", ".bat", ""]);
        // Already-extended and non-Windows names are exact.
        assert_eq!(ext_order(true, None, "npm.cmd"), vec![""]);
        assert_eq!(ext_order(false, None, "opencode"), vec![""]);

        // In a dir holding all three (the npm layout), exe wins,
        // then cmd; the extensionless script is last resort.
        let dir = std::env::temp_dir().join(format!("ins-resolve-{}", crate::store::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["tool", "tool.cmd", "tool.exe"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let exts = ext_order(true, None, "tool");
        assert_eq!(
            resolve_in_dirs("tool", std::slice::from_ref(&dir), &exts),
            Some(dir.join("tool.exe"))
        );
        std::fs::remove_file(dir.join("tool.exe")).unwrap();
        assert_eq!(
            resolve_in_dirs("tool", std::slice::from_ref(&dir), &exts),
            Some(dir.join("tool.cmd"))
        );
        // Direct path without extension resolves the same way.
        let direct = dir.join("tool").to_string_lossy().to_string();
        assert_eq!(resolve_direct(&direct, true, None), Some(dir.join("tool.cmd")));
        assert_eq!(resolve_direct(&direct, false, None), Some(dir.join("tool")));
    }

    #[test]
    fn cmd_c_line_quotes_paths_with_spaces() {
        let line = cmd_c_command_line(
            Path::new(r"C:\Users\A B\AppData\Roaming\npm\opencode.cmd"),
            &["acp", "--flag", "a b", "x&y"],
        );
        assert_eq!(
            line,
            "\"\"C:\\Users\\A B\\AppData\\Roaming\\npm\\opencode.cmd\" acp --flag \"a b\" \"x&y\"\""
        );
        // No args, no spaces: still one quoted command for cmd /C.
        assert_eq!(
            cmd_c_command_line(Path::new(r"C:\npm\tool.cmd"), &[]),
            r#""C:\npm\tool.cmd""#
        );
    }

    #[test]
    fn resolve_finds_path_binary_and_missing_is_none() {
        assert!(resolve("sh").is_some() || cfg!(windows));
        assert!(resolve("ineedspace-no-such-binary-xyz").is_none());
        assert!(resolve("./Cargo.toml").is_some(), "explicit direct path");
        assert!(resolve("./no-such-file-xyz").is_none());
    }
}

/// User-defined ACP harness (any CLI speaking ACP over stdio, e.g. a
/// provider not in the built-in registry). Stored in the data folder,
/// each CLI keeps its own login.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CustomHarness {
    pub id: String,
    pub label: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub default_model: String,
}

pub fn custom_harnesses(root: &Path) -> Vec<CustomHarness> {
    custom_harnesses_checked(root).unwrap_or_default()
}

pub fn custom_harnesses_checked(root: &Path) -> Result<Vec<CustomHarness>, String> {
    let text = match crate::store::read_text_guarded(
        &root.join("custom-harnesses.json"), 256 * 1024) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    if text.len() > 256 * 1024 {
        return Err("custom-harnesses.json is over 256KB; fix or remove it".into());
    }
    let list: Vec<CustomHarness> = serde_json::from_str(&text).map_err(|e| format!(
        "custom-harnesses.json is damaged ({e}); fix or remove it, it was not overwritten"))?;
    // Semantic validation (regression addendum): parseable JSON
    // with duplicate/empty/built-in-colliding ids used to pass
    // as healthy and turns picked the first match.
    if list.len() > 64 {
        return Err("custom-harnesses.json holds over 64 harnesses; fix or remove it".into());
    }
    let builtin: Vec<&str> = registry().iter().map(|h| h.id).collect();
    for (i, h) in list.iter().enumerate() {
        if h.id.trim().is_empty() || h.label.trim().is_empty()
            || h.command.trim().is_empty() {
            return Err(format!(
                "custom-harnesses.json entry {} has an empty id, label, or command; fix or remove it", i + 1));
        }
        if builtin.contains(&h.id.as_str()) {
            return Err(format!(
                "custom harness id '{}' collides with a built-in harness; rename it", h.id));
        }
        if list[..i].iter().any(|x| x.id == h.id) {
            return Err(format!(
                "custom-harnesses.json has duplicate id '{}'; fix or remove it", h.id));
        }
    }
    Ok(list)
}

/// Split a command line honoring double quotes (Windows paths with
/// spaces: "C:\Program Files\my cli.exe" acp). An unterminated
/// quote is an error, not a silently different command.
fn split_command_line(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut has = false;
    for c in s.chars() {
        match c {
            '"' => { quoted = !quoted; has = true; }
            c if c.is_whitespace() && !quoted => {
                if has { out.push(std::mem::take(&mut cur)); has = false; }
            }
            c => { cur.push(c); has = true; }
        }
    }
    if quoted {
        return Err("Command has an unterminated \" quote. Example: \"C:\\Program Files\\my cli.exe\" acp".into());
    }
    if has { out.push(cur); }
    Ok(out)
}

pub fn add_custom_harness(root: &Path, label: &str, command_line: &str) -> Result<CustomHarness, String> {
    let label = label.trim();
    if label.is_empty() || !label.chars().any(|c| c.is_alphanumeric()) {
        return Err("Custom harness needs a name with letters or digits. Example: My CLI".into());
    }
    let mut parts = split_command_line(command_line)?.into_iter();
    let command = parts.next().ok_or("Command is empty. Example: my-cli acp")?;
    let args: Vec<String> = parts.collect();
    let id = format!("custom-{}", crate::store::sanitize(&label.to_lowercase()));
    let _lock = crate::store::FileLock::acquire(&root.join("custom-harnesses.lock"))
        .map_err(|e| e.to_string())?;
    let mut all = custom_harnesses_checked(root)?;
    if all.iter().any(|h| h.id == id) {
        return Err(format!("A custom harness named '{label}' already exists. Pick another name."));
    }
    let h = CustomHarness { id, label: label.to_string(), command, args, default_model: String::new() };
    all.push(h.clone());
    let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
    crate::store::write_atomic(&root.join("custom-harnesses.json"), text.as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(h)
}
