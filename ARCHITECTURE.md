# ARCHITECTURE.md

Design record for `pcms` 0.17.1: two Rust binaries from one crate.
`pcms` is the CLI/server that exposes one PC's capabilities — shell,
filesystem, background processes, system stats, screenshots, UI
control, and file transfer — as 24 MCP tools over streamable HTTP,
plus a `/health` endpoint. `pcms-gui` is a separate GPUI manager
window for that CLI; it is not a `pcms` subcommand.

> Living doc: update this file (and AGENTS.md) whenever a design decision
> changes. Where this doc and the code disagree, the code wins — fix the
> doc and say so in the change.

## Tech stack (minimal)

- Rust, one crate with two binaries (`pcms` and `pcms-gui`, shared library + thin entry points).
- tokio (async runtime) + axum (HTTP routing) for the server.
- clap (derive) for the `pcms` CLI; GPUI for the separate `pcms-gui` manager.
- serde / serde_json for the JSON-RPC wire format.
- `opentunnel` client crate for the optional public tunnel (blind TLS;
  see decision 10).
- toml for the `conf.toml` configuration file; rand for `pcms init`'s
  token generation (32 random bytes, hex-encoded).
- No MCP framework crate: the JSON-RPC layer is hand-rolled (see
  "Design decisions").

## Module map

Dependency direction: `main` → `cli` → `server` → `mcp` → `tools` →
`{config, redact, process_registry}`. `screen`, `keys`, `redact`, and
`auth` are leaf modules with no platform-specific dependencies.

| Module | Owns | Must NOT depend on |
|---|---|---|
| `main` | Binary entry point only; calls `cli::run_cli` | Anything except `cli` |
| `lib` | Module list; `SERVER_NAME` (`pcms`) and `VERSION` (`0.17.1`) constants | — |
| `config` | `conf.toml` (TOML) loading, defaults, platform config/state-dir resolution (`dirs` crate), token generation, the `init` template, in-place token replacement (`rotate_token_in_file`) and in-place `[tunnel] enabled` rewrite (`set_tunnel_enabled_in_file`); `config_path()` / `procs_file()` / `log_file()` paths | `server`, `cli`, `tools` |
| `auth` | Pure auth decision: bearer-token check, Host allowlist, `/health` exemption | Everything (pure function over path + headers + token + allowlist) |
| `redact` | Sanitiser: home → `~`, server dir (state dir) → `<server-dir>`, token → `<token>`, 500-char cap; also the live token store (`token()` / `set_token()`, swapped on SIGHUP) | Everything |
| `safety` | Tool gate, path policy, posture summary | `cli`, `mcp` |
| `audit` | JSONL audit log writer + argument redaction | `cli`, `mcp`, `tools` |
| `logging` | `tracing` setup: `server.log` (size-rotating writer, 10 MiB × 5) + stderr, `<ts> <LEVEL> <target> <msg>` local-time format | `server`, `tools` |
| `screen` | Pure screen-space math: `scale_for`, `image_size`, `to_desktop`, round-half-to-even | Any display access |
| `keys` | Pure keyboard event builders (`text_events`, `combo_events`, named-key table, extended-key set); Windows-only `send` (one SendInput batch) behind a cfg gate | Any display access (builders); `send` is Windows-only |
| `process_registry` | `<state dir>/procs.json` persistence, atomic save, startup GC, liveness via `/proc` (Unix) | `server`, `tools`, `cli` |
| `mcp` | JSON-RPC 2.0 dispatch for `POST /mcp`: `initialize`, `tools/list`, `tools/call`, `ping`, notifications; argument validation; result/error rendering | `cli` |
| `server` | axum app (`GET /health`, `POST /mcp`), auth middleware (live token from the redactor), shared `AppState` (config, redactor, UI lock, registry), listener rebind loop, graceful shutdown, token reload (SIGHUP on Unix, config-file mtime watch on every platform) | `cli` |
| `cli` | `pcms` subcommands: `init`, `start`, `status`, `logs`, `stop`, `serve`, `restart`, `rotate-token`, `enable [--now]`, `disable`, `skills [--json|--output <directory>]`, `tunnel enable|disable|status`; PID-ownership guard; systemd user unit / Task Scheduler task | `mcp`, `tools` (except through `server`) |
| `tunnel` | Optional public tunnel (OpenTunnel client crate): identity under `<state dir>/opentunnel`, stable public hostname, root route to the local port, failure-isolated retry task, display info (never credentials), Host-allowlist extension | `cli`, `mcp`, `tools` |
| `manager` | GUI backend: bounded live snapshot (config/state paths, posture, PID, `/health`, autostart, log tail, tunnel info), sibling/`PATH` CLI discovery, delegated actions (including tunnel enable/disable), macOS LaunchAgent enable/disable; never exposes the token | `cli`, `mcp`, `tools` |
| `gui` | GPUI manager window used only by `pcms-gui`: Overview/Tunnel/Logs tabs, live status, tunnel state + enable/disable + copy URL on the Tunnel tab (Overview shows tunnel state/public MCP URL as quick reference only), medium buttons, read-only log tail, open config/state actions; no text inputs or textareas | `cli`, `mcp`, `tools` |
| `skills` | Current-machine Agent Skills renderer shared by `get_agent_skills` and `pcms skills`; includes safety posture and configuration guidance, never the token | `cli`, `mcp`, `tools` |
| `tools/mod` | Tool registry: the 24 `ToolDef`s (name, description, input schema), `required_args`, `dispatch`, shared arg helpers and error formatting | `cli`, `mcp` |
| `tools/shell` | `shell_exec`; shared blocking shell runner used by screenshot capture | `cli`, `mcp` |
| `tools/fs` | `read_file`, `write_file`, `list_directory`, `search_files`, `edit_file`, `file_stat`, `copy_file`, `move_file`, `delete_file` | `cli`, `mcp` |
| `tools/process` | `start_process`, `get_process_output`, `kill_process`; in-memory child-handle map; descendant walk + tree kills | `cli`, `mcp` |
| `tools/download` | `download_file` (streaming, capped) | `cli`, `mcp` |
| `tools/screen` | `take_screenshot`, `click`, `move_mouse`, `scroll`; live desktop geometry; capture chain | `cli`, `mcp` |
| `tools/input` | `type_text`, `press_key`; wires `keys` builders to the platform sender | `cli`, `mcp` |
| `tools/system` | `system_info` (OS / CPU / RAM / GPU), `list_processes`, `disk_usage` | `cli`, `mcp` |

The 24 tools, in registration order: `shell_exec`, `read_file`,
`write_file`, `list_directory`, `system_info`, `start_process`,
`get_process_output`, `kill_process`, `download_file`,
`take_screenshot`, `click`, `move_mouse`, `type_text`, `press_key`,
`scroll`, `search_files`, `edit_file`, `file_stat`, `copy_file`,
`move_file`, `delete_file`, `list_processes`, `get_agent_skills`,
`disk_usage`. `search_files`, `file_stat`, `list_processes`,
`get_agent_skills` and `disk_usage` join the read-only set
(9 read tools), while `edit_file`/`copy_file`/`move_file`/
`delete_file` are mutating (audit intent entry, fail-closed).
`copy_file`/`move_file` are regular-files-only in v1 (directories
refused, overwrite only with `overwrite=true`); `edit_file` requires
exactly one exact match and writes atomically (temp + rename);
`delete_file` refuses protected paths, the home directory and the
filesystem root, and needs `recursive=true` for directories.
`list_directory`/`search_files`/`list_processes` paginate with
`offset`/`limit` and report `count`/`total`/`truncated`/`next_offset`.

## Design decisions

Each decision states the rationale on its own merits and the alternative
that was rejected.

### 1. Separate CLI/server and GUI binaries — no separate supervisor, no shell launcher

`pcms` is both the server and its own launcher: `serve` runs the
server in the foreground, `start` spawns `serve` detached, and the
rest of the CLI manages that process. `pcms-gui` is a separate GPUI
manager binary; running it with no arguments opens the manager
window, `-h`/`--help` and `-V`/`--version` print and exit 0 without
a window, and any other argument prints usage to stderr and exits
2, also without a window (pure parser in `src/bin/pcms-gui.rs`,
unit-tested, handled before GPUI starts). It does not add a `gui`
subcommand or change `pcms` CLI behaviour. There is no
daemon/supervisor process and no shell-script launcher.

On Windows `pcms-gui` is a GUI-subsystem binary
(`windows_subsystem = "windows"`), so Explorer/Start Menu launches
create no console window. Only the help/version/error paths touch a
console: if that stream has no valid handle they `AttachConsole` to
the parent process, falling back to `AllocConsole` when there is no
parent console; an already-valid handle (terminal inheritance or
pipe/file redirection) is left untouched. This is declared directly
as `extern "system"` Win32 calls in the GUI binary — no new
dependency. The installers also register the manager with the OS
launcher: `install.bat` creates/overwrites the per-user Start Menu
shortcut `Power Control Manager.lnk` (WScript.Shell COM, target and
working directory follow `PCMS_INSTALL_DIR`), and `install.sh` on
Linux writes/overwrites
`${XDG_DATA_HOME:-~/.local/share}/applications/power-control-manager.desktop`
(`Exec` follows `PCMS_INSTALL_DIR`). Shortcut/desktop-entry failure
warns but does not fail the install, since the binaries are already
in place.

- Why: the CLI stays small and scriptable, while the GUI can carry the
  GPUI dependency and present live status, controls, logs, and config
  actions. The manager delegates start/stop/restart/init and, on Linux
  and Windows, enable/disable to the sibling `pcms` executable (or one
  on `PATH`), so there is one implementation of server lifecycle
  behaviour. On macOS its enable/disable buttons manage a LaunchAgent
  running `pcms serve`, because the CLI's non-Windows enable path is
  systemd-based.
- Rejected: a `pcms gui` subcommand — it would couple the CLI binary
  to the GUI stack and change the established command surface; a
  separate supervisor process — an extra process to install, monitor,
  and debug, for a server whose only restart requirement is opt-in
  start-on-login; and a shell launcher — shell is fragile for PID
  tracking, health polling, and signal handling.

### 2. Hand-rolled JSON-RPC 2.0 on axum — no MCP framework crate

The transport is a small hand-written JSON-RPC 2.0 dispatcher over
axum, not an MCP framework crate. The server is stateless: every
request is self-contained, responses are single JSON payloads, never
streams.

- Why: exact control over the wire format — the `initialize` result
  shape, the `tools/list` schemas, and the error codes — with no
  session state that can go stale between requests. The surface is
  small (five methods), so the dispatcher is ~360 lines and fully
  covered by tests.
- Rejected: an MCP framework crate — it would own the wire format and
  session handling, so any mismatch in schemas or error shapes would
  have to be worked around inside the framework instead of fixed in
  one place.

Wire contract (as implemented in `mcp.rs`):

- `initialize` echoes the client's `protocolVersion` when present,
  else `2024-11-05`; capabilities are `{"tools": {}}`; `serverInfo`
  is `{name: "pcms", version: "0.17.1"}`.
- `tools/list` returns the 24 tool definitions from `tools/mod.rs`.
- `tools/call` validates required arguments first: unknown tool →
  `-32602 Unknown tool: <name>`; missing/invalid required argument →
  `-32602 Invalid params: missing or invalid argument '<name>'`.
- Unknown method → `-32601`; malformed JSON → `-32700` (HTTP 400);
  request with no `method` → `-32600`.
- A tool failure is an `isError: true` result carrying
  `{"error": ...}`, NOT a JSON-RPC error. That includes the common
  shape where the tool returns a dict carrying an `"error"` key: the
  payload is unchanged, and `isError` is true. `shell_exec` spawn
  failures (missing program or nonexistent `working_dir`, told apart
  by checking the directory first) take the same path.
- Dict results are returned as one text content block containing the
  JSON plus `structuredContent`. `take_screenshot` is the only
  non-dict tool: one JPEG image block plus one JSON text block, no
  `structuredContent`.
- Notifications (requests with no `id`, e.g.
  `notifications/initialized`) get HTTP 202 with an empty body.
- Only `POST /mcp` is routed. The axum default body limit is disabled
  so a legitimate 50 MB `write_file` payload is not rejected with 413
  before the handler sees it; the per-tool caps enforce the limits.

### 3. tokio + axum

- Why: the server is I/O-bound (HTTP + subprocess management) with a
  small amount of genuinely blocking work; tokio gives one runtime for
  the listener, the health probe, and the tool handlers, and axum gives
  routing + middleware without a framework's opinions about sessions.
- Rejected: a synchronous threaded HTTP server — it would need a
  hand-rolled thread pool and connection handling for the same result,
  and blocking tool work would still need the same `spawn_blocking`
  discipline.

### 4. Blocking work on `spawn_blocking` — never on the async runtime

Subprocess spawn/wait/pipe-draining, file I/O, screenshot capture and
resize, and the 1-second CPU sample in `system_info` all run on
blocking threads.

- Why: a blocked async worker stalls every other request, including
  `GET /health`, which must stay responsive while a slow tool runs.
  The integration test `concurrency_health_stays_fast` pins this:
  `/health` stays fast while tools are running.
- Rejected: running blocking calls inline in async handlers — simpler
  to write, but one slow `shell_exec` or `system_info` call would
  freeze the whole server.

### 5. Process-registry persistence: `procs.json`, atomic save, GC, reap-after-read

Background processes started by `start_process` are tracked in
`<state dir>/procs.json` (keys are PID strings; values hold pid,
command, stdout/stderr temp-file paths, `started_at`). Saves are
atomic — serialise to `procs.tmp`, then rename onto `procs.json` — so
a crash mid-write never leaves a half-written registry. Missing or
corrupt JSON loads as an empty registry.

- Startup GC (`serve` only): entries whose PIDs are dead — zombies
  count as dead — are dropped and their temp files deleted; the file
  is re-saved only if something was dropped.
- Reap after read: once `get_process_output` has returned a dead
  process's final output, the entry and its temp files are removed;
  the next call for that PID reports "not tracked".
- The in-memory child-handle map (`tools/process.rs`, never
  persisted) is what lets `get_process_output` report an exit code;
  after a server restart there is no handle, so the exit code stays
  `null` for a pre-restart job.
- Why this shape: the registry must survive a server restart (a
  restart must not orphan tracked jobs — pinned by the
  `restart_resilience_registry_survives` test), but it must never
  block startup or corrupt on crash; atomic rename + lenient load +
  GC gives both.
- Rejected: keeping the registry only in memory (a restart would lose
  every tracked job), and writing `procs.json` in place (a crash
  mid-write would corrupt it).

Kill semantics: `kill_process` kills only tracked jobs by default.
Each registry entry records the process start time captured at spawn
(Unix: `/proc/<pid>/stat` field 22; Windows: sysinfo `start_time()`,
different unit, only ever compared on the same platform; legacy
entries without it load but fail closed for kill). A tracked PID
whose live start time differs was reused: kill is refused, the entry
dropped, and `get_process_output` / registry GC treat it as dead.
Verified tracked jobs die as a whole tree (descendants deepest-first,
excluding PID 1, the server, and server-process-group members — jobs
spawn in their own process group — then the root: SIGTERM, wait 5 s,
SIGKILL survivors, wait 5 s). Untracked PIDs are refused unless
`[safety.kill] allow_untracked = true`, and then killed alone. PID 1,
the server itself, and its process group are always refused.
`shell_exec` on timeout kills the whole tree with SIGKILL and
discards partial output. On Windows the tree kill is `taskkill /T`
(`/F` for the force path), `/T` only for tracked jobs.

### 6. Platform backends (Linux / Windows, cfg-gated)

- **Input (Linux):** enigo drives mouse and keyboard; key names are
  validated through the pure `keys::combo_events` table first, so an
  unknown key fails before any display is touched, and combos are
  replayed by virtual-key code (down in order, up in reverse).
  `type_text` with `interval > 0` types one character at a time;
  `interval <= 0` sends the whole string as one burst.
- **Input (Windows):** `keys::send` sends the whole combo/text as one
  SendInput batch; text uses Unicode events so characters type as
  themselves. Per-monitor DPI awareness v2 (falling back to v1) is set
  at `serve` startup so screenshots and cursor movement use true
  physical pixels.
- **Screenshot (Linux):** capture chain `scrot` → `gnome-screenshot
  -f` → `import -window root`, first exit-0 wins, each attempt with a
  10 s timeout; if none succeeds the exact error is `No screenshot
  tool found. On Linux install scrot: sudo apt install scrot`. The
  captured image is resized with Lanczos3 to the image size and
  encoded as JPEG quality 80. Desktop geometry on Linux is the
  primary display (`enigo::main_display`, `left`/`top` always 0).
- **Screenshot (Windows):** GDI BitBlt capture of the whole virtual
  desktop, saved as PNG; geometry comes from `GetSystemMetrics`
  (`left`/`top` may be negative on multi-monitor hosts).
- **Shell:** `sh -c` on Linux, `cmd.exe /C` on Windows.
- Why cfg-gated backends instead of one abstraction: the platforms
  genuinely differ (SendInput batching, GDI capture, virtual-desktop
  geometry), and a single abstraction would hide those differences
  behind a leaky interface. The pure parts (`screen`, `keys` builders)
  are shared and unit-tested on every platform; only the thin
  platform senders/capturers are gated.
- Known Linux caveat, by design: geometry is the primary display
  while capture covers the whole screen, so on a multi-monitor Linux
  host the geometry and the capture can disagree and clicks may be
  mis-mapped. The screenshot info block carries a `warning` when the
  captured size differs from the desktop size.
- Scroll sign: positive means up on both platforms. enigo's Linux
  scroll is inverted relative to that (positive scrolls down), so
  Linux negates the amount; Windows passes it as-is (enigo applies
  the ×120 wheel-delta scaling internally).

### 7. CLI design: `serve` is the server, `start` is a launcher

- `init` creates the config dir and writes `conf.toml` with a fresh
  random token (32 bytes from the OS CSPRNG, hex-encoded) and all other
  settings at their defaults, commented out. File permissions 0600,
  parent dir 0700. It refuses to overwrite an existing file and never
  prints the token.
- `serve` runs the MCP server in the foreground. Startup order:
  config load → strict token check (missing AND placeholder refused)
  → state-dir creation → logging init → registry load + GC → serve.
  A refused token therefore leaves no log or state side effects and
  never opens a listener.
- `start` spawns `pcms serve` detached (own process group, cwd = state
  dir, stdin `/dev/null`, stdout/stderr appended to
  `<state dir>/run.log`, PID in `<state dir>/run.pid`) and polls
  `/health` for ~20 s (80 × 250 ms). It refuses a second instance,
  refuses when the port is already in use, and on failure prints the
  last 20 lines of `<state dir>/run.log`, stops the process if still
  alive, removes the PID file, and exits 1. `start` does not build the
  binary.
- The PID-ownership guard (`is_our_pid`) counts a PID as this server
  only if it is alive, its process name is `pcms`, its command line
  points at this `pcms` binary, and (on Unix) its working
  directory is this config's state dir — so a server from another
  config home on the same host is never stopped by this home's `stop`.
- `status` exits 0 (running), 1 (process exists but `/health` is not
  responding), 3 (stopped). `logs` prints the last 100 lines of
  `<state dir>/run.log` and `<state dir>/server.log`, then follows new
  output until Ctrl-C. `stop` sends SIGTERM to the process group, waits
  up to 10 s, then SIGKILLs stragglers. When `/health` responds but
  no PID passes the ownership guard for this config/state home,
  `stop` refuses (exit 1, config/state/pid-file paths and the
  XDG-consistency hint printed) instead of claiming "already
  stopped" or killing by port; `restart` refuses the same way
  before starting a second instance. `status` still exits 0 for
  that responding server, with the posture caveat plus
  config/state/pid-file paths. Otherwise `restart` is `stop` then
  `start`.
- `rotate-token` generates a fresh token (32 random bytes, hex) and
  rewrites only the `token` line in `conf.toml` in place (comments,
  other settings, and formatting preserved; atomic temp-file +
  rename; file stays 0600; a malformed file is an error and is left
  untouched). If a server from this config is running — started by
  `pcms start` or by the systemd service, found via the PID-ownership
  guard — it reloads it (SIGHUP to that PID only, never the process
  group, on Unix; the config-file watcher on platforms without
  SIGHUP — see §9) and verifies from inside the command that the new
  token works and the old one is rejected (401), retrying briefly to
  cover the watcher delay; a failed verification exits 1 and says so.
  The new token is printed exactly once. With no server running it
  just updates the file.
- `enable` writes a systemd user unit to
  `~/.config/systemd/user/pcms.service` (`ExecStart=<absolute path>
  serve`, `WorkingDirectory=<state dir>`, `Restart=on-failure`,
  `RestartSec=5s`) — no `EnvironmentFile` and no reference to the
  project directory, because the service reads its configuration from
  the config file. `WorkingDirectory` is the state dir deliberately:
  `serve` runs with cwd = state dir, which is what the PID-ownership
  guard checks, so `pcms status` / `stop` recognise the
  service-started server as ours. `enable` runs
  `systemctl --user daemon-reload` + `enable`, and with `--now` also
  starts the service. `disable` stops and disables it, leaving the
  unit file in place. Lingering is never changed by `pcms`; it only
  prints a hint when lingering is off.
- On Windows, `enable` registers a Task Scheduler logon task named
  `pcms` from generated XML (`schtasks.exe /Create /TN pcms /XML
  <file> /F`, UTF-16LE file in the state dir, removed after
  registration; argv always exec'd directly, never shell-interpolated).
  XML is used because restart-on-failure cannot be expressed with the
  `/SC ONLOGON` flag form: the task runs `<exe> serve` at logon with
  `WorkingDirectory` = state dir, least privilege, no execution time
  limit, and `RestartOnFailure` every 1 minute (Task Scheduler's
  minimum interval) up to 999 times — the closest equivalent of
  `Restart=on-failure` / `RestartSec=5s`. `--now` also runs
  `schtasks /Run`. Before `/Create`, `enable` queries any existing
  task (`schtasks /Query /TN pcms`, read-only) so a failure can
  report whether a possibly-protected task already exists; on
  `/Create` failure it surfaces `schtasks` stdout+stderr plus
  elevation/policy guidance (Run as administrator, check
  `/Query`, check Task Scheduler policy) and states that no login
  service was installed. `disable` runs `/End` (tolerating not-running) then
  `/Delete /F` (tolerating not-registered, verified by `/Query`).
  `start` detaches with `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`;
  `stop` re-verifies each PID (sysinfo: name `pcms.exe`, exe is this
  binary, `serve` in argv, state-dir cwd when readable) immediately
  before `taskkill /PID <pid> /T` (graceful) and `/T /F` (forced
  stragglers) — never an unverified PID. `logs` is the same streaming
  Rust reader as on Linux (no `tail` dependency).
- Why the OS scheduler for start-on-login instead of a built-in supervisor:
  restart-on-crash and start-on-login are the operating system's job;
  a supervisor inside `pcms` would duplicate systemd/Task Scheduler badly (and
  `start` explicitly does not restart crashes — a crash is visible,
  not hidden). Start-on-login stays opt-in: without `enable`, a
  reboot or logout ends the server.
- Rejected: a built-in daemon/supervisor with crash restart and
  takeover of unsupervised servers — more code, more hidden state,
  and silent restarts mask failures.

### 8. Configuration: one TOML file, the single source of truth

The config file lives in the platform config dir resolved via the
`dirs` crate: Linux `$XDG_CONFIG_HOME/pcms/conf.toml` (else
`~/.config/pcms/conf.toml`; a relative `XDG_CONFIG_HOME` is ignored),
Windows `%APPDATA%\pcms\conf.toml`. Windows legacy migration: when
`%APPDATA%\pcms\conf.toml` does not exist yet but
`%USERPROFILE%\.config\pcms\conf.toml` does, the legacy file is used
(so an existing install keeps its token); moving the file to the new
location switches. Absolute `XDG_CONFIG_HOME`/`XDG_STATE_HOME`
overrides are honoured on Linux (the test harness's temp dirs).
It holds every setting — `token` (required), `host`, `port`,
`allowed_hosts`, `max_shell_timeout`, `max_read_bytes`,
`max_write_bytes`, `max_download_bytes`, `screen_max_edge`,
`screen_max_pixels`, and the `[safety.*]` tables
(`[safety.network] allow_private`, `[safety.download] allowed_hosts`,
`[safety.shell] mode` / `allowed_commands`,
`[safety.kill] allow_untracked`, `[safety] read_only`,
`[safety.tools] allow` / `deny`, `[safety.paths] allow` / `deny`,
`[safety.audit] enabled`, `[safety.process] max_processes` /
`output_disk_cap_bytes` / `ttl_secs`, plus flat `max_list_entries` /
`max_list_depth`)
— with the same names and defaults as before, in
TOML form (see the README for the full example). Missing keys take the
built-in defaults; unknown keys are rejected so a typo fails loudly
instead of silently doing nothing. A missing file fails startup with
an error naming the exact path and pointing at `pcms init`.

Defaults: bind `127.0.0.1` (loopback only; `host = "0.0.0.0"` is an explicit all-interfaces opt-in), port `8765`, no Host allowlist (protection
off), caps as listed in AGENTS.md. A wrong-typed value fails startup
with a TOML parse error naming the file and exit code 1; a port above
65535 is rejected explicitly instead of being silently truncated.

Environment variables configure nothing. Legacy environment variables
from the old setup, if present, are ignored: loading the config prints
a one-line stderr note and never reads them. That is deliberate — a
shell that exports another server's variables must not leak them into
this binary.

### 9. Token rotation without restart (SIGHUP + config watch)

- The live bearer token is held in the `Redactor`, not re-read from
  `Config` per request: `Config.token` is the startup snapshot, and
  the redactor must hold the token anyway to redact it, so it is the
  single live token store. The auth middleware reads it via
  `Redactor::token()`; `Redactor::set_token()` swaps it atomically
  (a `std::sync::RwLock<String>` — no new dependency). After a swap
  the new token is authorised and redacted, and the old token is
  neither.
- `AppState` and `Config` gain no new fields: their struct literals
  are constructed in `mcp.rs` tests, so a new field would break
  compilation there; the interior mutability lives in the redactor
  instead.
- Two reload triggers, one mechanism (`reload_token`, which re-reads
  the token from the config file on the same load path as startup
  and swaps it in). Only the token is reloaded — host, port, caps,
  and the allowlist still require a restart. A failed reload
  (missing/malformed file, empty token) is logged and the old token
  keeps serving. The listener, the process registry, and in-flight
  requests are untouched: no restart, no dropped jobs.
- Unix fast path: `serve` spawns a background task that listens for
  SIGHUP (tokio signal handling; registering the listener also stops
  SIGHUP from killing the process, its default disposition). On
  SIGHUP it reloads immediately. `rotate-token` sends SIGHUP to the
  single server PID with a direct `libc::kill(pid, SIGHUP)` — never
  the process group, and never `signal_pid`, which group-kills on
  purpose for `stop`.
- Portable path: SIGHUP does not exist on Windows, so `serve` also
  spawns a background task on every platform that polls
  `conf.toml`'s mtime every 2 s and reloads when it changes — this
  is what makes rotation work on Windows, within ~2 s and with no
  signal. The poll is a single `stat` per interval (no file contents
  read until the mtime actually changes), and no new dependency was
  added for it (no `notify` crate: a filesystem watcher would be
  heavier and platform-specific in behaviour, while a 2 s poll is
  trivially portable and the rotation latency it adds is covered by
  `rotate-token`'s retrying verification). A rotation that arrives
  via both triggers is harmless: `reload_token` is idempotent, so
  the second reload swaps in the same token. A file that disappears
  is skipped silently until it reappears with a new mtime.

### 10. Optional public tunnel: embedded OpenTunnel client, opt-in

- Remote access needs a stable public address with zero configuration
  after installation, on every platform including Windows. The
  `opentunnel` Rust client crate is embedded as a normal dependency
  (no vendoring, no separate tunnel binary to install or supervise):
  provisioning creates a tunnel identity, and the persisted identity
  under `<state dir>/opentunnel` is what makes
  `https://<id>.opentunnel.xyz` stable across restarts. Explicit
  storage root (not the crate's XDG defaults) keeps the identity on
  the correct per-platform state path on Windows.
- Blind TLS: the relay routes by SNI; TLS terminates inside pcms, so
  the relay never sees plaintext or the certificate private key. The
  bearer token is still required for every MCP request; `/health`
  stays unauthenticated exactly as locally.
- Off by default (`[tunnel] enabled = false`). `pcms tunnel enable`
  provisions first (relay unreachable = config untouched, re-running
  resumes), then flips `enabled` in place preserving the rest of
  `conf.toml`; `disable` flips it back and keeps the identity, so
  re-enabling reuses the same address. The GUI Tunnel tab delegates
  to the same CLI commands. Restart is required to apply either way;
  the commands say so when a server is running.
- Serving: `serve` spawns a detached tunnel task (root route `@` to
  the configured local port, all-interfaces binds mapped to
  loopback). Provisioning/connect failures log and retry with
  backoff; the local listener is never blocked or taken down by a
  tunnel failure. Bridge reconnects are handled inside the crate.
- Host allowlist: when a list is configured and the tunnel is
  enabled, the provisioned tunnel hostname is added to the effective
  list (seeded from the persisted identity at startup, refreshed
  after provisioning — this is the `AppState.tunnel_hostname` slot).
  An empty configured list still means protection off; enabling the
  tunnel never turns the allowlist on by itself.
- Self-host escape hatch: `[tunnel] api_url` points the client at a
  self-hosted relay instead of the hosted default. It is validated
  at config load (http/https, host present, no credentials, query,
  or fragment) because it is printed by `tunnel status` and shown in
  the GUI.
- Display surfaces (`tunnel status`, `pcms status`, manager
  snapshot, skills bundle) read only the identity metadata hostname,
  never the relay token or private key beside it.

## Safety model

**Threat model: the bearer token is powerful; how powerful is
configurable.** By default (`[safety.shell] mode = "allowlist"`)
`shell_exec` / `start_process` exec an allowlisted argv directly with
no shell and no metacharacters, `download_file` is SSRF-guarded, and
file-tool writes cannot overwrite pcms's own config/state/binary.
`read_file` / `write_file` can still read and write (outside the
protected dirs) anything the server user can, and the UI tools can
click and type into any window, so the token remains a sensitive
credential. Setting `[safety.shell] mode = "unrestricted"` restores
arbitrary `sh -c` / `cmd.exe /C` execution and makes the token
root-equivalent on the host — an explicit opt-in. There is still no
general sandbox or per-tool permission model beyond these controls.

What the server does protect:

- **Shell allowlist (default):** `[safety.shell] mode = "allowlist"`
  tokenizes `shell_exec` / `start_process` commands (quotes honoured;
  backslash is an escape on Unix but a literal path separator on
  Windows, escaping only `"` and `\` inside double quotes), rejects
  shell metacharacters outside quotes, requires argv[0]'s basename
  in `allowed_commands`, and execs argv directly with the same
  timeout/output-cap/tree-kill machinery. `deny` fails both tools;
  `unrestricted` is the old full-shell behaviour. Internal screenshot
  capture bypasses the user gate via direct argv exec. The default
  `allowed_commands` are platform-native (`default_allowed_commands`
  in `config`): a read-mostly Unix tool list on Unix, and on Windows
  only native `System32` executables (`hostname`, `whoami`, `systeminfo`, `tasklist`, `quser`, `driverquery`, `getmac`, `ipconfig`, `netstat`, `ping`, `where`, `findstr`, `find`, `sort`, `fc`, `tree`) — Unix names and
  `cmd.exe` built-ins (`echo`/`dir`/`type`/`copy`/`del`/`ver`) are
  not executables and cannot run in allowlist mode there. On Windows
  basenames match case-insensitively with `.exe` stripped, so
  `C:\Windows\System32\ping.exe` matches `ping`. An explicit
  `allowed_commands` in `conf.toml` overrides the default on both
  platforms.
- **Tool gating (`safety` module):** `[safety.tools]` deny > allow >
  `[safety] read_only` (read tools: `read_file`, `list_directory`,
  `system_info`, `get_process_output`, `search_files`, `file_stat`,
  `list_processes`, `disk_usage`). Hidden tools are filtered
  from `tools/list` and the dispatch choke point refuses them
  exactly like unknown tools. Names are validated at config load
  against `TOOL_NAMES` in `lib` (pinned to `tool_defs()` by test, so
  `config` need not depend on `tools`).
- **Path policy + self-protection (`safety` module):**
  `[safety.paths]` deny roots win, a non-empty allow list confines
  targets (file tools, download destinations, screenshot save
  paths, explicit working dirs) to its roots, resolved
  component-wise following symlinks (including broken final links)
  and `..` against the real parent. Always on top: writes into the
  config/state dirs, `~/.ssh`, `~/.gnupg`, or onto the running
  binary are refused; reads of `~/.ssh`, `~/.gnupg`, `conf.toml`,
  and the state dir are refused. Sibling prefixes (`state-evil`)
  are allowed; Windows comparison is case-insensitive. Shell
  allowlist argv paths are not path-checked (only `working_dir`),
  and unrestricted shell bypasses path policy, by design.
- **Audit log (`audit` module):** JSONL at `<state dir>/audit.log`
  (size-rotating writer reused), one entry per `tools/call`
  decision/completion with redacted, truncated arguments (file
  contents never logged). Mutating tools append an intent entry
  before dispatch and fail closed on audit write failure; reads
  fail open; denied attempts are recorded. `pcms status` and the
  startup log print the safety posture summary.

- **Authentication:** bearer token on every route except `GET
  /health`, constant-time comparison, `Bearer ` prefix case-sensitive.
  Auth is checked before the Host allowlist (both failing → 401).
- **Failed-auth rate limit + concurrency bound:** after
  `auth_failure_limit` (default 20) failed attempts from one client
  IP inside 60 s, further attempts get 429 until the window passes
  (a success clears the bucket); at most `max_concurrent_requests`
  (default 32) requests run at once, excess gets 503. `/health`
  bypasses both. Tradeoff: behind a tunnel that presents one shared
  source IP, all clients share a single failed-auth bucket, so one
  client's failures can briefly rate-limit the others. Request
  bodies are capped at `max(64 MiB, max_write_bytes * 4/3 + 1 MiB)`
  (413 past it; auth first, so unauthenticated oversize gets 401),
  and tokens under 32 characters are refused at startup and on
  reload.
- **Host allowlist (optional, off by default):**
  `allowed_hosts` in `conf.toml` non-empty rejects Host headers not on
  the list (400 `{"error": "Invalid Host header"}`). Off by default
  because the intended use is a private network where the hostname
  varies.
- **Redaction:** token, home directory, and server directory (the
  state dir) are scrubbed from client-facing errors and logs, capped at
  500 characters. Order matters (home first — it is a prefix of the
  state dir). The token is only redacted when non-empty.
- **Resource caps:** shell timeout, read/write/download byte caps,
  screenshot size caps (see AGENTS.md). `download_file` streams in
  8 KiB chunks, never writes the over-cap chunk, and deletes the
  partial file on the cap path; it never sends an `Authorization`
  header to the download target. Background processes are capped by
  `[safety.process]`: `max_processes` (32, enforced under the
  registry lock after GC), per-stream `output_disk_cap_bytes`
  (10 MiB) and `ttl_secs` (86400) enforced by a 5 s watcher that
  tree-kills identity-verified offenders and drops their entries
  (legacy unverifiable entries are logged, never killed); a bounded
  startup sweep deletes orphaned `pcms-*.out/err.txt` temp files
  older than the TTL. `list_directory` stops at `max_list_entries`
  (10000) / `max_list_depth` (32) and reports `"truncated": true`.
- **UI bounds:** clicks 1–100, move duration 0–30 s, type interval
  0–5 s, type text ≤ 100 KiB, screenshot delay 0–10 s, scroll
  ±10000, all validated (finite, in range; rejected, never clamped)
  before the UI lock/display, with matching schema min/max. UI
  blocking work runs under a 60 s deadline; the thread cannot be
  cancelled, so the action may complete in the background with the
  UI lock held by the closure until it finishes.
- **Download SSRF guard:** `download_file` accepts only http/https
  URLs without credentials, enforces `[safety.download] allowed_hosts`
  when non-empty, and rejects any target resolving to a non-public
  address (loopback/private/link-local/CGNAT/documentation/reserved,
  IPv4-mapped IPv6 classified by the embedded IPv4) unless
  `[safety.network] allow_private = true`. Redirects are followed
  manually (≤20), each hop re-validated and re-resolved, with the
  connection pinned to the validated addresses
  (`resolve_to_addrs`) against DNS rebinding. Validation precedes any
  filesystem creation; errors never echo resolved addresses.
- **Plain HTTP, no TLS:** the server speaks plain HTTP. It is intended
  for a private network behind a strong token — never expose it
  directly to the public internet.
- **`/health` is unauthenticated by design:** it answers liveness
  only (`{"status": "ok", "server": "pcms", "version":
  "0.17.1"}`) and reveals nothing else.
- **Logging discipline:** `server.log` rotates at 10 MiB × 5 backups
  and never contains the token (redaction); command text is logged
  raw, truncated to 200 chars — never put a secret in a command.
  `run.log` (the detached child's stdout/stderr fd) cannot rotate
  mid-run, so `pcms start` rotates it past 10 MiB instead of
  truncating; `pcms logs` tails by seeking from the end (bounded
  backward scan) and follows in 64 KiB chunks, resetting the offset
  when the file shrinks.

What the server deliberately does NOT protect against:

- A token holder under `unrestricted` shell mode running arbitrary
  commands; under any mode, reading/writing files outside the
  protected dirs that the server user can reach, or driving the UI —
  that is the tool set. Allowlisted commands are not a sandbox:
  e.g. `cp`/`mv`/`find` can still touch user files.
- A caller that already has the token exfiltrating it further; token
  custody is the operator's job (`conf.toml` only, 0600, never committed,
  never shared).
- Network-level attackers if the operator exposes the plain-HTTP port
  publicly. The Host allowlist is not a substitute for network
  isolation.

### Decisions recorded

- **Shell allowlist is the default, with a read-mostly list.**
  `mode = "allowlist"` tokenizes and execs directly; the default
  `allowed_commands` excludes network fetchers (SSRF bypass),
  interpreters/shells, and git (hook/config code execution). The
  defaults are platform-native: shipping the Unix list on Windows
  made allowlist mode effectively broken there (no such `.exe`s,
  `cmd.exe` built-ins are not executables, and the tokenizer ate
  backslashes in paths), so Windows defaults to native `System32`
  tools and Windows tokenizing treats backslash as a path
  separator. GUI apps (`notepad`), mutating tools (`taskkill`,
  `robocopy`, `xcopy`, `route`, `arp`), and interactive pagers
  (`more`) stay excluded. `unrestricted` (full shell,
  root-equivalent token) and `deny` are explicit opt-ins.
- **Safety config structure:** one `[safety]` umbrella in
  `conf.toml` (`read_only` plus `network`, `download`, `shell`,
  `kill`, `process`, `tools`, `paths`, `audit` sub-tables),
  unknown keys rejected at every level, every default the safe
  one.
- **Audit fails closed for mutating tools:** the intent entry is
  written before dispatch and the tool does not run if that write
  fails; reads fail open; denied attempts are recorded.
- **Read-deny scope:** reads of `~/.ssh`, `~/.gnupg`, `conf.toml`
  itself, and the state dir are always refused; other config-dir
  files stay readable. Writes additionally refuse the whole
  config dir and the running binary.
- **Windows start-on-login is a Task Scheduler logon task**
  (generated XML, least privilege, restart-on-failure), not a
  Windows service — the server needs the interactive desktop
  session, which a Session 0 service cannot reach.
- **`chrono` deny exception:** `cargo deny` ignores the chrono
  unmaintained advisory (RUSTSEC-2026-0543) because chrono only
  formats locally generated timestamps and never parses untrusted
  input; migration is deferred and the exception is recorded in
  `deny.toml`.
- **Body-limit derivation:** request bodies are capped at
  `max(64 MiB, max_write_bytes * 4/3 + 1 MiB)` so a base64
  `write_file` payload at the write cap still fits (4/3 inflation
  plus JSON slack) while unbounded bodies never buffer.
- **Shared-IP auth limiter:** failed-auth limiting is per client
  IP, so behind a tunnel presenting one shared source IP all
  clients share one bucket and one client's failures can briefly
  rate-limit the others. Accepted tradeoff; `/health` is exempt.

## Runtime files (config + state dirs; nothing in the checkout)

Config dir: Linux `$XDG_CONFIG_HOME/pcms` (else `~/.config/pcms`),
Windows `%APPDATA%\pcms` (legacy `%USERPROFILE%\.config\pcms`
fallback, see decision 8). State dir: Linux `$XDG_STATE_HOME/pcms`
(else `~/.local/state/pcms`), Windows `%LOCALAPPDATA%\pcms`
(`dirs::state_dir()` is `None` on Windows, so the local-data dir is
used).

| File | Contents |
|---|---|
| `<config dir>/conf.toml` | Configuration, including the token (0600, never committed) |
| `<state dir>/server.log` (+ `.1` … `.5`) | App + HTTP-server log, 10 MiB rotation, 5 backups |
| `<state dir>/procs.json` | Background-process registry |
| `<state dir>/procs.tmp` | Transient atomic-write temp file |
| `<state dir>/run.pid` | PID file written by `pcms start` (not the server) |
| `<state dir>/run.log` | Launcher log: the server process's stdout/stderr |
| `<state dir>/opentunnel/<profile>/` | Public-tunnel identity (hostname, certificate, private key, relay token) once provisioned; credential-equivalent |

## What is verified vs explicitly unverified

Verified (implementation work, counts confirmed from the source):

- **262 tests pass: 163 unit + 6 GUI-binary + 18 property + 7
  garbage + 64 integration + 4 stress** (plus 1 ignored manual
  real-binary soak; see TESTING.md). Clippy reports zero warnings
  (`-D warnings`); `cargo fmt --check` is clean. CI runs the same
  suite split per kind, plus Windows build/clippy/fmt,
  `cargo audit` + `cargo deny`, and a coverage report with no
  threshold gate.
- **Live verification with a real MCP client on port 18765** (the
  production port 8765 was never used for testing).
- **All 24 tools** are implemented and listed by `tools/list`;
  integration tests cover auth, host allowlist, shell/files/process/
  download/system tools, registry survival across restart,
  concurrency (`/health` stays fast), the `pcms
  start`/`status`/`stop` cycle, the `pcms rotate-token` full cycle
  (old token 401, new token works, pre-rotation background job still
  tracked, server PID unchanged), and the config-watch reload (token
  swapped with no SIGHUP sent, as on Windows).
- **`pcms-gui` opened on Linux X11** against a scratch config/state
  instance and stayed alive with no startup error; the scratch server
  reported version 0.12.0 on `/health`, and the existing side-by-side
  and production health endpoints remained healthy afterwards.
- Screenshot and input tools are covered only for behaviour that
  needs no display: the exact no-tool error, key-validation errors,
  empty text, and out-of-range coordinates.

Explicitly unverified — do not claim otherwise:

- **Windows runtime: compile-proven, never run.** CI builds and
  clippy-checks the `x86_64-pc-windows-msvc` target on
  `windows-latest` for every change, and the pure builders behind the
  Windows paths (Task Scheduler XML + `schtasks` argv, `taskkill`
  argv, PID identity, path resolution with injected bases) are
  unit-tested on Linux. But no Windows smoke run has been done:
  SendInput batching, per-monitor DPI awareness, virtual-desktop
  geometry, GDI capture, `cmd.exe` shell behaviour, detached start,
  `taskkill` stop, Task Scheduler registration, and the
  `%APPDATA%`/`%LOCALAPPDATA%` path resolution at runtime are intended
  behaviours recorded from the implementation, not verified results,
  until exercised on a real Windows machine.
- **macOS GUI runtime and LaunchAgent firing are unverified.** The
  manager and LaunchAgent plist builder compile in the macOS release
  job and the plist generation is unit-tested, but no Mac run has been
  done.
- **Screenshot capture/resize never exercised live.** No capture tool
  (`scrot`, `gnome-screenshot`, `import`) is installed on the build
  host, so only the no-tool error path has been tested; the capture
  chain, resize, and JPEG encoding have not run.
- **enigo input never driven against a live X server.** Integration
  tests assert validation errors only; no click, keypress, or typed
  text has been delivered to a real display.
- **`pcms enable` / `disable` verified end-to-end in 0.8.0** (live check,
  not an automated test): `pcms init` + `pcms enable` wrote
  `~/.config/systemd/user/pcms.service` with no `EnvironmentFile` and
  no project-directory reference (`WorkingDirectory` is the state dir),
  `systemctl --user is-enabled pcms` reported `enabled` with the service
  loaded but inactive (never started — no `--now`), `pcms disable`
  stopped/disabled it, and the unit file and test config were removed
  afterwards. The service was never started during the check, so
  start-on-login running behaviour is still only exercised by the unit
  content, not by an observed boot/login.
- **`pcms logs` has no automated test** (the
  `start`/`status`/`stop` cycle and the unidentified-responding-
  server `stop`/`restart` refusal are the CLI paths covered by
  integration tests).
