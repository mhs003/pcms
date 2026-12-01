# AGENTS.md — pc-control-mcp (`pcms`)

Rules for anyone (human or agent) working in this repo. Follow them exactly;
do not improvise around the safety invariants.

## Commands

Run everything from the repo root.

```bash
cargo build --release                                  # build target/release/pcms
cargo test --release                                   # all tests (unit + integration)
cargo clippy --release --all-targets -- -D warnings    # must be zero warnings
cargo fmt                                              # format
cargo fmt --check                                      # verify formatting, no changes
```

Development server (foreground, scratch XDG dirs only — never the real home):

```bash
export XDG_CONFIG_HOME=/tmp/pcms-dev/config
export XDG_STATE_HOME=/tmp/pcms-dev/state
./target/release/pcms init   # writes a throwaway token to /tmp/pcms-dev/config/pcms/conf.toml
# set host = "127.0.0.1" and port = 18765 in that file
cargo run -- serve
```

- Test port is **18765**. Never test against port **8765** — that is the
  production default and a live server may be listening there.
- `pcms init` generates a fresh throwaway token for every test run.
  Never reuse, print, commit, or paste a real token. Test tokens live
  only in temp XDG dirs, never in the repo, a log, or a test.
- `pcms start` does **not** build the binary. Build first with
  `cargo build --release`, then run `./target/release/pcms start`.
- The integration tests (`tests/integration.rs`) already follow this rule:
  each test spawns its own server on a free loopback port with a fresh
  random token, lowered caps, and fresh temp XDG config/state dirs
  holding a generated `conf.toml`.

## Safety invariants — never break these

- **Auth on everything except `/health`.** Every route except the exact
  path `GET /health` requires `Authorization: Bearer <token>`. The
  `Bearer ` prefix is case-sensitive (capital B, one trailing space).
  Compare in constant time. Missing / malformed / wrong token → HTTP 401
  `{"error": "Unauthorized"}`. Auth is checked before the Host allowlist,
  so a request failing both sees 401. `/health/` (trailing slash) is NOT
  exempt.
- **Redaction on all client-facing errors and logs.** The redactor
  replaces, in this order: home directory → `~`, server directory (the
  state dir) → `<server-dir>`, token → `<token>` (only when the token is
  non-empty), then truncates to **500 characters** (characters, not
  bytes). Use `Redactor::safe_error` (`ClassName: message`) for tool and
  server errors. Never log or return a raw token, home path, or
  state-dir path.
  Exception: command text is logged raw by `shell_exec` / `start_process`
  (truncated to 200 chars) — never put a secret in a command string.
- **Resource caps (`conf.toml` key → default).** Never raise these without a
  design decision recorded in ARCHITECTURE.md:
  - `max_shell_timeout` → `600` (seconds; `shell_exec`
    `timeout` defaults to 30 and is clamped to `[1, cap]`)
  - `max_read_bytes` → `50 MiB`
  - `max_write_bytes` → `50 MiB`
  - `max_download_bytes` → `2 GiB`
  - `screen_max_edge` → `1568`
  - `screen_max_pixels` → `1150000` (either screen limit
    set to `0` disables that limit)
  - Log rotation: `server.log`, 10 MiB × 5 backups.
- **Whole-tree kills.** On `shell_exec` timeout, kill the entire process
  tree (descendants deepest-first, then the root) and discard partial
  output (`stdout ""`, `stderr "Timed out"`, `exit_code -1`,
  `timed_out true`). `kill_process` on a tracked PID kills its whole
  tree (TERM, wait 5 s, SIGKILL survivors, wait 5 s); on an untracked PID
  it kills only that PID. Never "fix" a kill by signalling only the root.
- **Registry atomicity.** `procs.json` is written via `procs.tmp` +
  rename, never in place. Startup runs GC over dead entries (zombies
  count as dead) and `get_process_output` reaps an entry — registry row
  plus temp stdout/stderr files — once the caller has seen a dead
  process's final output. The in-memory child-handle map is never
  persisted: after a restart a tracked job's exit code stays `null`.
- **One UI lock.** The five UI tools (`click`, `move_mouse`, `type_text`,
  `press_key`, `scroll`) serialise on the single async `Mutex` in
  `AppState` (`ui_lock`), held only for the input action itself.
  Coordinate mapping happens outside the lock. Never add a second lock
  or hold the lock across a screenshot or a sleep.
- **Blocking work off the async runtime.** Subprocess waits, file I/O,
  screenshots, and CPU sampling run on `spawn_blocking`. Never block a
  tokio worker thread: a blocked runtime stalls `/health`.
- **The config file is never committed.** `conf.toml` holds the bearer
  token and lives outside the checkout (`~/.config/pcms/`); there is no
  `.env` and no state in the repo. Never commit a token or a log file.
  The CLI refuses a missing token and refuses the placeholder token
  (`change-me-to-a-long-random-string`).

## Never touch

- Any directory outside this repo checkout.
- The production server on port 8765 — no testing, stopping, or
  restarting it.
- Real tokens or a real `conf.toml` — read them only through the config
  loader, never copy or print them.
- (Agents) Never run `pcms enable --now` against the production port.
  `enable` installs a start-on-login service; it is an operator action,
  not a test step.

## Repo layout

- `Cargo.toml` — crate `pcms` 0.8.0, single binary + library.
- `src/main.rs` — thin binary; all behaviour lives in the library.
- `src/lib.rs` — module list, `SERVER_NAME` / `VERSION` constants.
- `src/config.rs` — `conf.toml` (TOML) loading, defaults, XDG config/state-dir resolution, token generation, the `init` template.
- `src/auth.rs` — bearer-token check + Host allowlist (pure decision fn).
- `src/redact.rs` — error sanitisation (pure).
- `src/logging.rs` — `server.log` setup, size-based rotation.
- `src/screen.rs` — pure screen-space math (scale / size / mapping).
- `src/keys.rs` — pure keyboard event builders + Windows-only sender.
- `src/process_registry.rs` — `<state dir>/procs.json` persistence + GC.
- `src/mcp.rs` — JSON-RPC 2.0 dispatch for `POST /mcp`.
- `src/server.rs` — axum app, routes, auth middleware, rebind loop.
- `src/cli.rs` — `pcms` subcommands (`init`/`start`/`status`/`logs`/`stop`/
  `serve`/`restart`/`enable`/`disable`).
- `src/tools/` — one module per tool family + `mod.rs` (tool list,
  schemas, dispatch).
- `tests/integration.rs` — black-box tests against the real release
  binary; unit tests live in the modules they cover.

## Adding a new tool

1. Implement the handler in the matching `src/tools/<family>.rs`
   (new family = new file + `pub mod` line in `src/tools/mod.rs`).
2. Add its `ToolDef` (name, description, input schema) to `tool_defs()`
   in `src/tools/mod.rs`, its required args to `required_args()`, and
   its arm to `dispatch()`.
3. If it returns anything other than a dict, add the outcome variant
   and its rendering in `src/mcp.rs` (today only `take_screenshot`
   returns an image outcome).
4. Add unit tests in the tool module and at least one integration test
   in `tests/integration.rs` that exercises it through a real server.
5. Update README.md (tool list) and ARCHITECTURE.md (module map) in
   the same change.

## Adding a new subcommand

1. Add the variant (with doc comment = help text) to `Commands` in
   `src/cli.rs`.
2. Add its handler function and its arm in `run_cli()`.
3. Add an integration test in `tests/integration.rs` (the CLI
   `start`/`status`/`stop` cycle test is the pattern to copy).
4. Update README.md and ARCHITECTURE.md in the same change.

## Docs

- ARCHITECTURE.md is the design record. Update both files whenever a
  design decision changes; never let the code and the docs disagree
  silently. If they do disagree, the code wins — fix the doc, and say
  so in the change.
- README.md is the user-facing doc; CHANGELOG.md records releases.
  Keep all three consistent with the code.
