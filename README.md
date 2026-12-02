# pcms - Power Control MCP Server

Expose one PC's capabilities — shell, filesystem, background processes,
system stats, screenshots, UI control, and file transfer — to **any MCP
client** (Claude Desktop, Claude Code, Cursor, Cline, Continue, Windsurf,
custom agents — anything that speaks the
[Model Context Protocol](https://modelcontextprotocol.io)) over streamable
HTTP.

`pcms` is a single-binary Rust server that exposes one
PC's capabilities over MCP: 23 MCP tools, configuration through a single
TOML file (Linux `~/.config/pcms/conf.toml`, Windows
`%APPDATA%\pcms\conf.toml`), and a `/health` endpoint — with
no daemon and no shipped installer.
The binary itself is the only launcher: `pcms start` runs a temporary
server — a reboot or logout ends it, and if the server crashes nothing
restarts it — you re-run `pcms start`. Start-on-login is opt-in via
`pcms enable` (see [Running the server](#running-the-server)).

> ⚠️ **The bearer token is a powerful credential.** By default
> `shell_exec` runs only allowlisted commands with no shell, but the
> file and UI tools are still broad, and
> `[safety.shell] mode = "unrestricted"` makes the token
> root-equivalent on the host.
> See [Security](#security) before exposing the server. Intended for
> tailnet/LAN use behind a strong token — never expose it directly to the
> public internet.

## Design and interface

**Design**

- Single binary: the server is one Rust binary, `pcms`, built with
  `cargo build --release`.
- Names: the product is `pcms`; the binary is `pcms`; the MCP server name and the `/health` `server`
  field are `pc-control-mcp`; version is `0.9.0`.
- Launcher: there is no daemon, no `install.sh`, and no shipped
  autostart file. The **only** launcher is the `pcms`
  CLI built into the binary itself: `pcms start` runs a temporary
  background server — no install step, no autostart unless you run
  `pcms enable`, no crash restart. See
  [Running the server](#running-the-server).
- Transport implementation: hand-rolled JSON-RPC 2.0 over
  [axum](https://github.com/tokio-rs/axum) (stateless, JSON responses, no
  sessions), chosen for exact control over the wire format.

**Interface guarantees**

- All 23 tool names, parameter names, types, defaults, and return shapes.
- All `conf.toml` keys and defaults (see [Configuration](#configuration)).
- Auth: `Authorization: Bearer <token>` on every route except `/health`,
  constant-time comparison, HTTP 401 `{"error": "Unauthorized"}` otherwise.
- `/health` response shape: `{"status": "ok", "server": "pc-control-mcp",
  "version": "0.9.0"}`.
- Error sanitisation (token / home directory / server directory redaction,
  500-character cap) and every resource cap and default.
- The process registry (`<state dir>/procs.json`), its atomic persistence,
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
| `search_files` | Files | Recursive search by file-name substring, optionally requiring a content substring; paginated |
| `edit_file` | Files | Replace the single exact occurrence of a text snippet, atomically |
| `file_stat` | Files | File metadata (size, times, type, permissions) without following symlinks |
| `copy_file` | Files | Copy a regular file; refuses to overwrite unless `overwrite=true` |
| `move_file` | Files | Move a regular file; refuses to overwrite unless `overwrite=true` |
| `delete_file` | Files | Delete a file, or a directory with `recursive=true`; protected paths always refused |
| `list_processes` | Processes | Running processes (pid, name, CPU, memory, start time), paginated |
| `disk_usage` | System | Total/available/used bytes per mounted filesystem, or for one path |

`search_files`, `file_stat`, `list_processes` and `disk_usage` are read
tools (allowed in `[safety] read_only` mode); `edit_file`, `copy_file`,
`move_file` and `delete_file` are mutating. `copy_file`/`move_file`
handle regular files only in this version — directories are refused.
`list_directory`, `search_files` and `list_processes` accept
`offset`/`limit` pagination and report `count`, `total`, `truncated`
and `next_offset`.

Tool-call details (parameter defaults, exact return shapes, error cases)
are defined in the sections below; see the per-tool notes in
[Protocol and compatibility](#protocol-and-compatibility) and
[Security](#security) for the behaviours that matter most to callers.

### Screen coordinates

`take_screenshot` shrinks the desktop to at most
`screen_max_edge` pixels on the long edge and
`screen_max_pixels` in total (defaults `1568` and `1150000`,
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
  on `PATH`). No interpreter or runtime is needed to run the server.
- Linux or Windows 10/11. The screenshot / mouse / keyboard tools require
  an interactive desktop session (see [UI-driving tools](#ui-driving-tools)).

## Setup

```bash
git clone <this-repo>
cd pc-control-mcp
cargo build --release
./target/release/pcms init
```

`pcms init` writes the config file (`~/.config/pcms/conf.toml` on
Linux, `%APPDATA%\pcms\conf.toml` on Windows) with a fresh random
token and every other setting at its default, commented out. The file
is readable only by you (0600 / directory 0700 on Linux; an owner-only
DACL on Windows). It refuses to overwrite
an existing file and never prints the token. Edit the file if you need
a different host or port; `pcms init` prints the exact path it wrote.

To rotate the token, run `pcms rotate-token` (see
[Rotating the token](#rotating-the-token)) — it generates a fresh token,
rewrites the `token` line in `conf.toml` in place, and reloads a running
server with no restart. To generate a token yourself (e.g. to put in
`conf.toml` by hand):

```bash
# Linux / macOS
openssl rand -hex 32

# Windows (PowerShell)
-join ((1..32) | ForEach-Object { '{0:x2}' -f (Get-Random -Maximum 256) })
```

`conf.toml` is read at startup; changing any setting other than the
token requires a restart (`pcms restart`). The token is the exception:
`pcms rotate-token` reloads it into a running server with no restart
(see below).
**Never commit a real token:** the config file lives outside the
checkout and is never committed; never share a real token.

If the token is unset or empty, the server refuses to start. Note the
split of responsibilities: the server core itself refuses only an
empty/missing token; the `pcms` CLI additionally refuses the
placeholder value `change-me-to-a-long-random-string`
in both `pcms start` and `pcms serve`. Since `pcms` is the only way to
run the server, a placeholder token can never serve traffic — as long
as you start it with `pcms`, never by any other means.

## Running the server

The server is run with the `pcms` CLI — the single binary is the only
launcher. Build it first:

```bash
cargo build --release   # produces ./target/release/pcms
```

`pcms` takes no arguments of its own: with no subcommand it prints help
and exits 0. `pcms --help` lists every subcommand; `pcms <subcommand>
--help` shows that subcommand's help. An unknown subcommand is a clap
error, exit 2. `pcms --version` prints `pcms 0.9.0`.

### Temporary server only

Unless you run `pcms enable` (below), there is **no install step, no
autostart, and no supervisor**. The server runs as a detached background
process started by `pcms start`:

- A reboot or logout ends it. There is no systemd unit, no Task
  Scheduler task, and no daemon watching it — until you opt in with
  `pcms enable`.
- **If the server crashes, nothing restarts it.** `pcms start`'s health
  poll reports the failure; you re-run `pcms start` yourself.
- A clean stop (SIGTERM/SIGINT, or `pcms stop`) exits with code 0 and
  is not restarted either.

### `pcms` commands

| Command | What it does |
|---------|--------------|
| `pcms init` | Create the config file with a fresh random token (refuses if it already exists). |
| `pcms start` | Check the token (missing or placeholder is refused), refuse to start a second instance, launch the server detached in the background, then poll `/health` for ~20 s. On success it prints the PID, the URL, and the `logs` / `status` / `stop` hints, plus a reminder that this is not installed as a service. On failure it prints `ERROR: server did not come up.`, the last 20 lines of `<state dir>/run.log` if any, stops the process if it is still alive, removes the PID file, and exits 1. |
| `pcms status` | Reports whether the server started from this config is running (PID file + `/health`), is present but unhealthy, is responding but was not started by `pcms`, or is stopped. Exit codes: `0` running/responding, `1` process exists but `/health` is not responding, `3` stopped. |
| `pcms stop` | Stops the server started from this config: SIGTERM to the whole process group on Unix (identity-verified `taskkill` tree termination on Windows), up to 10 s grace, then SIGKILL / forced termination for stragglers (announced on stderr). Prints `already stopped` and exits 0 when nothing is running. Never checks `/health` or the token. |
| `pcms restart` | `stop` followed by `start`, sequentially. Restarting from stopped still starts. |
| `pcms rotate-token` | Generate a fresh token (32 random bytes, hex), rewrite only the `token` line in `conf.toml` in place (every other setting, comment, and formatting preserved; file stays 0600), reload a running server so it switches to the new token with no restart (SIGHUP on Unix; the server's config-file watcher, within ~2 s, on platforms without SIGHUP), and verify the new token works and the old one is rejected (401). Prints the new token exactly once — save it now. With no server running it just updates the file; the new token takes effect on the next start. If the server does not pick the new token up, it exits 1 and says so. |
| `pcms logs` | Prints the last 100 lines of `<state dir>/run.log` (launcher log) and `<state dir>/server.log` (application log), if they exist, then follows new output until Ctrl-C. Exits 1 with a hint to start the server if neither log exists. |
| `pcms serve` | Run the server in the foreground — this is what `start` spawns detached, and what the autostart entry created by `pcms enable` runs. It is the internal/server mode, not the normal way users start the server: it does the same strict token check as `start`, but has no PID file, no health poll, and no already-running or port-in-use check (Ctrl-C stops it). |
| `pcms enable [--now]` | Enable start-on-login: a systemd user unit on Linux, a Task Scheduler logon task on Windows (see below). With `--now`, also start the service immediately. |
| `pcms disable` | Stop and disable start-on-login. The systemd unit file is left in place on Linux; the Task Scheduler task is deleted on Windows. |
| `pcms --help` | Print help, exit 0. |

### Rotating the token

```bash
pcms rotate-token
```

This generates a fresh token, rewrites only the `token` line in
`conf.toml` in place (comments, other settings, and formatting are
preserved byte-for-byte; the write is atomic and the file stays 0600),
and — if a server from this config is running, whether started by
`pcms start` or by the systemd service — reloads it so it switches to
the new token with no restart and no dropped background jobs: SIGHUP
on Unix (immediately), and on platforms without SIGHUP the server's
config-file watcher, which polls `conf.toml`'s mtime every 2 s and
picks the new token up within ~2 s. It then verifies from inside the
command that the new token works and the old one is rejected (401),
retrying briefly so the watcher delay is covered. The new token is
printed exactly once: save it now, it will not be shown again. The old
token is dead the moment the server reloads — update your MCP client to
the new token straight away.

If no server is running, `rotate-token` just updates the file and the
new token takes effect on the next start. If the config file is missing
it fails naming the exact path and pointing at `pcms init`; a malformed
file is an error and is left untouched. If verification fails (the
server did not pick the new token up) it exits 1 and says so — the new
token is still in the file, so restart the server with `pcms restart`.

Hand-editing the `token` line in `conf.toml` also reloads a running
server: it polls the file's mtime every 2 s and picks the new token up
within ~2 s (only the token is reloaded; other settings still need a
restart). `pcms rotate-token` remains the safe way — it generates the
token, writes it atomically, and verifies the switch.

Notes on `start`:

- `pcms start` does **not** build the binary. Build it yourself first
  with `cargo build --release`; `start` spawns the `pcms` binary you
  invoked (the same file, with the `serve` subcommand).
- Before launching, `pcms start` checks the token, then the
  already-running and port checks below. A missing or placeholder token
  fails the command before anything is launched.
- If a server PID from this config exists and `/health` answers,
  `start` prints that it is already running and exits 0 without
  starting another. If that PID exists but `/health` does not answer,
  `start` refuses with an error telling you to run `pcms stop` first —
  it will not start a second instance while a same-config PID exists
  but is unhealthy. A PID only counts as "ours" if it is alive, its
  process name is `pcms`, and its command line points at this
  `pcms` binary.
- If no PID from this checkout exists but `/health` already answers,
  `start` reports that a server is already responding (not started by
  this command) and exits 0 without starting or killing anything.
- If the port is in use by anything else, `start` fails with an error
  naming the configured port.
- `start` spawns `pcms serve` detached in its own process group, with
  stdin `/dev/null` and stdout/stderr appended to `<state dir>/run.log`,
  records the PID in `<state dir>/run.pid`, and polls `/health` for ~20 s
  (up to 80 probes, 0.25 s apart); a fast crash is noticed immediately
  via the PID check rather than after the full 20 s.

### Start on login: `pcms enable`

On Linux, `pcms enable` writes a systemd **user** unit to
`~/.config/systemd/user/pcms.service` and enables it, so the server
starts on login (subject to lingering, below). No unit file is shipped
in the repo — `pcms enable` generates it. The unit it writes is:

```ini
[Unit]
Description=pcms server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=<state directory>
ExecStart=<absolute path to pcms> serve
Restart=on-failure
RestartSec=5s

[Install]
WantedBy=default.target
```

That is, the service runs `pcms serve` in the foreground, reads its
configuration from the config file, and
restarts on failure after 5 s. There is no `EnvironmentFile` and no
reference to the project directory: the unit needs nothing but the
binary. `WorkingDirectory` is the state directory deliberately —
`serve` runs with its working directory set to the state dir, which is
what the PID-ownership guard checks, so `pcms status` / `stop`
recognise the service-started server. After writing the unit,
`pcms enable` runs
`systemctl --user daemon-reload` and `systemctl --user enable pcms`.
With `--now` it also runs `systemctl --user start pcms` so the server
starts immediately instead of at next login.

`pcms disable` runs `systemctl --user stop pcms` then
`systemctl --user disable pcms`; the unit file is left in place, so
re-enabling is just `pcms enable` again.

**Lingering (surviving logout).** A systemd user service stops at
logout unless lingering is enabled for your user. `pcms` never changes
this itself — it only prints a hint. Check it with:

```bash
loginctl show-user $USER -p Linger
```

If it says `Linger=no` and you want the service to keep running after
logout, enable lingering yourself (this is your choice, and it needs
sudo):

```bash
sudo loginctl enable-linger $USER
```

With lingering off, `pcms enable` still starts the server on login —
it just will not survive a logout. `pcms start` (without `enable`) is
unaffected by lingering either way: it always ends at logout/reboot.

### Windows

Build and run the same way (PowerShell):

```powershell
cargo build --release
.\target\release\pcms.exe init
.\target\release\pcms.exe start
.\target\release\pcms.exe status
.\target\release\pcms.exe logs
.\target\release\pcms.exe stop
```

- Config: `%APPDATA%\pcms\conf.toml`. If that file does not exist yet
  but a legacy `%USERPROFILE%\.config\pcms\conf.toml` does, the legacy
  file is used instead, so an existing install keeps its token; move
  it to `%APPDATA%\pcms\conf.toml` to switch locations.
- State (PID file, logs, process registry, audit log):
  `%LOCALAPPDATA%\pcms\`.
- `pcms start` launches the server detached
  (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`), so closing the
  terminal does not stop it; `pcms stop` terminates the
  identity-verified server process tree with `taskkill`.
- `pcms enable [--now]` registers a Task Scheduler logon task named
  `pcms` (least privilege, runs `pcms.exe serve` with the state dir as
  working directory, restart-on-failure every minute up to 999 times);
  `--now` also runs it immediately. `pcms disable` ends and deletes
  the task.
- `pcms rotate-token` works as on Linux; the running server picks the
  new token up via its config-file watcher (within ~2 s) instead of
  SIGHUP.

Honest status: the Windows build is compile- and clippy-proven in CI
on every change, and the pure builders behind it (task XML, `schtasks`
/ `taskkill` argv, PID identity) are unit-tested, but the Windows
runtime paths have not yet been exercised on a real Windows machine.

### Verify it is up

```bash
curl http://localhost:18765/health
# {"status":"ok","server":"pc-control-mcp","version":"0.9.0"}
```

(The example uses port `18765`; the default port is `8765`. Substitute your
configured `port`.)

### Direct run (developers)

For a one-off run with visible console output and no launcher, run the
server in the foreground:

```bash
cargo run -- serve
# or, after building:
./target/release/pcms serve
```

This is the same `pcms serve` that `start` spawns detached and that the
systemd unit runs. It does the strict token check (missing or
placeholder is refused), creates the state dir if needed, and runs until
Ctrl-C. Configuration comes from the config file; `pcms start` spawns
`serve` with its working directory set to the state dir.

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

All settings live in one file: on Linux `$XDG_CONFIG_HOME/pcms/conf.toml`,
or `~/.config/pcms/conf.toml` when `XDG_CONFIG_HOME` is unset; on
Windows `%APPDATA%\pcms\conf.toml` (with the legacy
`%USERPROFILE%\.config\pcms\conf.toml` fallback described under
[Windows](#windows)). Create it
with `pcms init` (see [Setup](#setup)). Only `token` is required; every
other key defaults as below. Unknown keys are rejected, so a typo fails
startup with a clear error instead of silently doing nothing. The file
is read once at startup; changing it requires a restart. Environment
variables configure nothing: legacy variables from the old setup are
ignored, with a one-line note on stderr.

```toml
# ~/.config/pcms/conf.toml — every setting at its default.
# `pcms init` writes this file for you, with a fresh token.
token = "<a-long-random-token>"

# Bind address. 0.0.0.0 = all interfaces; set a Tailscale/LAN IP to restrict reach.
host = "0.0.0.0"

# Listen port.
port = 8765

# Allowlist for Host-header (DNS-rebinding) protection. Empty disables it.
allowed_hosts = []

# Hard cap (seconds) on a shell_exec timeout argument.
max_shell_timeout = 600

# Size caps in bytes.
max_read_bytes = 52428800
max_write_bytes = 52428800
max_download_bytes = 2147483648

# Screenshot size limits (pixels). 0 disables that limit.
screen_max_edge = 1568
screen_max_pixels = 1150000

# list_directory caps (result carries "truncated": true at the cap).
max_list_entries = 10000
max_list_depth = 32

# Safety: download_file is SSRF-guarded (public addresses only).
# [safety.network]
# allow_private = false
#
# [safety.download]
# allowed_hosts = []

# [safety.kill]
# allow_untracked = false
#
# [safety.process]
# max_processes = 32
# output_disk_cap_bytes = 10485760
# ttl_secs = 86400
#
# [safety]
# read_only = false
#
# [safety.tools]
# allow = []
# deny = []
#
# [safety.paths]
# allow = []
# deny = []
#
# [safety.audit]
# enabled = true
#
# [safety.shell]
# mode = "allowlist"
# allowed_commands = ["ls", "cat", "echo"]
```

| Key | Default | Description |
|-----|---------|-------------|
| `token` | _(required)_ | Bearer token clients must present. Empty/unset → the server refuses to start. No format, length, or strength check is performed by the server; any non-empty string is accepted. |
| `host` | `0.0.0.0` | Bind address. `0.0.0.0` = all interfaces. Set to a Tailscale/LAN IP to restrict reach. |
| `port` | `8765` | Listen port. |
| `allowed_hosts` | _(empty)_ | Allowlist for DNS-rebinding (Host-header) protection: a list, or a comma-separated string. Empty disables it (default). See [Security](#security). |
| `max_shell_timeout` | `600` (s) | Hard cap on a `shell_exec` `timeout` argument. |
| `max_read_bytes` | `52428800` (50 MiB) | `read_file` size cap in bytes. |
| `max_write_bytes` | `52428800` (50 MiB) | `write_file` content cap in bytes. |
| `max_download_bytes` | `2147483648` (2 GiB) | `download_file` size cap in bytes. |
| `screen_max_edge` | `1568` (px) | Longest edge of the `take_screenshot` image. `0` disables this limit. |
| `screen_max_pixels` | `1150000` | Total pixels of the `take_screenshot` image. `0` disables this limit. |
| `max_list_entries` | `10000` | `list_directory` entry cap; the result carries `"truncated": true` when collection stopped at the cap. |
| `max_list_depth` | `32` | `list_directory` recursive depth cap (root entries are depth 1); un-descended subdirectories flag `"truncated": true`. |
| `safety.network.allow_private` | `false` | Allow `download_file` to fetch non-public addresses (loopback, private, link-local, ...). Off = SSRF guard rejects them. |
| `safety.download.allowed_hosts` | _(empty)_ | Hosts `download_file` may fetch from (exact or subdomain match). Empty allows any host that passes the SSRF guard. |
| `safety.kill.allow_untracked` | `false` | Allow `kill_process` on PIDs not started via `start_process` (killed alone, never their tree). Off = only tracked, identity-verified jobs can be killed. PID 1, the server itself, and its process group are always refused. |
| `safety.process.max_processes` | `32` | Maximum concurrently tracked `start_process` jobs; further starts fail. |
| `safety.process.output_disk_cap_bytes` | `10485760` (10 MiB) | Per-stream on-disk cap for a job's stdout/stderr temp files; a watcher kills a running job over the cap. |
| `safety.process.ttl_secs` | `86400` (24 h) | Maximum job lifetime; the watcher kills a running job older than this. |
| `safety.shell.mode` | `allowlist` | `allowlist`: no shell, metacharacters rejected, argv[0] must be in `allowed_commands`, exec'd directly. `unrestricted`: full `sh -c` / `cmd.exe /C` (root-equivalent). `deny`: shell tools always fail. |
| `safety.shell.allowed_commands` | _(read-mostly list)_ | Commands allowed in allowlist mode (basename match; empty list denies all). Default: ls, cat, head, tail, grep, rg, find, echo, pwd, whoami, date, df, du, ps, uname, hostname, wc, sort, uniq, cut, tr, stat, file, which, mkdir, touch, cp, mv, seq, sleep, true, false, test, basename, dirname, realpath, readlink, id, uptime, free, lsblk, ip, ping. Network fetchers (curl/wget), interpreters/shells, and git are deliberately excluded. |
| `safety.read_only` | `false` | Only `read_file`, `list_directory`, `system_info`, `get_process_output`, `search_files`, `file_stat`, `list_processes`, `disk_usage` are visible/callable (unless `[safety.tools] allow` lists more; deny still wins). |
| `safety.tools.allow` | _(empty)_ | When non-empty, only these tools are visible/callable. Names validated at startup. |
| `safety.tools.deny` | _(empty)_ | These tools are hidden from `tools/list`; calls fail exactly like an unknown tool (-32602). Deny beats allow and read-only. |
| `safety.paths.allow` | _(empty)_ | When non-empty, file/download/screenshot/working-dir targets must be under an allow root (`~/` expands). |
| `safety.paths.deny` | _(empty)_ | Targets under a deny root are refused. Deny beats allow. |
| `safety.audit.enabled` | `true` | JSONL audit log at `<state dir>/audit.log`; mutating tools fail closed when an audit write fails. |

### Migrating from 0.7.0

0.7.0 configured the server with environment variables and a `.env`
file in the project directory. That is gone: delete `.env` (and
`.env.example`) after copying your settings into `conf.toml` — same
names, without the prefix (`token`, `host`, `port`, ...), and
`allowed_hosts` as a list, e.g.
`allowed_hosts = ["my-host.example.ts.net"]` (a comma-separated string
works too). Old variables are ignored, so an unmigrated setup fails
loudly at startup (missing `conf.toml`) instead of silently serving
with defaults. If you used `pcms enable`, re-run it: the old unit
referenced the project directory's `.env` file and must be replaced.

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
  `{"status": "ok", "server": "pc-control-mcp", "version": "0.9.0"}`.
  It is the sole readiness signal used by `pcms start`.
- **No TLS** in the server itself; TLS is expected from a reverse proxy if
  ever needed. The server binds one listener.
- **`system_info`** reports `"server_version": "0.9.0"`.

## Architecture

Single-binary crate. The library is organised by concern:

| Module | Responsibility |
|--------|---------------|
| `config` | `conf.toml` loading, defaults, platform config/state-dir resolution (`dirs` crate; XDG on Linux, `%APPDATA%`/`%LOCALAPPDATA%` on Windows) |
| `auth` | Bearer-token check (constant-time compare), `/health` exemption |
| `redact` | Error sanitisation: home → `~`, server dir → `<server-dir>`, token → `<token>`, 500-char cap |
| `logging` | `<state dir>/server.log` setup (rotation, format) and the app log call sites |
| `screen` | Pure screen-space math: screenshot scale / image size / image-to-desktop mapping |
| `keys` | Pure keyboard event builders (text and combos) plus the Windows SendInput sender |
| `process_registry` | `<state dir>/procs.json`: atomic persistence, startup GC, reap-after-read |
| `mcp` | Hand-rolled JSON-RPC 2.0 transport over axum (stateless, JSON responses) |
| `tools/` | One module per tool family: shell, files, processes, system, download, screenshot, input |
| `cli` | The `pcms` command-line interface: `init`, `start`, `status`, `logs`, `stop`, `serve`, `restart`, `enable`, `disable` (clap) |
| `server` | The MCP server run by `serve`: startup checks, registry GC, listener with rebind backoff, graceful shutdown |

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
  The screenshot resize uses round-half-to-even.
- **Windows-only code is `cfg`-gated:** the SendInput sender, per-monitor
  DPI-awareness setup, and virtual-desktop geometry live behind Windows
  cfg gates; the Linux paths use the platform's screenshot/input
  mechanisms instead.
- **Startup order:** token check → process-registry garbage collection →
  startup log line → serve. A missing token exits before any state
  directory or log file is created and never opens a listener.
- **Runtime files** (Linux: config under `$XDG_CONFIG_HOME/pcms`,
  state under `$XDG_STATE_HOME/pcms` — defaults `~/.config/pcms` and
  `~/.local/state/pcms`; Windows: `%APPDATA%\pcms` and
  `%LOCALAPPDATA%\pcms`; nothing runtime-written lives in the checkout):
  - `conf.toml` — configuration, including the token
  - `server.log` — application + HTTP-server log (10 MiB rotation,
    5 backups), in the state dir
  - `procs.json` — background-process registry, in the state dir
  - `procs.tmp` — transient atomic-write temp file, in the state dir
  - `run.pid` — PID file written by `pcms start` (not the server), in
    the state dir
  - `run.log` — launcher log written by `pcms start`: the server
    process's stdout/stderr (not the server itself), in the state dir

## Security

Read this before exposing the server. By default `shell_exec` /
`start_process` run in allowlist mode (below), but the other tools are
still powerful and `unrestricted` shell mode makes the bearer token a
root-equivalent credential. Treat it like one either way.

- **Shell allowlist by default.** `[safety.shell] mode` defaults to
  `allowlist`: `shell_exec` and `start_process` do not use a shell at
  all — the command is tokenized (quotes/escapes honoured), shell
  metacharacters outside quotes (pipes, redirects, `;`, `&&`, `$()`,
  globs, ...) are rejected, argv[0]'s basename must be in
  `allowed_commands`, and argv is exec'd directly. The default list is
  read-mostly (ls, cat, head, tail, grep, rg, find, echo, pwd, whoami, date, df, du, ps, uname, hostname, wc, sort, uniq, cut, tr, stat, file, which, mkdir, touch, cp, mv, seq, sleep, true, false, test, basename, dirname, realpath, readlink, id, uptime, free, lsblk, ip, ping); curl/wget (SSRF bypass),
  interpreters/shells (sh, bash, python, perl, ruby, node) and git
  (hook/config code execution) are excluded. Set
  `mode = "unrestricted"` only if you want full `sh -c` / `cmd.exe /C`
  — that is an explicit root-equivalent opt-in — or `mode = "deny"` to
  disable the shell tools. Internal commands (screenshot capture) are
  not user commands and bypass this gate via direct exec.
- **Tool gating.** `[safety] read_only = true` leaves only
  `read_file`, `list_directory`, `system_info`, `get_process_output`,
  `search_files`, `file_stat`, `list_processes` and `disk_usage`
  visible/callable. `[safety.tools] allow/deny`
  refine that (precedence: deny > allow > read-only; a non-empty
  allow list means only those tools). Hidden tools disappear from
  `tools/list` and calls fail exactly like an unknown tool, so their
  existence is not leaked. Tool names are validated at startup — a
  typo is a startup error.
- **Path policy + self-protection.** `[safety.paths] allow/deny`
  roots apply to the file tools (`read_file`/`write_file`/`list_directory`/`search_files`/`edit_file`/`file_stat`/`copy_file`/`move_file`/`delete_file`),
  `download_file` destinations, explicit `take_screenshot` save
  paths, and explicit shell/`start_process` working directories
  (deny wins; a non-empty allow list confines targets to its roots;
  symlinks and `..` are resolved before comparing). Always on top:
  writes into the pcms config/state dirs, `~/.ssh`, `~/.gnupg`, or
  onto the running binary are refused, and reads of `~/.ssh`,
  `~/.gnupg`, `conf.toml` itself (it holds the token), and the state
  dir (audit/registry/logs) are refused. Honest limitation: shell
  allowlist argv paths are not path-checked (only `working_dir`
  is), so an allowlisted `cp`/`cat` can still touch files the file
  tools refuse, and `unrestricted` shell bypasses path policy
  entirely — combine it with read-only mode, tool deny lists, or
  shell deny for a hard boundary.
- **Audit log.** Every `tools/call` is appended as JSONL to
  `<state dir>/audit.log` (rotated 10 MiB × 5):
  `{ts, tool, args, decision, ok, duration_ms}` with arguments
  redacted (current and retired tokens) and truncated; file
  contents / typed text are never logged, only their length.
  Denied attempts are recorded. When `[safety.audit] enabled`
  (default), a mutating tool's intent entry is written before
  dispatch and the tool does not execute if that write fails
  (fail closed); read-only tools fail open. `pcms status` and the
  startup log print a one-line safety posture summary.
- **Token required at startup.** If `token` is unset or
  empty in `conf.toml`, the server exits with an error and never opens a listener.
  Generate a 32-byte hex token (`openssl rand -hex 32` — or run
  `pcms init`), store it only in `conf.toml`, and treat it like a password.
  The config file is never committed; never share a real token.
- **Constant-time comparison.** The presented token is compared with the
  configured token in constant time. The header must start with exactly
  `Bearer ` (capital B, one trailing space); anything else — missing
  header, `Basic ...`, lowercase `bearer ...`, `Bearer` with no token — is
  rejected. There is no other auth mechanism; per-tool authorisation is
  the `[safety.tools]` gate above, failed auth is rate-limited per
  client IP (see below), and `pcms rotate-token` rotates the token
  without a restart.
- **`/health` is the only unauthenticated route.** Only the exact path
  `/health` is exempt (`/health?x=1` is exempt; `/health/` is not).
  Everything else — `/mcp`, unknown paths, any method — requires auth.
- **401 otherwise.** A missing header, wrong scheme, or wrong token all
  return the same response: HTTP 401, JSON body exactly
  `{"error": "Unauthorized"}`. The server does not distinguish the cases.
  A request with no/invalid auth never reaches the MCP layer.
- **No token leakage in responses or logs.** Error strings returned to
  clients are sanitised: the home directory path is replaced with `~`, the
  server directory with `<server-dir>`, and the bearer token with `<token>`,
  in that order, then truncated to 500 characters. The log lines for
  `shell_exec` / `start_process` / `kill_process` record the command
  truncated to 200 characters, never the token. Note the limit of this:
  *success data is returned verbatim and unsanitised* — `shell_exec`
  stdout/stderr, `read_file` content, and `get_process_output` tails may
  contain the token, home path, or state-dir path if the command or file does.
  Only error strings are sanitised.
- **Resource caps** (all set in `conf.toml`; see
  [Configuration](#configuration)):

  | Cap | Key | Default | Applies to |
  |-----|---------|---------|-----------|
  | Shell timeout | `max_shell_timeout` | `600` s | `shell_exec` `timeout` argument is clamped to `min(max(1, timeout), cap)`; 0/negative becomes 1 s |
  | Read size | `max_read_bytes` | `52428800` (50 MiB) | `read_file`; size checked before reading |
  | Write size | `max_write_bytes` | `52428800` (50 MiB) | `write_file`; checked on the encoded bytes before any write |
  | Download size | `max_download_bytes` | `2147483648` (2 GiB) | `download_file`; enforced incrementally while streaming |
  | Screenshot long edge | `screen_max_edge` | `1568` px | `take_screenshot` image size; `0` disables the limit |
  | Screenshot total pixels | `screen_max_pixels` | `1150000` | `take_screenshot` image size; `0` disables the limit |
  | Background processes | `safety.process.max_processes` | `32` | Concurrently tracked `start_process` jobs |
  | Job output on disk | `safety.process.output_disk_cap_bytes` | `10485760` (10 MiB) | Per stream; watcher kills the job over the cap |
  | Job lifetime | `safety.process.ttl_secs` | `86400` s | Watcher kills older running jobs |
  | Directory listing | `max_list_entries` / `max_list_depth` | `10000` / `32` | `list_directory`; result flags `"truncated": true` at a cap |

- **UI argument bounds.** `click` clicks 1–100, `move_mouse` duration
  0–30 s, `type_text` interval 0–5 s and text ≤ 100 KiB,
  `take_screenshot` delay 0–10 s, `scroll` amount ±10000 — validated
  before the UI lock and any display access; out-of-range or
  non-finite values are rejected, never clamped. UI calls have a 60 s
  deadline; the blocking action itself cannot be cancelled and may
  finish in the background (the UI lock is held until it does).
- **Log bounds.** `server.log` rotates at 10 MiB × 5 while running.
  `run.log` is the detached server's stdout/stderr fd, so it cannot
  rotate mid-run; `pcms start` rotates it (same 10 MiB × 5) instead
  of truncating when it grew past the cap, otherwise appends.
  `pcms logs` reads tails by seeking from the end and follows in
  bounded chunks, restarting from offset 0 after a rotation.

- **DNS-rebinding protection is OFF by default**, opt-in via
  `allowed_hosts` in `conf.toml` (a list, or a comma-separated string). Rationale: the bearer token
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
- **`kill_process`: tracked jobs only, identity-verified.** A PID started
  via `start_process` is killed as a whole job tree (all descendants,
  deepest first, then the process itself) — but only after verifying the
  live process's start time matches the one captured at spawn, so a
  reused PID is never killed (the stale registry entry is dropped
  instead). Jobs tracked before identity verification existed cannot be
  verified and are refused with a restart-the-job message. Any other PID
  is refused unless `[safety.kill] allow_untracked = true`, and then
  killed alone, never its children. PID 1, the server itself, and
  members of the server's process group are always refused (tracked jobs
  run in their own process group). In all kill cases: SIGTERM, wait up
  to 5 s, then SIGKILL any survivors (`force_killed: true` iff the
  SIGKILL path was needed).
- **`download_file` SSRF guard.** Only http/https URLs without embedded
  credentials are fetched; the host must match
  `safety.download.allowed_hosts` when that list is non-empty; and every
  resolved address must be a public IP (loopback, private, link-local
  including cloud metadata, CGNAT, documentation and reserved ranges are
  rejected, including IPv4-mapped IPv6 forms) unless
  `safety.network.allow_private = true`. Redirects (max 20) are followed
  manually with every hop re-validated and re-resolved, and the
  connection is pinned to the validated addresses so DNS cannot change
  between check and connect. Validation happens before any directory or
  file is created.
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
- **Screenshot limits.** `take_screenshot`'s `delay` must be within
  0–10 s (out-of-range values are rejected, never clamped), and the
  image is resized to the screen caps above (JPEG quality 80).
- **`type_text` pacing.** Characters are typed 10 ms apart by default
  (`interval` defaults to `0.01`), because a fast burst loses characters
  in some Windows apps; `interval=0` sends one burst. On Windows every
  character — accents, dashes, emoji — is typed as itself via Unicode key
  events, with no Shift involved.
- **`press_key` atomic batch on Windows.** A whole combo (e.g. `ctrl+c`)
  is sent as one SendInput batch, so no other input can land between the
  modifier going down and the modified key.
- **Process registry: atomic persistence, startup GC, reap-after-read.**
  The registry is saved by writing `<state dir>/procs.tmp` and renaming it over
  `<state dir>/procs.json`, so a crash mid-save leaves the previous registry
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
  nothing restarts it — re-run `pcms start` (or, if enabled,
  `systemctl --user restart pcms`).
- **Network posture.** Never expose the server to the public internet
  without TLS and a reverse proxy (nginx, Caddy, Cloudflare Tunnel). Use
  Tailscale (strongly recommended): bind to your Tailscale IP (set
  `host = "100.x.x.x"` in `conf.toml`) so the listener is only
  reachable from devices in your tailnet. LAN-only deployments with
  `host = "0.0.0.0"` are reasonable if you trust every device on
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

### Windows status — compile-proven, runtime unverified

> **Status: CI builds and clippy-checks the Windows x86_64 target
> (`x86_64-pc-windows-msvc` on `windows-latest`) on every change,
> and the pure builders behind the Windows paths (Task Scheduler
> XML, `schtasks`/`taskkill` argv, PID identity, keyboard event
> builders) are unit-tested. The Windows runtime paths have not
> yet been exercised on a real Windows machine — treat the
> behaviour below as intended, not verified, until a Windows
> smoke run passes.**

Expected to work, once verified on Windows:

- Keyboard input via Win32 `SendInput`, sent as one batch per
  `press_key` combo and per `type_text` character (or one batch
  for the whole string when `interval <= 0`), with Unicode events
  for text so accents, dashes, and emoji type as themselves.
- Per-monitor DPI awareness (v2, falling back to v1): screenshots
  and cursor movement use true physical pixels on every monitor,
  including monitors scaled differently from the system DPI.
- Virtual-desktop geometry from `GetSystemMetrics`, including
  monitors left of / above the primary one (negative `left` /
  `top`).
- Shell commands: allowlist mode execs argv directly (no
  `cmd.exe`); `unrestricted` mode uses `cmd.exe /C`.
- Screenshot capture of the whole virtual desktop; the wheel
  amount for `scroll` is scaled by 120 (`WHEEL_DELTA`) per notch
  on Windows.
- Config/state paths (`%APPDATA%\pcms`, `%LOCALAPPDATA%\pcms`),
  detached `pcms start`, identity-verified `pcms stop`, and
  Task Scheduler start-on-login via `pcms enable`.

## Logs and troubleshooting

Two log files in the state dir (Linux `$XDG_STATE_HOME/pcms`, else
`~/.local/state/pcms`; Windows `%LOCALAPPDATA%\pcms`):

| File | What's in it | Rotation |
|------|--------------|----------|
| `server.log` | App events + HTTP-server startup/access logs | 10 MiB × 5 |
| `run.log` | Launcher log — the server process's stdout/stderr (written by `pcms start`) | — |

There is no `daemon.log`: the daemon was dropped with the supervisor
(see [CHANGELOG.md](CHANGELOG.md)).

**Server isn't responding?**

```bash
# Is the listener up locally? (example port 18765; default 8765)
curl http://localhost:18765/health

# What does the launcher log say?
pcms logs
```

**Token missing / placeholder?** `pcms start` (and `pcms serve`)
refuse with an error naming the config file: either there is no
`conf.toml` yet (run `pcms init` to create it), the token is unset
(edit the file and set `token`), or the token is still the placeholder
(generate a real one with `openssl rand -hex 32`). The CLI refuses
the placeholder token in both paths, so there is no way to serve
traffic with the placeholder token.

**Port in use?** `pcms start` fails with an error naming the
configured port. Stop whatever is listening on it (or change
`port` in `conf.toml`), then start again. Note the server itself
retries a failed listener with backoff (see [Security](#security)), so a
port clash can also surface as repeated rebind attempts in `server.log`.

**Server process exists but `/health` is dead?** `pcms status`
reports `process <pid> exists but /health is not responding` (exit 1).
`pcms start` will refuse to start a second instance while that PID
exists — run `pcms stop` first, then start again.

**No screenshot tool on Linux?** Install one of `scrot`,
`gnome-screenshot`, or ImageMagick (`sudo apt install scrot` is the
easiest) on the host, then retry `take_screenshot`. The server does not
bundle a capture tool.

**`/health` slow?** It should not happen: blocking tool work runs off the
request path, so `/health` stays responsive while a slow tool runs. If
`/health` is slow or unresponsive, check `server.log` and file an issue —
include the log lines around the slow request.

## Decided behaviours

A few edge cases the implementation pins down explicitly:

- A wrong-typed value in `conf.toml` (e.g. `port = "abc"`) fails
  startup with a TOML parse error naming the file, and a port above
  65535 is rejected explicitly — both with exit code 1.
- A request that fails *both* the bearer token check and the Host
  allowlist sees 401: auth is checked before the Host allowlist.
- `/health` answers GET only.
- `get_process_output` clamps `tail_lines` to 0 or more; 0 returns no
  lines.
- JSON-RPC errors: malformed JSON -32700 (HTTP 400), request with no
  `method` -32600, unknown method -32601, unknown tool or invalid
  arguments -32602.

## Releases

Tagged releases (`vX.Y.Z`, matching the version in `Cargo.toml`)
publish prebuilt binaries on the project's GitHub Releases page,
each with a SHA256 checksum file. Download the binary for your
platform plus its `.sha256` file, verify it, and run it:

```bash
sha256sum -c pcms-linux-x86_64.sha256
chmod +x pcms-linux-x86_64
./pcms-linux-x86_64 init
```

(On Windows, verify with `Get-FileHash pcms-windows-x86_64.exe`
and compare against `pcms-windows-x86_64.exe.sha256`.)

- **Required platforms:** Linux x86_64 (`pcms-linux-x86_64`) and
  Windows x86_64 (`pcms-windows-x86_64.exe`). A release is only
  created when both build and the full test suite passes.
- **Best-effort platforms:** macOS aarch64 (`pcms-macos-aarch64`)
  and Linux aarch64 (`pcms-linux-aarch64`). These builds are
  attempted on every release but do not block it; if one fails,
  that artifact is simply missing from the release. They are
  unproven until the first tagged release exercises them.
- **Unsigned binaries:** release binaries are not code-signed or
  notarized. Windows SmartScreen and macOS Gatekeeper may warn
  on first run; the SHA256 checksum verifies the download matches
  what CI built, not who built it. Building from source
  (`cargo build --release`) is always an option.

## Development

Project layout (single binary crate; see [Architecture](#architecture) for
the module map):

```bash
cargo build --release   # build target/release/pcms
cargo test --release    # unit + property + garbage + integration + stress
cargo run -- serve      # run the server in the foreground for development
```

For contributors and agents: [AGENTS.md](AGENTS.md) has the working rules
(commands, safety invariants, how to add a tool or a subcommand),
[ARCHITECTURE.md](ARCHITECTURE.md) records the module map, design
decisions, safety model, and what is verified vs unverified,
[TESTING.md](TESTING.md) describes the test kinds and their bounds,
and [SECURITY.md](SECURITY.md) is the security policy and threat
model.

## License

`pcms` is released under the MIT licence. The licence text is in
[LICENSE](LICENSE).

MIT — see [LICENSE](LICENSE).
