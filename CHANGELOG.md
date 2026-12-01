# Changelog

All notable changes to this project will be documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

For releases 0.6.2 and earlier, see the original project's changelog at
[raghibrm/remote-pc-mcp](https://github.com/raghibrm/remote-pc-mcp)
(`CHANGELOG.md` in that repository). This file records the Rust remake
from 0.7.0 onward.

## [0.7.0] — 2026-12-01

Rust remake of `remote-pc-mcp` 0.6.2.

### Added

- New implementation in Rust: a single server binary, `pc-control-mcp`,
  built with `cargo build --release`. No Python interpreter, virtualenv,
  or pip packaging.
- Hand-rolled JSON-RPC 2.0 transport over axum (stateless, JSON responses,
  no sessions), chosen for exact control over the wire format to match the
  Python FastMCP server.
- `run.sh` as the only launcher, with `start` (default) / `status` /
  `stop` / `restart` / `logs` / `foreground` / `--help`. The `start` and
  `foreground` commands build the release binary when the build inputs
  changed or the binary is missing, using a stamp file at
  `.state/deps.stamp` (hash of `Cargo.toml` + `Cargo.lock`).
- MCP server name and `/health` `server` field renamed to
  `pc-control-mcp`; version `0.7.0` (reported by `/health` and by
  `system_info`'s `server_version` field).

### Changed

- Project and binary renamed from `remote-pc-mcp` to `pc-control-mcp`.
- `run.sh` ownership checks re-keyed from the Python interpreter /
  `server.py` to the Rust binary, and the dependency step changed from
  venv/pip to `cargo build --release`. The token checks, port checks,
  health poll, PID handling, and log following keep the original
  behaviour.

### Removed

- The daemon supervisor (`daemon.py`): no crash restart, no watch mode,
  no takeover of an unsupervised server, no `.state/daemon.lock`, no
  `daemon.log`. If the server crashes, nothing restarts it — re-run
  `./run.sh start`.
- The installer (`install.sh`, systemd user unit) and Windows autostart:
  no install step, no autostart, no `--linger`, no `--uninstall` path.
  The server runs only as a temporary background session started by
  `run.sh`; a reboot or logout ends it.
- The `remote-pc-mcp` / `remote-pc-mcp-daemon` console scripts, the
  `REMOTE_PC_MCP_VENV` / `REMOTE_PC_MCP_PYTHON` overrides, and the
  tkinter runtime check (no pyautogui dependency).

### Preserved (drop-in compatibility with remote-pc-mcp 0.6.2)

- All 15 MCP tools with the same names, parameters, defaults, and return
  shapes: `shell_exec`, `read_file`, `write_file`, `list_directory`,
  `system_info`, `start_process`, `get_process_output`, `kill_process`,
  `download_file`, `take_screenshot`, `click`, `move_mouse`, `type_text`,
  `press_key`, `scroll`.
- All `REMOTE_PC_MCP_*` environment variable names and defaults,
  including the resource caps and the screen limits
  (`REMOTE_PC_MCP_SCREEN_MAX_EDGE`, `REMOTE_PC_MCP_SCREEN_MAX_PIXELS`,
  `0` disables).
- Auth: bearer token required at startup, constant-time comparison,
  `/health` the only unauthenticated route, HTTP 401
  `{"error": "Unauthorized"}` otherwise; DNS-rebinding protection off by
  default, opt-in via `REMOTE_PC_MCP_ALLOWED_HOSTS`.
- Error sanitisation (home directory → `~`, app directory →
  `<server-dir>`, token → `<token>`, 500-character cap) and the
  unsanitised-success-data behaviour.
- The process registry (`.state/procs.json`): atomic persistence via
  `.tmp` + rename, startup garbage collection, reap-after-read, and the
  exit-code rule (knowable only while the same server process holds the
  job).
- The screen-space math (screenshot sizing, image-to-desktop coordinate
  mapping, round-half-to-even) and the Windows keyboard event builders.
- The listener rebind backoff (2, 5, 10, 30, 60 s, reset after 300 s of
  uptime) for transient listener errors.
- `shell_exec` timeout clamping and whole-process-tree kill on timeout;
  `kill_process` tracked-tree vs. untracked-single semantics;
  `download_file` streaming cap with abort and partial-file deletion and
  no `Authorization` forwarding; `take_screenshot` delay cap of 10 s.

### Known limitations / unverified

- **Windows target not yet verified.** The Windows build has not been
  cross-checked on this Linux host — the implementation agent's
  `cargo check --target x86_64-pc-windows-gnu` result is still pending —
  and no Windows smoke run has been done. The Windows behaviours
  (SendInput batching, per-monitor DPI awareness, virtual-desktop
  geometry, `cmd.exe` shell) are requirements carried over from the
  Python original, not verified results for this build. See the
  TODO / UNVERIFIED subsection in the README's Windows notes.
- **Linux screenshot tooling absent on the build host.** `scrot`,
  `gnome-screenshot`, and ImageMagick's `import` are not installed on
  this Linux host, so `take_screenshot` on Linux has not been exercised
  here; on a target host one of those tools must be installed.
- **No build or test numbers are claimed for this release.** Build and
  test results belong to the implementation work; this changelog records
  scope and compatibility only.
- Open questions carried over from the implementation spec (invalid
  numeric env values, auth-vs-host-check ordering, `/health` methods,
  `get_process_output` `tail_lines` edge cases, exact JSON-RPC error
  codes for malformed requests) are listed in the README's
  "Open questions" section rather than decided here.
