# Changelog

All notable changes to this project will be documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

This file records releases of `pc-control-mcp` from 0.7.0 onward.

## [0.7.0] — 2026-12-01

Initial release.

### Added

- New implementation in Rust: a single server binary, `pcms`,
  built with `cargo build --release`. No interpreter, virtualenv,
  or pip packaging.
- Hand-rolled JSON-RPC 2.0 transport over axum (stateless, JSON responses,
  no sessions), chosen for exact control over the wire format.
- `pcms` CLI (clap) built into the binary — the only launcher — with
  subcommands `start` / `status` /
  `logs` / `stop` / `serve` / `restart` / `enable [--now]` / `disable`.
  With no subcommand it prints help; `pcms --help` lists every subcommand. `pcms start`
  spawns `pcms serve` detached (own process group, PID in
  `.state/run.pid`, stdout/stderr in `.state/run.log`) and polls
  `/health` for ~20 s. `pcms enable` writes a systemd user unit to
  `~/.config/systemd/user/pcms.service` (`ExecStart=<absolute path>
  serve`, `Restart=on-failure`, `RestartSec=5s`), runs
  `systemctl --user daemon-reload` + `enable`, and with `--now` also
  starts the service; `pcms disable` stops and disables it, leaving
  the unit file in place. `pcms` only hints at lingering, never changes
  it (see the README).
- MCP server name and `/health` `server` field are
  `pc-control-mcp`; version `0.7.0` (shown by `/health` and by
  `system_info`'s `server_version` field; `pcms --version` prints
  `pcms 0.7.0`).

### Changed

- The project is `pc-control-mcp`; the binary
  is named `pcms` (not `pc-control-mcp`).
- There is no shell-script launcher: the `pcms` CLI is the only launcher.
  The PID-ownership guard is keyed to the binary: a PID counts as this
  server only if it is alive, its process name is `pcms`, and its command
  line points at this checkout's `pcms` binary. The token checks, port
  checks, health poll, PID handling, and log following behave as
  documented in the README. The foreground mode is `pcms serve` (no
  `foreground`/`fg`/`run` aliases); with no subcommand the binary prints
  help instead of starting the server.
- `pcms start` does **not** build the binary: there is no build step and
  no `.state/deps.stamp`. Build first with `cargo build --release`.

### Removed

- No daemon supervisor: no crash restart, no watch mode,
  no takeover of an unsupervised server, no `.state/daemon.lock`, no
  `daemon.log`. If the server crashes, nothing restarts it — re-run
  `pcms start`.
- No shell-script launcher, no installer (`install.sh`, no systemd unit
  file shipped in the repo), and no Windows autostart: no install step,
  no shipped autostart. The
  server runs only as a temporary background session started by
  `pcms start` unless the user opts in to start-on-login with
  `pcms enable`; a reboot or logout ends it.
- The `REMOTE_PC_MCP_VENV` / `REMOTE_PC_MCP_PYTHON` overrides are not
  recognised: there is no interpreter or virtualenv, so they have no
  effect.

### Compatibility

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
  cross-checked on this Linux host — the mingw cross-compiler
  (`x86_64-w64-mingw32-gcc`) is not installed on the build host, so
  `cargo check --target x86_64-pc-windows-gnu` could not run — and no
  Windows smoke run has been done. The Windows behaviours (SendInput
  batching, per-monitor DPI awareness, virtual-desktop geometry,
  `cmd.exe` shell) are intended behaviours, not verified results for this
  build. See the
  TODO / UNVERIFIED subsection in the README's Windows notes.
- **`pcms enable` / `pcms disable` not yet verified end-to-end.** The
  `systemctl --user` paths (unit write, `daemon-reload`, `enable`,
  `start`, `stop`, `disable`) have not been exercised — no
  `pcms.service` unit has been created or started — so do not treat
  start-on-login as working until it has been run on a host with a
  systemd user session. `pcms` itself never changes linger state; it
  only prints a hint.
- **Linux screenshot tooling absent on the build host.** `scrot`,
  `gnome-screenshot`, and ImageMagick's `import` are not installed on
  this Linux host, so `take_screenshot` on Linux has not been exercised
  here; on a target host one of those tools must be installed.
- **No build or test numbers are claimed for this release.** Build and
  test results belong to the implementation work; this changelog records
  scope and compatibility only.
- Open questions from the implementation spec (invalid
  numeric env values, auth-vs-host-check ordering, `/health` methods,
  `get_process_output` `tail_lines` edge cases, exact JSON-RPC error
  codes for malformed requests) are listed in the README's
  "Open questions" section rather than decided here.
