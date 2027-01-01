# ineedspace

A lightweight, local-first agent workspace built in Rust. One small binary,
no account, no telemetry. Built mostly for bug bounty hunting.

## What it does

- Several agents side by side, each with its own chat history, settings,
  pixel avatar, `AGENTS.md`, `MEMORY.md`, todo list, and browser profile.
- Harness order: embedded core with free models first, then omp over ACP,
  then freepi, then other ACP CLIs (Codex, Claude Code, opencode ACP,
  Mistral Vibe, Antigravity, muse). Each CLI keeps its own login; this
  app never holds their credentials. Missing CLIs show an Install choice
  and install only when you click.
- Send at idle, Steer only while a turn is running. Reasoning and tool
  calls collapse and expand. The agent plan shows as a live todo list.
- Drag and drop files or images into a chat.
- Browser pane per agent with human takeover: the agent pauses on a
  captcha or 2FA, you take the same tab, click Done, the agent resumes.
  Expand makes it a full-window 1280x800 page (Shrink returns to the
  side panel); while you hold the tab, clicking the page gives it your
  keyboard: arrows, Tab, Escape, and Ctrl combos go to the page, and
  clicking outside the page hands the keyboard back to the app.
  Mid-turn the model can call read-only `browser_text` /
  `browser_screenshot` tools in its own profile; click/type/key stay
  with the person (takeover, or an explicit `@browser:` message).
- First-run wizard: name, avatar, harness, optional shared workspace.
- Delete an agent and its data folder stays, unless you choose purge.
- Closing asks: run in background or stop completely.
- Bundled bug bounty skills, including the NULL200OK PoC gate.

## Run

```bash
cargo run --release            # desktop window, maximized (1280x700 fallback, min 760x520)
cargo run --release -- doctor  # what is installed, what is missing, the fix
cargo run --release -- chat "recon plan for a new program"
```

The embedded core needs the `opencode` CLI for free models:

```bash
npm install -g opencode-ai
```

Data lives in `~/.ineedspace` (override with `INEEDSPACE_DATA`).

## Layout

Left: pixel agents. Center: chat. Right: Todo above Browser, each
with its own scroll so neither pushes the other off screen.
Clean white and soft gray, subtle red and blue accents, zoom with
Ctrl +/-/0. Minimum window 760x520, fits a 1366x728 screen.

## Team surface

- GUI **Team** button: mailbox inbox/ack/deliver, channels, routines
  (auto-fire while the app runs).
- `ineedspace serve [port]`: localhost-only API, Bearer token in
  `api-token.txt` (0600) in the data folder.
- `ineedspace plugins`: list MCP plugin manifests from `plugins/*.json`.
  Installed is not enabled: tick a plugin per agent in Settings >
  Plugins (or `ineedspace plugins enable <agent> <plugin>`); only
  ticked plugins and their env secrets reach that agent's turns.
  The tick is bound to the manifest as ticked: editing its
  command, args, or env needs turns it off until you re-tick.
- `ineedspace outbox queue <adapter> <to> <text>`: queue a message;
  sending needs `INEEDSPACE_WEBHOOK_<ADAPTER>` set. Every message
  carries a stable id (payload `id` + `Idempotency-Key` header) so
  receivers can dedupe retries; each outcome is saved before the
  next send. Failed POSTs retry with backoff (30 s doubling to
  1 h, receiver `Retry-After` honored; `outbox send --force`
  overrides), dead-letter after 10 attempts until
  `ineedspace outbox retry <id>`, sent receipts are kept 30 days /
  newest 200, and `outbox list` shows damaged queue lines instead
  of hiding them.
- `ineedspace voice transcribe <audio>` / `voice speak <text>`: local
  commands from `INEEDSPACE_STT_CMD` / `INEEDSPACE_TTS_CMD`.

## Windows

`installer/build-windows.sh` cross-builds the Windows exe, an NSIS
per-user installer, and a portable zip into `dist/`.
