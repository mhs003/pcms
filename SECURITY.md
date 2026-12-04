# Security policy — pcms

`pcms` exposes one PC's shell, filesystem, processes, screen, and
input devices to MCP clients over HTTP. Read this before exposing
it anywhere.

## Threat model

- **The bearer token is the credential, and it is powerful.** With
  the default configuration (`[safety.shell] mode = "allowlist"`)
  a token holder can run allowlisted commands directly (no shell),
  read and write files the server user can reach (outside the
  protected dirs below), start and kill tracked background jobs,
  download files through the SSRF guard, and drive the UI
  (screenshot, click, type, press keys, scroll).
- **`[safety.shell] mode = "unrestricted"` makes the token
  root-equivalent** on the host (arbitrary `sh -c` / `cmd.exe /C`
  as the server user). It is an explicit opt-in, never the default.
  `mode = "deny"` disables the shell tools entirely.
- **The default shell allowlist is not a sandbox.** Allowlisted
  commands such as `cp`, `mv`, or `find` on Unix (or `ipconfig` /
  `sort` on Windows, which have mutating options) can still touch
  user files and system state, and shell argv paths are not
  path-checked (only an explicit `working_dir` is). For a hard boundary combine
  `[safety] read_only`, `[safety.tools]` deny lists,
  `[safety.paths]` roots, or shell `deny`.
- **Network posture:** the server speaks plain HTTP with no TLS.
  The default bind is `127.0.0.1` (loopback only);
  `host = "0.0.0.0"` (all interfaces, LAN-reachable) is an explicit
  opt-in for networks you control. Run it on a private network (a
  tailnet is strongly recommended; bind to the tailnet IP via
  `host` in `conf.toml`). Never expose the port directly to the
  public internet. On Windows, `pcms enable` (Task Scheduler logon
  task) may require an elevated terminal; an "Access is denied"
  failure installs no login service. `allowed_hosts`
  (Host-header allowlist, off by default) is DNS-rebinding
  protection, not a substitute for network isolation.
- **Token custody is the operator's job.** The token lives only in
  `conf.toml` (mode 0600 on Unix; owner-only DACL best-effort on
  Windows), is never committed, and is redacted — current and last
  four retired tokens — from error strings, logs, and audit
  entries. Success data (command output, file contents) is
  returned verbatim, so never put a secret in a command string or
  a file a client can read. Rotate with `pcms rotate-token`.
- **`/health` is unauthenticated by design** and reveals only
  `{"status": "ok", "server": "pcms", "version": ...}`.
  Every other route requires `Authorization: Bearer <token>`
  (constant-time comparison). Failed auth is rate-limited per
  client IP (`auth_failure_limit`, default 20 per 60 s; behind a
  tunnel presenting one shared source IP all clients share one
  bucket), concurrent requests are bounded
  (`max_concurrent_requests`, default 32), request bodies are
  capped, and tokens under 32 characters are refused.

## Built-in protections

- **Shell allowlist by default:** commands are tokenized, shell
  metacharacters outside quotes are rejected, argv[0]'s basename
  must be in `[safety.shell] allowed_commands`, and argv is exec'd
  directly. The default list is platform-native and read-mostly:
  Unix tools on Unix, native `System32` executables on Windows
  (Unix names and `cmd.exe` built-ins such as `echo`/`dir`/`type`
  are not executables and cannot run in allowlist mode on Windows;
  full paths match by basename). No curl/wget, interpreters/shells,
  GUI apps, or mutating tools (`taskkill`, `robocopy`) are
  defaulted. `unrestricted` remains an explicit, root-equivalent
  opt-in.
- **SSRF guard on `download_file`:** http/https only, no URL
  credentials, optional `[safety.download] allowed_hosts`, and
  every resolved address must be public (loopback, private,
  link-local including cloud metadata, CGNAT, documentation, and
  reserved ranges rejected, including IPv4-mapped IPv6) unless
  `[safety.network] allow_private = true`. Redirects (max 20) are
  followed manually with every hop re-validated and the
  connection pinned to the validated addresses.
- **Path guards:** `[safety.paths]` allow/deny roots for file
  tools, download destinations, screenshot save paths, and
  explicit working directories (deny wins; symlinks and `..` are
  resolved before comparing). Always on top: writes into the
  pcms config/state dirs, `~/.ssh`, `~/.gnupg`, or onto the
  running binary are refused, and reads of `~/.ssh`, `~/.gnupg`,
  `conf.toml` itself, and the state dir are refused.
- **Tool gating:** `[safety] read_only` plus `[safety.tools]`
  allow/deny (deny > allow > read-only). Hidden tools disappear
  from `tools/list` and fail exactly like unknown tools.
- **Kill policy:** `kill_process` only kills jobs started via
  `start_process`, identity-verified by process start time so a
  reused PID is never killed. `[safety.kill] allow_untracked`
  opts in to killing other PIDs alone (never their tree); PID 1,
  the server itself, and its process group are always refused.
- **Audit log:** every `tools/call` is appended as JSONL to
  `<state dir>/audit.log` with redacted, truncated arguments
  (file contents and typed text are never logged). Mutating tools
  fail closed when the audit write fails; denied attempts are
  recorded. `[safety.audit] enabled = false` turns it off.
- **Resource caps** on shell timeout/output, file read/write
  size, download size, background-process count/output/TTL,
  directory listing, UI arguments, and log rotation — see the
  README's Configuration and Security sections.

## Audit findings F1–F24 (fixed in 0.10.2)

A full audit of the tool surface produced 24 findings. All are
fixed; the table records the fix and the config knob (if any)
that controls the behaviour now.

| ID | Severity | Finding | Fix | Config knob |
|----|----------|---------|-----|-------------|
| F1 | Medium | `read_file` could read devices/FIFOs and unbounded or size-understating files into memory | Non-regular files rejected without opening; streamed read capped at `max_read_bytes` | `max_read_bytes` |
| F2 | Medium | `shell_exec` output unbounded; a grandchild holding the pipe could hang the call | Per-stream output cap with drain-and-discard, truncation marker, time-bounded collection | `max_shell_output_bytes` |
| F3 | Medium | `get_process_output` read whole job output files | Tail read capped at `max_process_output_bytes`, partial first line dropped | `max_process_output_bytes` |
| F4 | Medium | Request bodies buffered without limit | Body cap `max(64 MiB, max_write_bytes * 4/3 + 1 MiB)`, 413 past it, auth first | `max_write_bytes` |
| F5 | Medium | No failed-auth rate limiting (token brute force) | Per-IP failure limit with 429 + `Retry-After`; success clears the bucket | `auth_failure_limit` |
| F6 | Medium | Unbounded concurrent requests | Concurrency bound with 503 + `Retry-After`; `/health` exempt | `max_concurrent_requests` |
| F7 | Medium | Short/empty tokens could serve | Tokens under 32 chars refused at startup and on reload, never authorised | — |
| F8 | High | `download_file` SSRF (private/metadata addresses, redirects, DNS rebinding) | Public-address-only guard, per-hop redirect re-validation, connection pinning | `[safety.network] allow_private`, `[safety.download] allowed_hosts` |
| F9 | High | Arbitrary shell execution by default | Allowlist mode by default (tokenized, metacharacters rejected, direct exec); unrestricted is opt-in | `[safety.shell] mode`, `allowed_commands` |
| F10 | High | File tools could overwrite pcms config/state/binary | Always-on self-protection for writes (and reads of token/state/`~/.ssh`/`~/.gnupg`) | `[safety.paths]` on top |
| F11 | High | `kill_process` could kill any PID, including a reused one | Tracked-only by default, start-time identity verification, protected PIDs | `[safety.kill] allow_untracked` |
| F12 | Medium | Background processes unbounded (count, output disk, lifetime) | Count cap under the registry lock; watcher enforces per-stream disk cap and TTL; orphan sweep | `[safety.process]` |
| F13 | Medium | `list_directory` unbounded entries/depth | Entry/depth caps with `truncated: true` | `max_list_entries`, `max_list_depth` |
| F14 | Medium | UI arguments unbounded; logs unbounded | UI ranges validated before the UI lock (never clamped), 60 s UI deadline; log rotation and bounded tail/follow | — |
| F15 | Low | Screenshot save path could break out of capture argv | Direct-argv capture; a path with spaces/quotes is one argument | — |
| F16 | Low | Log injection via command text; rotated tokens could leak into logs | Control characters escaped in log lines; current + retired tokens redacted | — |
| F17 | Low | Windows token file creation could follow a pre-planted file | `create_new` plus best-effort owner-only DACL | — |
| F18 | Low | Capture geometry arithmetic could overflow | Checked math with a pixel cap | `screen_max_edge`, `screen_max_pixels` |
| F19 | Low | Corrupt `procs.json` lost the whole registry | Corrupt file renamed aside; recovery from `procs.json.bak` | — |
| F20 | Low | Registry entries trusted blindly (output paths, unlink) | Loaded entries validated; `remove` re-validates before unlinking | — |
| F21 | Low | Host headers / `allowed_hosts` parsed loosely | Strict parsing (bracketed IPv6, port 1–65535, no whitespace/`@`/`/`) | `allowed_hosts` |
| F22 | Low | Config numbers unchecked (wraps, disabled caps) | Every numeric range validated at load with `ERROR: ... in <path>` | all numeric keys |
| F23 | Low | Unknown tool arguments silently ignored | Rejected with JSON-RPC -32602, in pre-validation and at dispatch | — |
| F24 | Low | Unused `tracing-appender` dependency in the tree | Dependency removed; `cargo audit` + `cargo deny` gate in CI | `deny.toml` |

## Reporting a vulnerability

Please report security issues privately to the maintainer rather
than in a public issue — a public report against a tool whose
token is root-equivalent in unrestricted mode puts every operator
at risk before a fix ships. Include the version (`pcms
--version`), the relevant `[safety.*]` configuration, and a
minimal reproduction against a scratch instance (never against a
production server or with a real token). You should expect an
acknowledgement, a fix or a documented mitigation, and credit in
the changelog if you want it.

## Supported versions

Only the latest release is supported with security fixes. The
version in `Cargo.toml` is the single source of truth; see
CHANGELOG.md for what changed in each release.
