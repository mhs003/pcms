# Changelog

All notable changes to this project will be documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

This file records releases of `pcms` from 0.7.0 onward.

## [Unreleased]

## [0.20.1] — 2026-12-05

### Fixed

- `install.sh` actually shows the download progress bar now: `-s` (silent) was suppressing `--progress-bar` entirely, so the flag is `-fSL`, not `-fsSL`. Verified end to end in a scratch install dir.
- `pcms update` no longer dies on `GitHub returned 403 Forbidden`: the unauthenticated API limit is 60 requests/hour per network address, so when the API answers 403/429 (or is unreachable) the command now resolves the latest release from the `github.com/.../releases/latest` redirect instead, which does not count against the API limit.

## [0.20.0] — 2026-12-05

### Added

- `pcms update`: self-update from the latest GitHub release, with an animated progress bar while downloading (`pcms` and `pcms-gui`, checksum-verified against the published `.sha256`, installed into the user install directory; the config is never touched). `--check` only reports an available update; `--force` reinstalls. A running server keeps the old version until `pcms restart`. No update button was added to the GUI.
- Animated progress bars in the install scripts: `curl --progress-bar` / `wget --progress=bar:force` in `install.sh`, and a streaming `HttpClient` download with `Write-Progress` in `install.bat`.

## [0.19.0] — 2026-12-05

### Fixed

- `pcms-gui` is much faster to use: opening the config file or log folder no longer waits up to 3 s for the opener to exit; the 2-second status refresh no longer re-reads the log tails or spawns `systemctl`/`schtasks` every tick (autostart state is cached for 30 s, logs are only re-read on an explicit refresh); and the first window frame no longer blocks on a full status snapshot.
- A lost Vulkan graphics surface (`ERROR_SURFACE_LOST_KHR`) no longer crashes `pcms-gui` with a raw dependency panic: it now exits with a plain-language message pointing at the display / Vulkan driver.

## [0.18.0] — 2026-12-05

### Added

- `[safety.shell] denied_commands`: a block list for shell commands,
  refused in every mode (deny wins over the allowlist and over
  `unrestricted`). Matched by basename, including after `;` / `&&` /
  `||` / `|` and behind `sudo` / `doas`; arguments are never checked.
  Documented as a guard rail, not a sandbox.

## [0.17.1] — 2026-12-05

### Fixed

- Removed stray repeated spaces inside the Tunnel tab's explanatory
  text in `pcms-gui`.

## [0.17.0] — 2026-12-05

### Added

- Optional public tunnel (OpenTunnel), off by default. `pcms tunnel
  enable` provisions a stable public HTTPS hostname
  (`https://<id>.opentunnel.xyz`, MCP at `.../mcp`) with no account
  or API key, enables `[tunnel]` in `conf.toml`, and prints the
  URLs; `pcms tunnel disable` turns it off and keeps the address
  for re-enable; `pcms tunnel status` shows state, URLs, and the
  relay API in effect. `pcms status` shows the tunnel line when
  enabled. TLS terminates inside pcms (blind TLS), so the relay
  never sees plaintext; the bearer token is still required for
  every MCP request. A tunnel failure never stops the local server.
  `[tunnel] api_url` points at a self-hosted relay instead of the
  hosted default.
- `pcms-gui` gains a Tunnel tab between Overview and Logs: tunnel
  state, public/MCP URLs, relay API, enable/disable, and copy-URL
  buttons. Overview shows tunnel state and the public MCP URL as a
  quick reference only.

## [0.16.1] — 2026-12-04

### Changed

- Removed the vendored `xattr` copy (`vendor/xattr`) and the
  `[patch.crates-io]` entry. `xattr` is now used purely as a
  crates.io dependency; `libc` is pinned below 0.2.190, whose
  removal of `ENOATTR` on Linux is what `xattr 0.2.3` (pulled in
  through GPUI) does not compile against.

## [0.16.0] — 2026-12-04

### Added

- `pcms-gui --help` / `-h` and `pcms-gui --version` / `-V` now print
  and exit 0 without opening a window (previously the flags were
  ignored and the window launched). Any other argument prints an
  error plus usage to stderr and exits 2, also without a window.
  Running `pcms-gui` with no arguments still opens the
  Power Control Manager window, and the `pcms` CLI is unchanged.
- `install.bat` now creates (or overwrites) a per-user Start Menu
  shortcut, `Power Control Manager`, pointing at the installed
  `pcms-gui.exe` with the install directory as its working
  directory, so the manager appears in Start/search. It follows
  `PCMS_INSTALL_DIR`; if the shortcut cannot be created the
  installer warns and still succeeds.
- `install.sh` on Linux now installs (or overwrites) a
  `Power Control Manager` desktop entry at
  `${XDG_DATA_HOME:-~/.local/share}/applications/power-control-manager.desktop`,
  with `Exec` pointing at the installed `pcms-gui` (following
  `PCMS_INSTALL_DIR`), so the manager appears in application
  launchers. Failure warns and the install still succeeds.

### Fixed

- On Windows, `pcms-gui` is now a GUI-subsystem binary: launching
  it from Explorer or the Start Menu no longer opens a blank
  terminal window, and there is no console whose closing could
  kill the GUI. `--help`/`--version`/error output still appears
  when run from a terminal (the binary attaches to the parent
  console for those paths only, allocating one if there is no
  parent console; redirected output is left untouched).

## [0.15.0] — 2026-12-04

### Changed

- **Default bind is now loopback.** The default `host` changed from
  `0.0.0.0` (all interfaces) to `127.0.0.1`. An explicit `host` in an
  existing `conf.toml` is unaffected; a config that relied on the
  default now binds loopback only, so LAN clients can no longer
  reach it until `host = "0.0.0.0"` (or a specific LAN/tailnet IP)
  is set explicitly. The generated `conf.toml` template and the
  Agent Skill bundle now say so, with the token warning for
  all-interfaces exposure.

### Fixed

- `pcms stop` / `pcms restart` when a server is responding but this
  CLI cannot identify it as its own (no verified pid file for this
  config/state home, e.g. started under different
  `XDG_CONFIG_HOME`/`XDG_STATE_HOME`): `stop` no longer prints
  "already stopped" and `restart` no longer falls through against
  the still-running server. Both refuse with exit 1, print the
  responding URL plus config/state/pid-file paths and how to stop
  it from where it was started, and never kill by port; `restart`
  starts no second instance. `pcms status` keeps exit 0 for that
  responding server and now also prints the config/state/pid-file
  paths. Stopping a verified server, and `stop` with nothing
  responding ("already stopped", exit 0), are unchanged.
- Windows `pcms enable`: before `schtasks /Create`, any existing
  `pcms` task is queried (read-only); on failure the `schtasks`
  stdout/stderr, the existing-task result, and guidance are printed
  (likely needs an elevated terminal — Run as administrator — or is
  blocked by Task Scheduler policy / a protected existing task;
  check `schtasks /Query /TN pcms`), stating that no login service
  was installed. A `/Run` failure now also prints stdout and says
  the task was created but not started. Windows `enable` itself is
  not verified by this change.

## [0.14.0] — 2026-12-04

### Changed

- The default `[safety.shell] allowed_commands` are now
  platform-native. On Windows the default is native `System32`
  executables only: `hostname`, `whoami`, `systeminfo`, `tasklist`, `quser`, `driverquery`, `getmac`, `ipconfig`, `netstat`, `ping`, `where`, `findstr`, `find`, `sort`, `fc`, `tree`. Previously the Unix list was used on
  Windows too, where most names have no `.exe` and `echo`/`dir`/
  `type`/`copy`/`del`/`ver` are `cmd.exe` built-ins, not
  executables, so allowlist mode was effectively broken there.
  Shells (`cmd`, `powershell`), GUI apps (`notepad`), mutating
  tools (`taskkill`, `robocopy`, `xcopy`), interactive pagers
  (`more`), and network fetchers (`curl`) are deliberately not
  defaulted. Windows `find`/`sort` are `find.exe`/`sort.exe`, whose
  syntax differs from the Unix tools. The Unix default list is
  unchanged, and an explicit `allowed_commands` in an existing
  `conf.toml` is unaffected — only the defaults changed. The
  generated `conf.toml` template and the Agent Skill bundle now show
  the current platform's names. `unrestricted` remains an explicit,
  root-equivalent opt-in.

### Fixed

- Allowlist tokenizing on Windows no longer eats backslashes:
  `C:\Windows\System32\ping.exe` tokenizes intact and matches
  `ping` by basename (case-insensitive, `.exe` stripped), quoted
  paths with spaces work, and backslash path arguments are kept
  verbatim. Inside double quotes on Windows a backslash escapes
  only `"` and `\`. Shell metacharacters outside quotes are still
  rejected, and Unix escape semantics are unchanged. This applies
  to both `shell_exec` and `start_process`, which share the gate.

## [0.13.1] — 2026-12-04

### Fixed

- `disk_usage` with a `path` now finds the containing filesystem on
  Windows: mount matching normalises verbatim (`\\?\`) prefixes, bare
  drives (`C:`), drive-letter case, and separators on both sides, and
  matches the longest mount point on a path-segment boundary.
- Spawn failures in `shell_exec` and `start_process` now name the
  path that is actually missing — the program when the working
  directory exists, the working directory when it does not — instead
  of always blaming `working_dir`.
- Tool failures returned as an `{"error": ...}` dict now carry
  `isError: true` at the MCP layer (payload unchanged), instead of
  looking like successful results.

### Added

- `read_file` accepts `encoding = "base64"` as an explicit request
  for base64 content, the same shape as the binary fallback.

## [0.13.0] — 2026-12-04

### Added

- `install.sh` (Linux/macOS) and `install.bat` (Windows) install
  scripts. Running one downloads the latest GitHub release,
  verifies the `.sha256` checksums, and installs `pcms` and
  `pcms-gui` into the user's own space (`~/.local/bin`, or
  `%LOCALAPPDATA%\pcms\bin` on Windows, which is also added to the
  user `PATH`). `PCMS_INSTALL_DIR` and `PCMS_VERSION` override the
  destination and release.

## [0.12.2] — 2026-12-04

### Changed

- The `pcms-gui` footer now shows the current version and a link to
  the repository instead of the previous explanatory line.

## [0.12.1] — 2026-12-03

### Changed

- The `pcms-gui` window title and in-window heading now read
  **Power Control Manager**.
- `pcms-gui` now uses embedded Fira Code for all manager text,
  including labels, buttons, paths, and logs, on every platform.

### Fixed

- `pcms-gui` **Open config file**, **Open state folder**, and
  **Open log folder** buttons now open through the platform opener
  directly and report failures in the manager instead of silently
  doing nothing.

## [0.12.0] — 2026-12-03

### Added

- Separate `pcms-gui` GPUI manager binary for Linux, Windows, and
  macOS. Running `pcms-gui` opens a manager window with live status,
  endpoint/MCP URL, process and health version, start-at-login state,
  safety posture, config/state paths, and a live log tail.
- Medium manager buttons for creating the config when missing,
  starting, stopping, restarting, enabling or disabling
  start-on-login, refreshing, opening the config file, and opening
  the state/log folder. The manager has no text inputs or textareas.
- Release assets now include both `pcms` and `pcms-gui` for each
  platform, each with a SHA256 checksum file.

### Changed

- The `pcms` CLI is unchanged and gains no `gui` subcommand. The
  manager delegates lifecycle actions to the sibling `pcms` CLI, or
  one found on `PATH`; on macOS its start-on-login buttons manage a
  LaunchAgent running `pcms serve`.

## [0.11.1] — 2026-12-03

### Fixed

- GitHub releases are now created automatically when the Cargo
  package version is bumped on master. The workflow creates the
  matching tag at the pushed commit, builds the platform binaries,
  and publishes them with SHA256 checksum files; tag pushes and
  manual workflow runs remain available for repairs.

## [0.11.0] — 2026-12-03

### Added

- Agent Skills support: the new read-only `get_agent_skills` MCP tool
  returns a current-machine `pcms/SKILL.md` bundle covering visible
  tools, safety posture, configuration, CLI commands, and operating
  rules without including the bearer token.
- `pcms skills` prints the same skill locally, `--json` prints the
  machine-readable bundle, and `--output <directory>` writes
  `pcms/SKILL.md` under that directory.

## [0.10.3] — 2026-12-03

### Changed

- README rewritten from scratch: shorter install and quick-start flow,
  grouped tool reference, current configuration and safety guidance,
  remote-access notes, platform notes, and troubleshooting.

## [0.10.2] — 2026-12-03

### Fixed

- macOS release build compiles: enigo key variants unavailable on
  macOS (`Insert`, `LMenu`, `Numlock`, `ScrollLock`, `PrintScr`,
  `Pause`, F21-F24) are cfg-gated, with left-Alt mapped to `Alt` and
  the rest reported unsupported.

## [0.10.1] — 2026-12-02

### Changed

- README title is now `Power Control MCP Server`, completing the
  final `pcms` naming consistency pass.

### Fixed

- Garbage TOML mutation test accepts invalid mutated config values
  (for example a tab inside `host`) as a load error instead of
  panicking; the failing proptest seed is recorded.
- Release workflow uses the supported `macos-15` Apple-silicon
  runner and sets `GH_REPO` for `gh release` commands run outside a
  checkout.

## [0.10.0] — 2026-12-02

### Added

- Hardcore testing: property tests (proptest) for redaction,
  screen math, keyboard builders, config load/rotation, and the
  path guard; garbage/fuzz-style tests (arbitrary bytes/JSON/TOML,
  mutations, garbage arguments for all 23 tools under a
  side-effect whitelist); bounded stress tests (16 clients × 25
  mixed calls, registry races, token rotation under load) and
  soak tests. CI runs one step per test kind. New docs:
  SECURITY.md (threat model, audit findings F1–F24) and
  TESTING.md (test kinds, bounds, coverage honesty). Release
  workflow hardened: least-privilege permissions
  (`contents: write` only on the release job), full test suite
  in the validate job, idempotent release create/upload.

- Eight new tools (23 total): `search_files` (recursive name-substring
  search with optional content-substring filter, capped and
  paginated), `edit_file` (single exact-match replacement, atomic
  write, refuses 0 or 2+ matches), `file_stat` (metadata without
  following symlinks), `copy_file` / `move_file` (regular files only,
  overwrite only with `overwrite=true`, cross-filesystem move falls
  back to copy+delete), `delete_file` (directories need
  `recursive=true`; protected paths, home and root always refused),
  `list_processes` (pid/name/CPU/memory/start time, paginated) and
  `disk_usage` (per-filesystem totals, or one path's filesystem).
  `search_files`/`file_stat`/`list_processes`/`disk_usage` are allowed
  in read-only mode (8 read tools visible); the other four are
  mutating and audit-logged fail-closed (`old_text`/`new_text` are
  omitted from audit entries). `list_directory` gains additive
  `offset`/`limit` pagination with `total`/`next_offset` fields.

- Windows support: config/state paths resolve via the `dirs` crate
  (config `%APPDATA%\pcms\conf.toml`, state `%LOCALAPPDATA%\pcms`;
  a legacy `%USERPROFILE%\.config\pcms\conf.toml` is still used when
  the new location has no config yet; Linux XDG paths unchanged).
  `pcms enable [--now]` registers a Task Scheduler logon task
  (generated XML with restart-on-failure, least privilege) and
  `pcms disable` ends and deletes it; `pcms start` launches detached
  (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`); `pcms stop`
  terminates the identity-verified server tree via `taskkill`
  (previously a no-op off Unix); server PID discovery on Windows uses
  sysinfo (name `pcms.exe`, exe is this binary, `serve` in argv,
  state-dir cwd when readable). Windows runtime remains unverified
  until run on Windows — CI proves build + clippy only.

- Safety controls: `[safety] read_only`, `[safety.tools] allow/deny`
  (deny > allow > read-only; hidden tools are filtered from
  `tools/list` and fail like unknown tools; names validated at
  startup), `[safety.paths] allow/deny` roots for file tools,
  download destinations, screenshot save paths and explicit working
  directories, always-on read protection for `~/.ssh`, `~/.gnupg`,
  `conf.toml` and the state dir (writes there were already refused),
  and a JSONL audit log at `<state dir>/audit.log`
  (`[safety.audit] enabled`, default on; arguments redacted and
  truncated, file contents never logged, denied attempts recorded,
  mutating tools fail closed when an audit write fails). `pcms
  status` and the startup log print a safety posture summary.
  Note: `read_file`/`list_directory` on the state dir or
  `conf.toml` now fail, and every tool call writes an audit entry
  unless `[safety.audit] enabled = false`.

- `kill_process` kill policy: only jobs started via `start_process`
  can be killed by default, and only after verifying the live
  process's start time against the one captured at spawn (registry
  entries now record it), so a reused PID is never killed — the stale
  entry is dropped and the job reports as not running. Legacy entries
  without a start time fail closed with a restart-the-job message.
  The new `[safety.kill] allow_untracked = true` opt-in allows killing
  other PIDs alone (never their tree); PID 1, the server itself, and
  members of the server's process group are always refused. Tracked
  jobs now spawn in their own process group on Unix. **Breaking:**
  killing arbitrary PIDs now fails unless `allow_untracked` is set.

- `[safety.shell]` controls for `shell_exec` / `start_process`, default
  `mode = "allowlist"`: no shell, metacharacters rejected, argv[0]
  must be in `allowed_commands` (new read-mostly default list; no
  curl/wget, interpreters/shells, or git), exec'd directly.
  `mode = "unrestricted"` restores full `sh -c` / `cmd.exe /C`;
  `mode = "deny"` disables the shell tools. **Breaking:** commands
  using pipes/redirects/`;` now fail unless unrestricted is set.

- Self-protection: `write_file`, `download_file` destinations and
  explicit `take_screenshot` save paths refuse targets resolving into
  the pcms config/state dirs or onto the running binary.

- `download_file` SSRF guard: only http/https URLs without embedded
  credentials; targets resolving to non-public addresses (loopback,
  private, link-local, CGNAT, documentation, reserved — including
  IPv4-mapped IPv6) are rejected unless the new
  `[safety.network] allow_private = true` is set; the new
  `[safety.download] allowed_hosts` list optionally restricts download
  hosts (exact or subdomain). Redirects are followed manually (max 20)
  with every hop re-validated and the connection pinned to the
  validated addresses. Safety settings live under `[safety.*]` tables
  in `conf.toml`.

- Background-process caps under `[safety.process]`:
  `max_processes = 32` concurrently tracked jobs (enforced under the
  registry lock), `output_disk_cap_bytes = 10485760` per output
  stream and `ttl_secs = 86400` job lifetime, both enforced by a
  watcher that kills over-cap jobs; orphaned job output files are
  swept at startup.

- `list_directory` caps: `max_list_entries = 10000` and
  `max_list_depth = 32`; the result now carries `"truncated": bool`.

- UI argument bounds validated before the UI lock/display (clicks
  1–100, move duration 0–30 s, type interval 0–5 s, text ≤ 100 KiB,
  screenshot delay 0–10 s, scroll ±10000; non-finite rejected, never
  clamped), matching schema min/max, and a 60 s per-call deadline
  for UI blocking work.

- Log bounds: `pcms start` rotates `run.log` past 10 MiB (× 5
  backups) instead of truncating it; `pcms logs` tails by seeking
  from the end and follows in bounded chunks, resetting after
  rotation.

### Changed

- Final project/server name is `pcms`: MCP `serverInfo` name and
  `/health` `server` field now report `pcms`, and CLI/service
  descriptions use `pcms` consistently.

### Fixed

- Hardening lows: screenshot capture stays direct-argv (a save path
  with spaces/quotes is one argument); shell/start audit log lines
  escape control characters and redact current and retired (last 4)
  tokens, so a command cannot forge log lines or leak a rotated
  token; Windows token files are created with `create_new` plus a
  best-effort owner-only DACL, and capture geometry uses checked
  math with a pixel cap; a corrupt `procs.json` is renamed aside and
  recovered from `procs.json.bak`, loaded registry entries are
  validated (output paths must be `pcms-*.out/err.txt` in the temp
  dir) and `remove` re-validates before unlinking; Host headers and
  `allowed_hosts` entries are parsed strictly (bracketed IPv6,
  port 1-65535, no whitespace/`@`/`/`); config numeric ranges are
  validated at load with `ERROR: ... in <path>` messages; unknown
  tool arguments are rejected with JSON-RPC -32602; the unused
  `tracing-appender` dependency is removed.

- `read_file` now rejects anything that is not a regular file (devices
  such as `/dev/zero`, FIFOs, sockets) without opening it, reads
  regular files through a streamed cap of `max_read_bytes` (so a file
  that grows after the stat check, or understates its size like
  `/proc` files, is still bounded), and reports the size actually
  read. Directories keep their `IsADirectoryError`.

- `shell_exec` output is capped per stream by the new
  `max_shell_output_bytes` setting (default 1 MiB): excess output is
  drained and discarded so the command never blocks on a full pipe,
  and a truncated stream ends with an `[output truncated: ...]`
  marker. Reader collection is time-bounded, so a grandchild holding
  a pipe open can no longer hang the call.

- `get_process_output` reads at most `max_process_output_bytes`
  (new setting, default 1 MiB) from the end of a job's output file,
  dropping the partial first line and prefixing
  `[output truncated]` when the cap cut into the file.
  `tail_lines <= 0` returns empty output without reading.

- Request bodies are capped (413 past the limit) at
  `max(64 MiB, max_write_bytes * 4/3 + 1 MiB)`, so a base64
  `write_file` at the write cap still fits while unbounded bodies no
  longer buffer in memory. Auth runs first: an unauthenticated
  oversize body still gets 401.

- Failed authentication is rate-limited per client IP
  (`auth_failure_limit`, default 20 failures per 60 s): further
  attempts get 429 with `Retry-After` until the window passes, and a
  successful auth clears the bucket. Concurrent requests are bounded
  (`max_concurrent_requests`, default 32; excess gets 503 with
  `Retry-After`). `/health` is exempt from both.

- Tokens shorter than 32 characters are refused: `serve`/`start`
  fail naming the config file (never echoing the token), a reload to
  a short token keeps the old token serving, and a short configured
  token never authorises anything.

## [0.8.0] — 2026-12-02

Breaking change: configuration moves from environment variables and a
`.env` file to a single TOML file. See the README's Configuration
section (including "Migrating from 0.7.0").

### Added

- `pcms init`: creates the config dir and writes `conf.toml` with a
  securely generated random token (32 bytes from the OS CSPRNG, hex)
  and all other settings at their defaults, commented. File 0600,
  parent dir 0700. Refuses to overwrite an existing file and never
  prints the token.
- `pcms serve` / `start` with a missing `conf.toml` fail with an error
  naming the exact path and pointing at `pcms init`.
- `pcms rotate-token`: generates a fresh token (32 random bytes from
  the OS CSPRNG, hex), rewrites only the `token` line in `conf.toml`
  in place (comments, other settings, and formatting preserved;
  atomic write, file stays 0600; a malformed file is an error and is
  left untouched), SIGHUPs a running server so it switches to the new
  token immediately with no restart (background jobs undisturbed),
  and verifies the new token works and the old one is rejected (401).
  Prints the new token exactly once. With no server running it just
  updates the file. The server reloads only the token: via SIGHUP on
  Unix, and on every platform — including Windows, where SIGHUP does
  not exist — via a background task that polls `conf.toml`'s mtime
  every 2 s and reloads on change (rotation lands within ~2 s);
  every other setting still requires a restart.

### Changed

- Configuration is now `$XDG_CONFIG_HOME/pcms/conf.toml` (else
  `~/.config/pcms/conf.toml`). Same setting names and defaults, in TOML
  form (`token`, `host`, `port`, `allowed_hosts`, `max_shell_timeout`,
  `max_read_bytes`, `max_write_bytes`, `max_download_bytes`,
  `screen_max_edge`, `screen_max_pixels`). Unknown keys are rejected.
- No `.env` anywhere: `.env.example` is deleted, no dotenv loading, no
  environment variable is read. Legacy variables from the old setup,
  if present, are ignored with a one-line note — they can no longer
  leak another server's settings into this binary.
- Runtime state moves out of the project directory to
  `$XDG_STATE_HOME/pcms/` (else `~/.local/state/pcms/`): `run.pid`,
  `run.log`, `procs.json`, `server.log`. Nothing runtime-written lives
  in the checkout anymore.
- `pcms enable` writes a systemd user unit with no `EnvironmentFile`
  and no project-directory reference: `ExecStart=<absolute path>
  serve`, `WorkingDirectory=<state dir>`, `Restart=on-failure`. The
  state dir as working directory is what the PID-ownership guard
  checks, so `pcms status` / `stop` recognise the service-started
  server.
- `pcms --version` prints `pcms 0.8.0`; `/health` and `system_info`
  report version `0.8.0`.
- Package description rewritten to describe `pcms` standalone.

### Removed

- Environment-variable / `.env` configuration entirely (see above).

### Migration from 0.7.0

- Run `pcms init`, then copy your settings from `.env` into
  `~/.config/pcms/conf.toml` — same names, without the prefix (`token`,
  `host`, `port`, ...); `allowed_hosts` takes a list, e.g.
  `allowed_hosts = ["my-host.example.ts.net"]`, or a comma-separated
  string. Delete `.env` afterwards. Old variables are ignored, so an
  unmigrated setup fails loudly at startup instead of silently serving
  with defaults.
- If you used `pcms enable`, re-run it: the old unit referenced the
  project directory's `.env` file and must be replaced.


## [0.7.0] — 2026-12-01

Initial release.

### Added

- A single server binary, `pcms`, built with `cargo build --release`.
  No runtime to install.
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
  `pcms`; version `0.7.0` (shown by `/health` and by
  `system_info`'s `server_version` field; `pcms --version` prints
  `pcms 0.7.0`).

### Changed

- The project and binary are named `pcms`.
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
- The server is a single self-contained binary; the `pcms`
  CLI has no build step.

### Compatibility

- All 15 MCP tools, with their names, parameters, defaults, and return
  shapes: `shell_exec`, `read_file`, `write_file`, `list_directory`,
  `system_info`, `start_process`, `get_process_output`, `kill_process`,
  `download_file`, `take_screenshot`, `click`, `move_mouse`, `type_text`,
  `press_key`, `scroll`.
- All configuration keys and defaults, including the resource caps
  and the screen limits (`screen_max_edge`, `screen_max_pixels`,
  `0` disables).
- Auth: bearer token required at startup, constant-time comparison,
  `/health` the only unauthenticated route, HTTP 401
  `{"error": "Unauthorized"}` otherwise; DNS-rebinding protection off by
  default, opt-in via `allowed_hosts`.
- Error sanitisation (home directory → `~`, server directory →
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
  numeric config values, auth-vs-host-check ordering, `/health` methods,
  `get_process_output` `tail_lines` edge cases, exact JSON-RPC error
  codes for malformed requests) are listed in the README's
  "Open questions" section rather than decided here.
