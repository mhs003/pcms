# Power Control MCP Server

`pcms` is an MCP server that gives an MCP client controlled access to one computer: shell commands, files, background processes, system information, downloads, screenshots, and desktop input. The `pcms` command is the CLI/server; the separate `pcms-gui` command opens a graphical manager for it.

It serves Streamable HTTP at `/mcp`, requires a bearer token for every MCP request, and exposes an unauthenticated `/health` endpoint for local checks.

Current version: **0.20.1**

## Features

- Two binaries: `pcms` for the CLI/server and `pcms-gui` for the graphical manager, plus user-space install scripts. No daemon binary or shell wrapper.
- 24 MCP tools for shell, files, processes, system state, desktop control, and agent guidance.
- Token authentication with live token rotation.
- Safety controls for shell execution, tools, paths, downloads, process kills, and read-only operation.
- Resource caps for output, files, downloads, processes, requests, and screenshots.
- Redacted JSONL audit log for tool calls.
- Built-in Agent Skill for the current machine, available through MCP or the CLI.
- Optional public tunnel (OpenTunnel, off by default): a stable public HTTPS hostname with no account or API key, or point it at a self-hosted relay.
- Linux, Windows, and macOS release builds for both binaries.

## Install

The install scripts download the latest release, verify the
`.sha256` checksums, and install both binaries into your own user
space — no sudo or administrator rights.

Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/mhs003/pcms/master/install.sh | sh
```

This installs `pcms` and `pcms-gui` into `~/.local/bin`. Set
`PCMS_INSTALL_DIR` to choose another directory, or `PCMS_VERSION`
to install a specific release instead of the latest. On Linux it
also installs a `Power Control Manager` desktop entry into
`${XDG_DATA_HOME:-~/.local/share}/applications/`, pointing at the
installed `pcms-gui`, so the manager appears in application
launchers; if that file cannot be written it warns and the install
still succeeds.

Windows: download `install.bat` from this repository and run it.
It installs both binaries into `%LOCALAPPDATA%\pcms\bin`, adds
that directory to your user `PATH`, and creates a per-user Start
Menu shortcut, `Power Control Manager`, pointing at the installed
`pcms-gui.exe` (re-running the installer overwrites it; if the
shortcut cannot be created it warns and the install still
succeeds). The same `PCMS_INSTALL_DIR` and `PCMS_VERSION`
overrides apply, and the shortcut follows `PCMS_INSTALL_DIR`.

Keeping the two binaries side by side lets the manager find the CLI
immediately; it also searches `PATH`.

Manual install: download the `pcms` and `pcms-gui` binaries for
your platform from the
[latest release](https://github.com/mhs003/pcms/releases/latest),
verify their `.sha256` files, and put both in the same directory
on your `PATH`.

Release assets:

- `pcms-linux-x86_64`
- `pcms-gui-linux-x86_64`
- `pcms-linux-aarch64`
- `pcms-gui-linux-aarch64`
- `pcms-windows-x86_64.exe`
- `pcms-gui-windows-x86_64.exe`
- `pcms-macos-aarch64`
- `pcms-gui-macos-aarch64`

Each asset has a matching `.sha256` checksum file.

To build from source, install Rust and run:

```bash
git clone https://github.com/mhs003/pcms.git
cd pcms
cargo build --release
./target/release/pcms --version
./target/release/pcms-gui
```

## Quick start

Create the config file:

```bash
pcms init
```

`pcms init` creates the config directory, generates a random token, and refuses to overwrite an existing config.

Config locations:

- Linux: `$XDG_CONFIG_HOME/pcms/conf.toml`, or `~/.config/pcms/conf.toml`
- Windows: `%APPDATA%\pcms\conf.toml`
- macOS: `~/.config/pcms/conf.toml`

Open the config file and copy the `token` value. Your MCP client needs it as a bearer token. Keep it secret.

Start the server:

```bash
pcms start
pcms status
curl http://127.0.0.1:8765/health
```

Expected health response:

```json
{"server":"pcms","status":"ok","version":"0.17.1"}
```

Stop it with:

```bash
pcms stop
```

## Connect an MCP client

Point a Streamable HTTP MCP client at:

```text
http://127.0.0.1:8765/mcp
```

Send this header with every MCP request:

```text
Authorization: Bearer <token from conf.toml>
```

Generic client configuration:

```json
{
  "mcpServers": {
    "pcms": {
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {
        "Authorization": "Bearer <token from conf.toml>"
      }
    }
  }
}
```

Client configuration formats differ. Keep the URL and bearer header, and adapt the surrounding JSON to your client.

## Commands

| Command | Purpose |
| --- | --- |
| `pcms init` | Create `conf.toml` with a fresh random token. |
| `pcms start` | Start the server in the background. |
| `pcms status` | Show whether the server is running and print its safety posture. |
| `pcms logs` | Print recent logs, then follow new output. |
| `pcms stop` | Stop the running server. |
| `pcms restart` | Stop, then start. |
| `pcms serve` | Run in the foreground. |
| `pcms rotate-token` | Replace the token, reload it without restarting, and verify the old token is rejected. |
| `pcms update` | Update `pcms` and `pcms-gui` to the latest GitHub release, with an animated progress bar while downloading. `--check` only reports; `--force` reinstalls. The config is never touched; a running server keeps the old version until `pcms restart`. |
| `pcms enable --now` | Enable start-on-login and start now. |
| `pcms disable` | Stop and disable start-on-login. |
| `pcms tunnel enable` | Provision and enable the public tunnel; print the public and MCP URLs. |
| `pcms tunnel disable` | Disable the public tunnel (the address is kept for re-enable). |
| `pcms tunnel status` | Show tunnel state, public/MCP URLs, and the relay API in effect. |
| `pcms skills` | Print the Agent Skill for using pcms on this machine. |

Running `pcms` with no command prints help. The GUI is not a `pcms`
subcommand; it is the separate `pcms-gui` binary described below.

## Graphical manager

Run:

```bash
pcms-gui
```

The manager window has Overview, Tunnel, and Logs tabs. Overview shows
live server status, endpoint and MCP URL, process and health version,
start-at-login state, tunnel state and public MCP URL as a quick
reference, safety posture, and configuration/state paths. The Tunnel
tab is where tunnel work happens: state, public and MCP URLs, the
relay API in effect, enable/disable, and copy-URL buttons. Logs shows
a live log tail. Its medium buttons can create the config when
missing, start, stop, restart, enable or disable start-on-login,
refresh status, open the config file, and open the state/log folder.
There are no text inputs or textareas; config editing stays in your
editor.

`pcms-gui` delegates server actions to the sibling `pcms` CLI, or to a
`pcms` found on `PATH`, so the CLI behaviour is unchanged. On macOS,
the manager's start-on-login buttons install or remove a LaunchAgent
that runs `pcms serve`.

`pcms-gui --help` (or `-h`) and `pcms-gui --version` (or `-V`) print
and exit without opening a window; any other argument prints usage
to stderr and exits 2, also without opening a window. On Windows
`pcms-gui` is a GUI-subsystem binary, so launching it from Explorer
or the Start Menu opens no console window; the help/version/error
output still appears in a terminal when run from one.

### Agent Skill

`pcms skills` prints a current-machine `SKILL.md` in Agent Skills format. It covers the visible tools, safety posture, configuration, CLI commands, and operating rules for this computer. The token is never included.

```bash
pcms skills
pcms skills --json
pcms skills --output ~/.agents/skills
```

The `--output` form writes `pcms/SKILL.md` under the given directory. MCP clients can pull the same bundle with the `get_agent_skills` tool.

## Tools

### Shell and processes

| Tool | Purpose |
| --- | --- |
| `shell_exec` | Run a command with a timeout and capped output. |
| `start_process` | Start a tracked background process. |
| `get_process_output` | Read tracked process output and exit state. |
| `kill_process` | Kill a tracked process tree. |
| `list_processes` | List running processes with pagination. |

### Files

| Tool | Purpose |
| --- | --- |
| `read_file` | Read a text file, with base64 fallback for binary data (`encoding="base64"` forces base64). |
| `write_file` | Write text or base64-decoded binary data. |
| `edit_file` | Replace one exact text occurrence atomically. |
| `list_directory` | List a directory, optionally recursively and paginated. |
| `search_files` | Search file names and optional text content. |
| `file_stat` | Read file metadata without following symlinks. |
| `copy_file` | Copy a regular file. |
| `move_file` | Move a regular file. |
| `delete_file` | Delete a file or, explicitly, a directory tree. |
| `download_file` | Download an HTTP or HTTPS file with SSRF protection. |

### System and desktop

| Tool | Purpose |
| --- | --- |
| `system_info` | Report OS, CPU, RAM, GPU, and server version. |
| `get_agent_skills` | Return the current-machine Agent Skill bundle (`pcms/SKILL.md`). |
| `disk_usage` | Report filesystem capacity and free space, optionally only for the filesystem containing a path. |
| `take_screenshot` | Capture the desktop as a resized JPEG. |
| `click` | Click at screenshot coordinates. |
| `move_mouse` | Move the cursor to screenshot coordinates. |
| `type_text` | Type into the focused window. |
| `press_key` | Press a key or hotkey combination. |
| `scroll` | Scroll at optional screenshot coordinates. |

Screenshot coordinates are pixels in the returned screenshot image, not raw desktop pixels. The screenshot response includes the image size, scale, and desktop geometry needed to map them.

## Configuration

All settings live in `conf.toml`. Environment variables do not configure the server. Unknown keys are rejected so typos fail at startup instead of being ignored.

Minimal config:

```toml
token = "replace-with-a-long-random-token"
host = "127.0.0.1"
port = 8765
```

Use `pcms init` instead of writing a token by hand.

Restart the server after changing settings other than the token:

```bash
pcms restart
```

### Main settings

| Setting | Default | Meaning |
| --- | ---: | --- |
| `host` | `127.0.0.1` | Bind address (loopback by default; `0.0.0.0` = all interfaces, explicit opt-in). |
| `port` | `8765` | Listen port. |
| `allowed_hosts` | `[]` | Optional Host-header allowlist. Empty disables it. |
| `max_shell_timeout` | `600` | Maximum `shell_exec` timeout in seconds. |
| `max_read_bytes` | `52428800` | Maximum file read size. |
| `max_write_bytes` | `52428800` | Maximum file write or copy size. |
| `max_download_bytes` | `2147483648` | Maximum download size. |
| `max_shell_output_bytes` | `1048576` | Output cap per shell stream. |
| `max_process_output_bytes` | `1048576` | Stored output cap per process stream. |
| `auth_failure_limit` | `20` | Failed auth attempts per client IP per minute before HTTP 429. |
| `max_concurrent_requests` | `32` | Concurrent request cap. Excess requests get HTTP 503. |
| `screen_max_edge` | `1568` | Longest screenshot edge in pixels. `0` disables this limit. |
| `screen_max_pixels` | `1150000` | Maximum screenshot pixels. `0` disables this limit. |
| `max_list_entries` | `10000` | Maximum directory or search entries before truncation. |
| `max_list_depth` | `32` | Maximum recursive listing depth. |
| `tunnel.enabled` | `false` | Publish through the public tunnel when serving. |
| `tunnel.api_url` | hosted relay | Self-hosted relay API URL override. |

The generated config file documents every setting at its default value.

### State and logs

State locations:

- Linux: `$XDG_STATE_HOME/pcms`, or `~/.local/state/pcms`
- Windows: `%LOCALAPPDATA%\pcms`
- macOS: `~/.local/state/pcms`

The state directory holds the server log, audit log, process registry, tracked process output, and — once provisioned — the public-tunnel identity under `opentunnel/` (that identity is what makes the public address stable; treat it like a credential).

## Safety

`pcms` can control the machine it runs on. Treat the token like a password and expose the server only to clients you trust.

Recommended setup:

1. Keep the default bind, `127.0.0.1` (loopback only).
2. Reach it through a trusted tunnel (the built-in public tunnel below, another tunnel you control), a VPN, or a private network.
3. Keep the default shell allowlist unless you need full shell access.
4. Use read-only mode or tool deny lists for clients that do not need write access.
5. Rotate the token immediately if it may have leaked.

### Shell modes

Default mode is `allowlist`. Commands run directly without a shell, shell metacharacters are rejected, and the command name must be in `allowed_commands`.

The default `allowed_commands` are platform-native. On Unix they are a read-mostly set of Unix tools (`ls`, `cat`, `grep`, `echo`, `hostname`, `ping`, ...). On Windows they are native `System32` executables: `hostname`, `whoami`, `systeminfo`, `tasklist`, `quser`, `driverquery`, `getmac`, `ipconfig`, `netstat`, `ping`, `where`, `findstr`, `find`, `sort`, `fc`, `tree`. Unix names do not work on Windows — most have no `.exe`, and `echo`, `dir`, `type`, `copy`, `del`, and `ver` are `cmd.exe` built-ins, not executables, so allowlist mode cannot run them. Windows `find`/`sort` are `find.exe`/`sort.exe`, whose syntax differs from the Unix tools. Shells (`cmd`, `powershell`), GUI apps (`notepad`), mutating tools (`taskkill`, `robocopy`, `xcopy`), interactive pagers (`more`), and network fetchers (`curl`) are deliberately not defaulted on either platform. Full paths match by basename — `C:\Windows\System32\ping.exe` matches `ping` on Windows; quote paths containing spaces. An explicit `allowed_commands` in your `conf.toml` always overrides the default and is unaffected by platform default changes.

```toml
[safety.shell]
mode = "allowlist"
allowed_commands = ["ls", "cat", "echo"]  # Unix example; on Windows use e.g. ["hostname", "whoami", "ping"]
```

You can also block specific commands in every mode with `denied_commands` — deny wins over the allowlist and over `unrestricted`, so this is how you allow everything except a few commands:

```toml
[safety.shell]
mode = "unrestricted"
denied_commands = ["rm"]
```

`rm` is matched by basename, so `/usr/bin/rm`, `sudo rm`, and `rm` after `;` or `&&` are blocked too, while `echo rm` (`rm` as an argument) still runs. This is a guard rail, not a sandbox: a denied command can still be reached indirectly (for example `sh -c rm`, `python -c`, or a script that calls it), and deletion is still possible through other tools such as `delete_file`.

Other modes:

- `deny`: `shell_exec` and `start_process` always fail.
- `unrestricted`: full `sh -c` on Unix or `cmd.exe /C` on Windows.

`unrestricted` is root-equivalent for anyone holding the token. Enable it only when that is the intended access level.

### Read-only and tool policy

Read-only mode exposes only read-class tools:

```toml
[safety]
read_only = true
```

Tool allow and deny lists refine that policy. Deny wins over allow, and denied tools are hidden from `tools/list`.

```toml
[safety.tools]
allow = []
deny = ["shell_exec", "delete_file"]
```

### Path policy

Path roots can restrict file tools, download destinations, screenshot save paths, and explicit working directories.

```toml
[safety.paths]
allow = ["/home/user/projects"]
deny = ["/home/user/projects/private"]
```

The pcms config and state directories, `~/.ssh`, and `~/.gnupg` are always protected from file-tool access.

### Downloads and process kills

`download_file` accepts public HTTP and HTTPS targets by default. Loopback and private addresses, URL credentials, and unsafe redirects are rejected.

```toml
[safety.network]
allow_private = false

[safety.download]
allowed_hosts = []
```

`kill_process` kills tracked process trees by default. It verifies process identity before signalling so a reused PID is not killed by mistake.

```toml
[safety.kill]
allow_untracked = false
```

### Audit log

Tool calls are recorded in `<state dir>/audit.log` as JSON lines. Arguments are redacted and truncated, and file contents are not logged. Mutating tools fail closed if the audit write fails.

```toml
[safety.audit]
enabled = true
```

## Remote access

The default bind is `127.0.0.1` (loopback only). Setting `host = "0.0.0.0"` listens on all interfaces and makes the server LAN-reachable: do that only on a network you control, keep the token secret, and never expose it directly to the public internet without a deliberate network boundary. An explicit `host` in an existing `conf.toml` is unaffected by the default; a config that relied on the old default now binds loopback only.

Safer options:

- Bind to `127.0.0.1` and publish only that port through a trusted tunnel.
- Bind to a VPN or tailnet address and allow only trusted devices.
- Bind to a LAN address only on a network you control.

### Built-in public tunnel

pcms embeds an [OpenTunnel](https://opentunnel.xyz) client. It is off
by default and needs no account, API key, or configuration:

```bash
pcms tunnel enable    # provisions a stable public hostname, prints the URLs
pcms restart          # if pcms is already running
pcms tunnel status
pcms tunnel disable   # address is kept; re-enabling reuses it
```

Enabling publishes the server at `https://<id>.opentunnel.xyz`
(MCP at `https://<id>.opentunnel.xyz/mcp`). The identity is persisted
in the state directory, so the address is stable across restarts.
TLS terminates inside pcms: the relay routes by SNI and never sees
plaintext or the certificate private key. Anyone who knows the URL
can reach the server, and the bearer token is still required for
every MCP request (`/health` stays unauthenticated, as locally).
The GUI's Tunnel tab does the same enable/disable and shows the URLs
with copy buttons. A tunnel failure never stops the local server;
it is logged and retried.

To use a self-hosted relay instead of the hosted service, set:

```toml
[tunnel]
enabled = true
api_url = "https://relay.example.com"
```

When a tunnel presents every client as one source IP, failed-auth rate limiting also shares one bucket across those clients.

## Platform notes

### Linux

Screenshot capture uses the first available tool in this order: `scrot`, `gnome-screenshot`, then ImageMagick `import`. Install one if `take_screenshot` reports that no screenshot tool was found.

`pcms enable` installs a systemd user service. `pcms enable --now` also starts it.

### Windows

Config lives at `%APPDATA%\pcms\conf.toml`. State lives at `%LOCALAPPDATA%\pcms`.

`pcms enable` registers a Task Scheduler logon task named `pcms`. Registering it may require an elevated terminal (Run as administrator) or be restricted by Task Scheduler policy; if `schtasks` reports "Access is denied", `pcms enable` prints guidance and no login service was installed. `pcms disable` stops the server and deletes that task.

### macOS

Release builds target Apple Silicon. Desktop input and screenshot behaviour depend on macOS privacy permissions for the terminal or service running `pcms`. The graphical manager uses a LaunchAgent for start-on-login.

## Troubleshooting

Check the server first:

```bash
pcms status
curl http://127.0.0.1:8765/health
pcms logs
```

Common problems:

- **Config not found:** run `pcms init`.
- **Port already in use:** change `port` in `conf.toml`, then run `pcms restart`.
- **`pcms stop`/`pcms restart` refuse, server responding but not identified:** the server was started under a different config/state home (or service), so this CLI has no verified pid file for it and will not kill by port. Stop it from where it was started, or re-run with the same `XDG_CONFIG_HOME`/`XDG_STATE_HOME` (Windows: `%APPDATA%`/`%LOCALAPPDATA%`) it was started with. `stop` and `restart` exit 1 in this state and `restart` starts no second instance; `pcms status` prints the config/state paths it used.
- **HTTP 401:** send `Authorization: Bearer <token>` with the exact token from `conf.toml`.
- **HTTP 429:** too many failed auth attempts from that client IP. Wait for the rate-limit window to pass.
- **HTTP 503:** the concurrent request cap was reached. Retry after in-flight work finishes.
- **Shell command rejected:** the default allowlist rejects shell syntax and commands outside `allowed_commands`.
- **Download rejected:** the target resolved to a non-public address or fell outside `allowed_hosts`.
- **Screenshot tool missing:** install `scrot`, `gnome-screenshot`, or ImageMagick on Linux.
- **Desktop input does nothing:** confirm a graphical session is active and the operating system has granted input or screen-recording permission.

Rotate a leaked token with:

```bash
pcms rotate-token
```

The command prints the new token once. Update every client before discarding it.

## Development

Run the full gate before committing:

```bash
cargo build --release
cargo test --release
cargo clippy --release --all-targets -- -D warnings
cargo fmt --check
```

Project documents:

- [ARCHITECTURE.md](ARCHITECTURE.md) describes the design.
- [SECURITY.md](SECURITY.md) describes the threat model and safety controls.
- [TESTING.md](TESTING.md) describes the test suites.
- [CHANGELOG.md](CHANGELOG.md) records releases.

## License

MIT. See [LICENSE](LICENSE).
