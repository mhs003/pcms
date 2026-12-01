# pc-control-mcp

Expose one PC's capabilities — shell, filesystem, background processes,
system stats, screenshots, UI control, and file transfer — to **any MCP
client** (Claude Desktop, Claude Code, Cursor, Cline, Continue, Windsurf,
custom agents — anything that speaks the
[Model Context Protocol](https://modelcontextprotocol.io)) over streamable
HTTP.

`pc-control-mcp` is a Rust remake of
[raghibrm/remote-pc-mcp](https://github.com/raghibrm/remote-pc-mcp)
(v0.6.2, Python). It is a drop-in replacement for that server: the same 15
MCP tool names, the same `REMOTE_PC_MCP_*` environment variables, the same
`/health` shape, and the same protocol behaviour — reimplemented as a single
Rust binary with no Python, no daemon, no installer, and no autostart.
`run.sh` is the only launcher, and it starts a temporary server: a reboot
or logout ends it, and if the server crashes nothing restarts it — you
re-run `./run.sh start`.

> ⚠️ **`shell_exec` runs arbitrary commands on the host as the user that
> started the server.** The bearer token is a root-equivalent credential.
> See [Security](#security) before exposing the server. Intended for
> tailnet/LAN use behind a strong token — never expose it directly to the
> public internet.

## What changed vs. the original — and what stayed the same

**Changed**

- Language: Python → Rust. The server is a single binary,
  `pc-control-mcp`, built with `cargo build --release`. There is no Python
  interpreter, no virtualenv, and no pip packaging.
- Names: project and binary `remote-pc-mcp` → `pc-control-mcp`; MCP server
  name and the `/health` `server` field are now `pc-control-mcp`; version
  is `0.7.0`.
- Launcher: the daemon (`daemon.py`), `install.sh` / systemd unit, Windows
  autostart, and the `remote-pc-mcp` / `remote-pc-mcp-daemon` console
  scripts are gone. The **only** launcher is `run.sh`, and it starts a
  temporary background server — no install step, no autostart, no crash
  restart. See [Running the server](#running-the-server).
- Transport implementation: hand-rolled JSON-RPC 2.0 over
  [axum](https://github.com/tokio-rs/axum) (stateless, JSON responses, no
  sessions), chosen for exact control over the wire format to match the
  Python FastMCP server. The Python server used the MCP SDK's streamable
  HTTP app; the wire behaviour is the same.

**Stayed identical (drop-in compatibility)**

- All 15 tool names, parameter names, types, defaults, and return shapes.
- All `REMOTE_PC_MCP_*` environment variable names and defaults.
- Auth: `Authorization: Bearer <token>` on every route except `/health`,
  constant-time comparison, HTTP 401 `{"error": "Unauthorized"}` otherwise.
- `/health` response shape: `{"status": "ok", "server": "pc-control-mcp",
  "version": "0.7.0"}` (server name and version are the renamed values).
- Error sanitisation (token / home directory / app directory redaction,
  500-character cap) and every resource cap and default.
- The process registry (`.state/procs.json`), its atomic persistence,
  startup garbage collection, and reap-after-read behaviour.
- The screen-space math (screenshot sizing and image-to-desktop coordinate
  mapping) and the Windows keyboard event builders.
- Default bind `0.0.0.0`, default port `8765`.

## Tools

| Tool | Group | Description |
|------|-------|-------------|
| `shell_exec` | Shell | Run a shell command — returns stdout, stderr, exit code |
| `read_file` | Files | Read a file as text or base64 (binary fallback) |
| `write_file` | Files | Write text or binary content to a file |
| `list_directory` | Files | List files and directories, optionally recursive |
| `system_info` | System | OS, CPU, RAM, and GPU stats (NVIDIA GPUs via `nvidia-smi`; absent on non-GPU hosts) |
| `start_process` | Processes | Start a long-running command in the background — returns a PID |
| `get_process_output` | Processes | Poll stdout/stderr of a background process by PID, plus its exit code once it ends |
| `kill_process` | Processes | Terminate a process by PID |
| `download_file` | Download | Download a URL directly to this machine |
| `take_screenshot` | Screenshot | Capture the whole desktop, every monitor, as an image sized for a vision model |
| `click` | Input | Click at `(x, y)` in the screenshot — left / right / middle, single or multi-click |
| `move_mouse` | Input | Move the cursor to `(x, y)` in the screenshot, optionally animated |
| `type_text` | Input | Type a string into the focused window |
| `press_key` | Input | Press a single key or hotkey combo (e.g. `enter`, `f11`, `ctrl+c`, `win+d`) |
| `scroll` | Input | Scroll the mouse wheel up or down, optionally at a specific point |

Tool-call details (parameter defaults, exact return shapes, error cases)
follow the Python original's behaviour; see the per-tool notes in
[Protocol and compatibility](#protocol-and-compatibility) and
[Security](#security) for the behaviours that matter most to callers.

### Screen coordinates

`take_screenshot` shrinks the desktop to at most
`REMOTE_PC_MCP_SCREEN_MAX_EDGE` pixels on the long edge and
`REMOTE_PC_MCP_SCREEN_MAX_PIXELS` in total (defaults `1568` and `1150000`,
matching the Claude API's standard image limits, so the client does not
shrink it again). It returns a JPEG image plus a JSON block with the image
size, the scale, the desktop's geometry, and the path of the
full-resolution PNG on the host.

`click`, `move_mouse`, and `scroll` take `(x, y)` in that image's pixels,
counted from the image's top-left corner. The server maps each point back
to the real desktop, including monitors left of or above the primary one,
which have negative desktop coordinates. Each call also returns the
`desktop_x`, `desktop_y` it used. The mapping depends only on the
desktop's current size, so a client can click without taking a screenshot
first, as long as it uses the same image size. Set both limits to `0` for a
full-resolution image, one pixel per desktop pixel. Coordinates outside the
current image are rejected with an error like
`ValueError: (100000, 0) is outside the 1568x630 screenshot`.

## Requirements

- Rust stable toolchain via [rustup](https://rustup.rs/) (`cargo` must be
  on `PATH`). No Python is needed.
- Linux or Windows 10/11. The screenshot / mouse / keyboard tools require
  an interactive desktop session (see [UI-driving tools](#ui-driving-tools)).

## Setup

```bash
git clone <this-repo>
cd pc-control-mcp
cp .env.example .env
```

Set a strong token in `.env`:

```
REMOTE_PC_MCP_TOKEN=your-long-random-token-here
```

Generate one:

```bash
# Linux / macOS
openssl rand -hex 32

# Windows (PowerShell)
python -c "import secrets; print(secrets.token_hex(32))"
```

`.env` is loaded once at startup; changing it requires a restart. A
variable already present in the process environment wins over `.env`, and
a missing `.env` file is silently ignored. **Never commit a real token:**
`.env` is git-ignored.

If the token is unset or empty, the server refuses to start. Note the
split of responsibilities: the server itself refuses only an empty/missing
token; `run.sh` additionally refuses the `.env.example` placeholder value
`change-me-to-a-long-random-string` — a direct binary launch with the
placeholder token would serve traffic, so always use `run.sh` (or set a
real token).

## Running the server

### Temporary server only

There is **no install step, no autostart, and no supervisor**. The server
runs as a detached background session started by `run.sh`:

- A reboot or logout ends it. There is no systemd unit, no Startup-folder
  shortcut, and no daemon watching it.
- **If the server crashes, nothing restarts it.** `run.sh start`'s health
  poll reports the failure; you re-run `./run.sh start` yourself.
- A clean stop (SIGTERM/SIGINT, or `./run.sh stop`) exits with code 0 and
  is not restarted either.

### `run.sh` commands

`run.sh` is the only launcher. With no argument it starts the server.

| Command | Aliases | What it does |
|---------|---------|--------------|
| `start` | `up`, *(no argument)* | Build if needed (see below), check the token, refuse to start a second instance, launch the server detached in the background, then poll `/health` for ~20 s. On success it prints the PID, the URL, and the `logs` / `status` / `stop` hints, plus a reminder that this is not installed as a service. On failure it prints `ERROR: server did not come up.`, the last 20 lines of `.state/run.log` if any, stops the process if it is still alive, removes the PID file, and exits 1. |
| `status` | — | Reports whether the server started by this checkout is running (PID file + `/health`), is present but unhealthy, is responding but was not started by `run.sh`, or is stopped. Exit codes: `0` running/responding, `1` process exists but `/health` is not responding, `3` stopped. |
| `stop` | `down`, `kill` | Stops the server started from this checkout: SIGTERM to the whole process group, up to 10 s grace, then SIGKILL to any stragglers (announced on stderr). Prints `already stopped` and exits 0 when nothing is running. Never checks `/health` or the token. |
| `restart` | — | `stop` followed by `start`, sequentially. Restarting from stopped still starts. |
| `logs` | — | Follows the last 100 lines of `.state/run.log` (launcher log) and `server.log` (application log), if they exist; exits 1 with a hint to start the server if neither exists. |
| `foreground` | `fg`, `run` | Build if needed, check the token, then run the server in the foreground (the script process becomes the server; Ctrl-C stops it). No PID file, no health poll, no already-running or port-in-use check. |
| `--help` | `-h`, `help` | Print usage, exit 0. |
| anything else | — | `Unknown command: <arg>` to stderr, then usage to stderr, exit 2. |

Notes on `start`:

- Before launching, `run.sh` ensures the release binary exists, rebuilding
  with `cargo build --release` when the build inputs changed or the binary
  is missing. It records a hash of `Cargo.toml` + `Cargo.lock` in
  `.state/deps.stamp` and skips the build when the stamp matches and the
  binary exists. A failed build fails the command with an `ERROR: ...`
  message on stderr and a nonzero exit, before any token/port checks that
  depend on a runnable binary.
- If a server PID from this checkout exists and `/health` answers, `start`
  prints that it is already running and exits 0 without starting another.
  If that PID exists but `/health` does not answer, `start` refuses with an
  error telling you to run `./run.sh stop` first — it will not start a
  second instance while a same-checkout PID exists but is unhealthy.
- If no PID from this checkout exists but `/health` already answers, `start`
  reports that a server is already responding (not started by this script)
  and exits 0 without starting or killing anything.
- If the port is in use by anything else, `start` fails with an error
  naming the configured port.
- Running any `run.sh` command creates `.state/` if it does not exist —
  even `./run.sh --help`.

### Verify it is up

```bash
curl http://localhost:18765/health
# {"status":"ok","server":"pc-control-mcp","version":"0.7.0"}
```

(The example uses port `18765`; the default port is `8765`. Substitute your
configured `REMOTE_PC_MCP_PORT`.)

### Direct run (developers)

For a one-off run with visible console output and no launcher:

```bash
cargo run --release
# or, after building:
./target/release/pc-control-mcp
```

Configuration is via env / `.env` only; the binary takes no arguments.
The app directory is the directory it is started from, unless
`REMOTE_PC_MCP_HOME` is set (under `run.sh` it is the checkout root).

## Adding to your MCP client

Most MCP clients use the same JSON schema; the file just lives in different
places. Example (port `18765` is an example; the default is `8765`):

```json
{
  "mcpServers": {
    "pc-control": {
      "type": "http",
      "url": "http://YOUR_PC_IP_OR_HOSTNAME:18765/mcp",
      "headers": {
        "Authorization": "Bearer your-long-random-token-here"
      }
    }
  }
}
```

Where to put it:

| Client | Config file |
|--------|-------------|
| Claude Code | `.mcp.json` in the project root (or `~/.claude.json` for user-wide) |
| Claude Desktop | `claude_desktop_config.json` (Settings → Developer → Edit Config) |
| Cursor | `.cursor/mcp.json` |
| Cline / Continue / Windsurf | each has its own MCP servers panel — paste the JSON there |
| Custom agents | wherever your agent reads MCP server definitions |

For Tailscale users, the magic-DNS hostname works in the URL:

```json
"url": "http://your-pc.tail12345.ts.net:18765/mcp"
```

Restart (or reload) your client. The tools appear automatically. The
`"pc-control"` key is just a label — pick whatever name you want.

**MCP client says tools are missing after a server restart?** The
streamable HTTP transport is designed so a restart does not brick clients,
but the client still has to issue a request to notice the new server.
First fix: invoke any tool from this server (e.g. ask your agent to run
`system_info`) — the client will retry the connection. If that fails,
reconnect the MCP server in your client (Claude Code: `/mcp`; Cursor:
refresh in MCP panel) or restart the client.

## Configuration

All env vars are optional except `REMOTE_PC_MCP_TOKEN`. `.env` is loaded
once at startup; changing `.env` requires a restart.

| Var | Default | Description |
|-----|---------|-------------|
| `REMOTE_PC_MCP_TOKEN` | _(required)_ | Bearer token clients must present. Empty/unset → the server refuses to start. No format, length, or strength check is performed by the server; any non-empty string is accepted. |
| `REMOTE_PC_MCP_HOST` | `0.0.0.0` | Bind address. `0.0.0.0` = all interfaces. Set to a Tailscale/LAN IP to restrict reach. |
| `REMOTE_PC_MCP_PORT` | `8765` | Listen port. |
| `REMOTE_PC_MCP_ALLOWED_HOSTS` | _(empty)_ | Comma-separated allowlist for DNS-rebinding (Host-header) protection. Empty disables it (default). See [Security](#security). |
| `REMOTE_PC_MCP_MAX_SHELL_TIMEOUT` | `600` (s) | Hard cap on a `shell_exec` `timeout` argument. |
| `REMOTE_PC_MCP_MAX_READ_BYTES` | `52428800` (50 MiB) | `read_file` size cap in bytes. |
| `REMOTE_PC_MCP_MAX_WRITE_BYTES` | `52428800` (50 MiB) | `write_file` content cap in bytes. |
| `REMOTE_PC_MCP_MAX_DOWNLOAD_BYTES` | `2147483648` (2 GiB) | `download_file` size cap in bytes. |
| `REMOTE_PC_MCP_SCREEN_MAX_EDGE` | `1568` (px) | Longest edge of the `take_screenshot` image. `0` disables this limit. |
| `REMOTE_PC_MCP_SCREEN_MAX_PIXELS` | `1150000` | Total pixels of the `take_screenshot` image. `0` disables this limit. |
| `REMOTE_PC_MCP_HOME` | _(unset → working directory)_ | App directory (`.env`, `server.log`, `.state/`). Set by `run.sh` to the checkout root. Empty counts as unset. |

Not used in this remake: `REMOTE_PC_MCP_VENV` and
`REMOTE_PC_MCP_PYTHON` were Python `run.sh` overrides in the original and
are dropped — there is no Python interpreter or virtualenv. (The Rust
`run.sh` build step is driven by `cargo`; see
[run.sh commands](#runsh-commands).)

## Protocol and compatibility

- **Transport:** MCP Streamable HTTP on `POST /mcp`. Stateless: every
  request is self-contained, the server keeps no in-memory session, and a
  client or server restart does not brick the client — after a restart the
  next call just works. Responses are single JSON payloads, never
  server-sent-event streams. Clients send
  `Accept: application/json, text/event-stream` and
  `Content-Type: application/json`.
- **JSON-RPC methods:** `initialize` (handshake), `tools/list` (the 15
  tools with their JSON schemas), `tools/call` (invoke one tool by name
  with `arguments`), `ping` (liveness), and `notifications/initialized`
  (accepted and ignored).
- **Results:** the 14 dict-returning tools return structured content (the
  dict as JSON). `take_screenshot` is the exception: it returns content
  blocks — one JPEG image block plus one JSON text block — and a plain
  `{"error": ...}` dict on error, so clients must handle both shapes.
- **Errors:** a tool that returns `{"error": "..."}` is a *successful*
  JSON-RPC call whose structured content carries the error. Tools almost
  never raise to the protocol layer; the known exception is `shell_exec`
  with a nonexistent `working_dir`, which fails at the protocol level
  (the process-spawn error propagates out of the tool) instead of
  returning an `{"error": ...}` dict.
- **Auth on the wire:** every request except `GET /health` must carry
  `Authorization: Bearer <token>` (see [Security](#security)).
- **`/health`:** `GET /health`, no authentication, HTTP 200,
  `Content-Type: application/json`, body exactly
  `{"status": "ok", "server": "pc-control-mcp", "version": "0.7.0"}`.
  It is the sole readiness signal used by `run.sh`. Note the renames:
  the original returned `"server": "remote-pc-mcp"` and `"version":
  "0.6.2"`.
- **No TLS** in the server itself; TLS is expected from a reverse proxy if
  ever needed. The server binds one listener.
- **`system_info`** reports `"server_version": "0.7.0"`.

## Architecture

Single-binary crate. The library is organised by concern:

| Module | Responsibility |
|--------|---------------|
| `config` | Environment / `.env` loading, defaults, app-directory resolution |
| `auth` | Bearer-token check (constant-time compare), `/health` exemption |
| `redact` | Error sanitisation: home → `~`, app dir → `<server-dir>`, token → `<token>`, 500-char cap |
| `logging` | `server.log` setup (rotation, format) and the app log call sites |
| `screen` | Pure screen-space math: screenshot scale / image size / image-to-desktop mapping |
| `keys` | Pure keyboard event builders (text and combos) plus the Windows SendInput sender |
| `process_registry` | `.state/procs.json`: atomic persistence, startup GC, reap-after-read |
| `mcp` | Hand-rolled JSON-RPC 2.0 transport over axum (stateless, JSON responses) |
| `tools/` | One module per tool family: shell, files, processes, system, download, screenshot, input |
| `server` | `main()`: startup checks, registry GC, listener with rebind backoff, graceful shutdown |

Rules that matter:

- **Blocking work runs off the request path** (Rust: `spawn_blocking`),
  so a slow tool — e.g. `system_info`, whose CPU sample blocks for 1 s —
  never stalls `/health` or other tools.
- **One async `Mutex` serialises the five UI tools** (`click`,
  `move_mouse`, `type_text`, `press_key`, `scroll`): at most one of them
  executes its input actions at a time, so keystrokes from two clients
  cannot interleave. Coordinate mapping happens outside the lock.
- **`screen` and `keys` are pure and testable:** the scale / image-size /
  coordinate-mapping formulas and the text/combo event builders depend only
  on their inputs, with no display access, and are covered by unit tests.
  The screenshot resize uses round-half-to-even, matching Python's
  `round()`.
- **Windows-only code is `cfg`-gated:** the SendInput sender, per-monitor
  DPI-awareness setup, and virtual-desktop geometry live behind Windows
  cfg gates; the Linux paths use the platform's screenshot/input
  mechanisms instead.
- **Startup order:** token check → process-registry garbage collection →
  startup log line → serve. A missing token still creates `.state/` and
  `server.log` as side effects but never opens a listener.
- **Runtime files** (all under the app directory, i.e. the checkout root
  under `run.sh`):
  - `.env` — configuration
  - `server.log` — application + HTTP-server log (10 MiB rotation,
    5 backups)
  - `.state/procs.json` — background-process registry
  - `.state/procs.tmp` — transient atomic-write temp file
  - `.state/run.pid` — `run.sh` PID file (written by `run.sh`, not the server)
  - `.state/run.log` — `run.sh` launcher log (written by `run.sh`, not the server)
  - `.state/deps.stamp` — `run.sh` build stamp

## Security

Read this before exposing the server. `shell_exec` runs **any command**
on the host as the user that started the server, so the bearer token is a
root-equivalent credential.

- **Token required at startup.** If `REMOTE_PC_MCP_TOKEN` is unset or
  empty, the server exits with an error and never opens a listener.
  Generate a 32-byte hex token (`openssl rand -hex 32`), store it only in
  `.env` (git-ignored), and treat it like a password. `.env` is never
  committed; never share a real token.
- **Constant-time comparison.** The presented token is compared with the
  configured token in constant time. The header must start with exactly
  `Bearer ` (capital B, one trailing space); anything else — missing
  header, `Basic ...`, lowercase `bearer ...`, `Bearer` with no token — is
  rejected. There is no other auth mechanism, no per-tool authorisation, no
  rate limiting, and no token rotation. Any client with the token can call
  any tool.
- **`/health` is the only unauthenticated route.** Only the exact path
  `/health` is exempt (`/health?x=1` is exempt; `/health/` is not).
  Everything else — `/mcp`, unknown paths, any method — requires auth.
- **401 otherwise.** A missing header, wrong scheme, or wrong token all
  return the same response: HTTP 401, JSON body exactly
  `{"error": "Unauthorized"}`. The server does not distinguish the cases.
  A request with no/invalid auth never reaches the MCP layer.
- **No token leakage in responses or logs.** Error strings returned to
  clients are sanitised: the home directory path is replaced with `~`, the
  app directory with `<server-dir>`, and the bearer token with `<token>`,
  in that order, then truncated to 500 characters. The log lines for
  `shell_exec` / `start_process` / `kill_process` record the command
  truncated to 200 characters, never the token. Note the limit of this:
  *success data is returned verbatim and unsanitised* — `shell_exec`
  stdout/stderr, `read_file` content, and `get_process_output` tails may
  contain the token, home path, or app path if the command or file does.
  Only error strings are sanitised.
- **Resource caps** (all overridable via env; see
  [Configuration](#configuration)):

  | Cap | Env var | Default | Applies to |
  |-----|---------|---------|-----------|
  | Shell timeout | `REMOTE_PC_MCP_MAX_SHELL_TIMEOUT` | `600` s | `shell_exec` `timeout` argument is clamped to `min(max(1, timeout), cap)`; 0/negative becomes 1 s |
  | Read size | `REMOTE_PC_MCP_MAX_READ_BYTES` | `52428800` (50 MiB) | `read_file`; size checked before reading |
  | Write size | `REMOTE_PC_MCP_MAX_WRITE_BYTES` | `52428800` (50 MiB) | `write_file`; checked on the encoded bytes before any write |
  | Download size | `REMOTE_PC_MCP_MAX_DOWNLOAD_BYTES` | `2147483648` (2 GiB) | `download_file`; enforced incrementally while streaming |
  | Screenshot long edge | `REMOTE_PC_MCP_SCREEN_MAX_EDGE` | `1568` px | `take_screenshot` image size; `0` disables the limit |
  | Screenshot total pixels | `REMOTE_PC_MCP_SCREEN_MAX_PIXELS` | `1150000` | `take_screenshot` image size; `0` disables the limit |

- **DNS-rebinding protection is OFF by default**, opt-in via
  `REMOTE_PC_MCP_ALLOWED_HOSTS` (comma-separated allowlist, used for both
  allowed hosts and allowed origins when set). Rationale: the bearer token
  is the protection on a tailnet/LAN; DNS rebinding is the wrong threat
  model there, and the protection's default-on behaviour previously broke
  tailnet access with `400 "Invalid Host header"`. With the allowlist empty,
  any `Host` header is accepted, including Tailscale IPs, LAN hostnames,
  and arbitrary foreign hostnames. Set the allowlist only if you want the
  Host check on.
- **`shell_exec` timeout kills the whole process tree.** On timeout the
  command returns `{"stdout": "", "stderr": "Timed out", "exit_code": -1,
  "timed_out": true}` (partial output is discarded) and all descendants are
  killed first, then the parent, so a shell's grandchildren do not survive.
- **`kill_process`: tracked tree vs. untracked single.** A PID started via
  `start_process` is killed as a whole job tree (all descendants,
  deepest first, then the process itself). Any other PID is killed alone,
  never its children. In both cases: SIGTERM, wait up to 5 s, then SIGKILL
  any survivors (`force_killed: true` iff the SIGKILL path was needed).
- **`download_file`: streaming cap, abort, partial delete, no credential
  forwarding.** The body is streamed in 8,192-byte chunks; if the running
  byte count exceeds the cap, the file is closed and deleted and the call
  returns `Download exceeded <max> bytes; aborted`. The request carries no
  `Authorization` header — the server's bearer token is never sent to the
  download target, and no credentials of any kind are attached. Note the
  asymmetry: only the cap path deletes the partial file; any other
  mid-download failure leaves the partially written file on disk.
- **File size checks happen before I/O.** `read_file` stats the file before
  reading; `write_file` checks the encoded byte length before creating
  parent directories or writing. `read_file` falls back to base64 for
  binary content that fails UTF-8 decoding.
- **Screenshot limits.** `take_screenshot`'s `delay` is capped at 10 s
  (a larger value waits 10 s, it is not rejected), and the image is resized
  to the screen caps above (JPEG quality 80).
- **`type_text` pacing.** Characters are typed 10 ms apart by default
  (`interval` defaults to `0.01`), because a fast burst loses characters
  in some Windows apps; `interval=0` sends one burst. On Windows every
  character — accents, dashes, emoji — is typed as itself via Unicode key
  events, with no Shift involved.
- **`press_key` atomic batch on Windows.** A whole combo (e.g. `ctrl+c`)
  is sent as one SendInput batch, so no other input can land between the
  modifier going down and the modified key.
- **Process registry: atomic persistence, startup GC, reap-after-read.**
  The registry is saved by writing `.state/procs.tmp` and renaming it over
  `.state/procs.json`, so a crash mid-save leaves the previous registry
  intact. At startup, entries for dead processes are dropped and their temp
  files deleted. `get_process_output` returns a finished job's final output
  once, then drops the entry — the next poll for that PID reports it as
  not tracked. A job's exit code is only knowable while the same server
  process holds it; after a server restart the job is still tracked and its
  output still readable, but `exit_code` is `null` forever.
- **Listener rebind backoff.** If the running listener dies with a
  transient OS error (e.g. a Tailscale interface briefly losing its bound
  IP), the server does not exit: it logs the error and rebinds after a
  backoff of 2, 5, 10, 30, then 60 seconds, resetting to 2 s after the
  server has run for at least 300 s. Any other crash ends the process, and
  nothing restarts it — re-run `./run.sh start`.
- **Network posture.** Never expose the server to the public internet
  without TLS and a reverse proxy (nginx, Caddy, Cloudflare Tunnel). Use
  Tailscale (strongly recommended): bind to your Tailscale IP (set
  `REMOTE_PC_MCP_HOST=100.x.x.x` in `.env`) so the listener is only
  reachable from devices in your tailnet. LAN-only deployments with
  `REMOTE_PC_MCP_HOST=0.0.0.0` are reasonable if you trust every device on
  the LAN and have a strong token; do not do this on an untrusted network.

### UI-driving tools

`take_screenshot`, `click`, `move_mouse`, `type_text`, `press_key`, and
`scroll` require an **interactive desktop session**:

- **Windows**: a user must be logged in and the screen unlocked. A service
  running under Session 0 cannot reach the desktop.
- **Linux**: needs an X11 or Wayland session. For screenshots specifically,
  install `scrot`, `gnome-screenshot`, or ImageMagick's `import` — the
  server tries them in that order (`scrot`, then `gnome-screenshot -f`,
  then `import -window root`), each with a 10 s timeout. If none works:
  `{"error": "No screenshot tool found. On Linux install scrot: sudo apt install scrot"}`.

## Windows notes

### TODO / UNVERIFIED — Windows build not yet verified on this Linux host

> **Status: the Windows behaviour described below is the intended
> behaviour carried over from the Python original; it has NOT been
> verified for the Rust build. Windows build not yet verified on this
> Linux host — see [CHANGELOG.md](CHANGELOG.md). Do not treat this
> section as a claim that the Windows build works.**

What is expected to work, once verified (carried over from the Python
original):

- Keyboard input via Win32 `SendInput`, sent as one batch per
  `press_key` combo and per `type_text` character (or one batch for the
  whole string when `interval <= 0`), with Unicode events for text so
  accents, dashes, and emoji type as themselves.
- Per-monitor DPI awareness (v2, falling back to v1): screenshots and
  cursor movement use true physical pixels on every monitor, including
  monitors scaled differently from the system DPI.
- Virtual-desktop geometry from `GetSystemMetrics`, including monitors
  left of / above the primary one (negative `left` / `top`).
- Shell commands via `cmd.exe` (`shell_exec`, `start_process`).
- Screenshot capture of the whole virtual desktop; the wheel amount for
  `scroll` is scaled by 120 (`WHEEL_DELTA`) per notch on Windows.

What is NOT verified:

- The Windows target has not been cross-checked on this Linux host
  (`cargo check --target x86_64-pc-windows-gnu` result is pending from
  the implementation work). Until that check and a Windows smoke run pass,
  treat all Windows behaviour above as unverified.
- The known Python behaviour preserved here — per-monitor DPI awareness
  as described above — is a requirement carried over from the original,
  not a verified result for this build.

## Logs and troubleshooting

Two log files in the app directory:

| File | What's in it | Rotation |
|------|--------------|----------|
| `server.log` | App events + HTTP-server startup/access logs | 10 MiB × 5 |
| `.state/run.log` | Launcher log — the server process's stdout/stderr (written by `run.sh`) | — |

There is no `daemon.log`: the daemon was dropped with the supervisor
(see [CHANGELOG.md](CHANGELOG.md)).

**Server isn't responding?**

```bash
# Is the listener up locally? (example port 18765; default 8765)
curl http://localhost:18765/health

# What does the launcher log say?
./run.sh logs
```

**Token missing / placeholder?** `./run.sh start` refuses with an error
telling you to copy `.env.example` to `.env` and fill it in, or that the
token is still the placeholder and to generate a real one with
`openssl rand -hex 32`. A direct binary launch with a missing token exits
with `ERROR: REMOTE_PC_MCP_TOKEN not set. Copy .env.example → .env and
fill it in.` — but a direct launch does *not* refuse the placeholder, so
prefer `run.sh`.

**Port in use?** `./run.sh start` fails with an error naming the
configured port. Stop whatever is listening on it (or change
`REMOTE_PC_MCP_PORT` in `.env`), then start again. Note the server itself
retries a failed listener with backoff (see [Security](#security)), so a
port clash can also surface as repeated rebind attempts in `server.log`.

**Server process exists but `/health` is dead?** `./run.sh status`
reports `process <pid> exists but /health is not responding` (exit 1).
`./run.sh start` will refuse to start a second instance while that PID
exists — run `./run.sh stop` first, then start again.

**No screenshot tool on Linux?** Install one of `scrot`,
`gnome-screenshot`, or ImageMagick (`sudo apt install scrot` is the
easiest) on the host, then retry `take_screenshot`. The server does not
bundle a capture tool.

**`/health` slow?** It should not happen: blocking tool work runs off the
request path, so `/health` stays responsive while a slow tool runs. If
`/health` is slow or unresponsive, check `server.log` and file an issue —
include the log lines around the slow request.

## Open questions (carried over from the spec)

A few behaviours were not pinned down by the Python original and are
recorded as open rather than guessed at here:

- Whether a non-numeric `REMOTE_PC_MCP_PORT` / cap / screen-limit value
  fails startup with a friendly message (the Python server crashed with an
  uncaught `ValueError` traceback).
- Whether a request that fails *both* the bearer check and the Host
  allowlist sees 401 or 400.
- Whether `/health` answers methods other than GET.
- `get_process_output` edge cases for `tail_lines` of 0 or negative.
- The exact JSON-RPC error codes/messages for malformed requests, unknown
  methods, and argument-validation failures (hand-rolled transport; the
  Python SDK's exact wire details were SDK-defined).

## Development

Project layout (single binary crate; see [Architecture](#architecture) for
the module map):

```bash
cargo build --release   # build target/release/pc-control-mcp
cargo test              # unit + integration tests
./run.sh foreground     # run the server in the foreground for development
```

## Credit and license

`pc-control-mcp` is a Rust remake of
[raghibrm/remote-pc-mcp](https://github.com/raghibrm/remote-pc-mcp) by
**Raghib Murt**, released under the MIT licence. The original project is
the source of the tool set, the protocol behaviour, and the safety design
documented here; this remake reimplements them in Rust, renames the project
and binary, and drops the daemon, installer, and autostart (see
[CHANGELOG.md](CHANGELOG.md)). The MIT licence text is in
[LICENSE](LICENSE), keeping the original copyright attribution.

MIT — see [LICENSE](LICENSE).
