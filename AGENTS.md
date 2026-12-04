# AGENTS.md

Rules for anyone (human or agent) working in this repo. Follow them exactly;
do not improvise around the safety invariants.

## Commands

Run everything from the repo root.

```bash
cargo build --release                                  # build target/release/pcms
cargo test --release                                   # all tests (unit/property/garbage/integration/stress)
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

## Git identity

- Every commit uses the user's global git config (`git config --global
  user.name` / `user.email`). Never author or commit as "Lotus" /
  `lotus@local`. Check the identity before committing if unsure.

## Workstation safety — standing rule (outranks speed and completeness)

- Work only in scratch space you created yourself: temp dirs (mktemp-style
  under /tmp), temp XDG_CONFIG_HOME/XDG_STATE_HOME, and this repo. Never
  read, write, move, or delete anything in the user's home directory
  outside those and the repo — no ~/Documents, ~/Downloads, no dotfiles,
  no other projects, no system paths. Exceptions, already approved:
  reading the original repo (read-only), a read-only /health GET on port
  8765, and `git push` to the pcms remote at the end.
- Destructive tools are tested only on files the test itself created in
  its own scratch dir. Delete/move/overwrite tests never target real user
  files, never target anything outside the scratch dir, and never run with
  a recursive flag against a non-scratch path. A "big tree" is generated
  inside scratch and only that scratch dir is deleted afterwards.
- No system changes: no sudo, no package installs, no systemctl changes
  to real services, no `pcms enable` against the real HOME (enable tests
  use a temp HOME/XDG only), no display-manager/session interaction, no
  reboots, no network configuration changes. If a step would need one,
  stop and record it as unverified instead.
- Bounded everything: cap test file sizes (kilobytes to small megabytes,
  never hundreds of MB), cap test process counts and runtimes, cap disk
  usage; check `df` before any write-heavy test. Clean up every temp dir,
  probe file, test server, and background process when its check finishes
  — verify with pgrep/ss that nothing is left.
- End-of-run workstation check (mandatory before reporting): original repo
  untouched (`git status` exactly as found), production server on 8765
  healthy (read-only /health), no stray pcms/test processes or listeners,
  no unexpected files in the home directory, and this tree clean with its
  commits. If anything about the machine's state looks different from when
  you started (other than the intended repo changes), say so explicitly —
  do not hide it.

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
- **Token rotation is reload, never restart.** `pcms rotate-token`
  rewrites only the `token` line in `conf.toml` (atomic, 0600) and the
  running server reloads it: SIGHUP to the single server PID on Unix
  (direct `libc::kill(pid, SIGHUP)`, never the process-group
  `signal_pid`), and on every platform — including Windows, where
  SIGHUP does not exist — the server's config-file watcher, which
  polls `conf.toml`'s mtime every 2 s. The server swaps the live
  token in the redactor; the old token is rejected (401) as soon as
  the reload lands and background jobs keep running. `rotate-token`
  verifies both from inside the command (retrying briefly to cover
  the watcher delay) and exits 1 if verification fails. The new token
  is printed exactly once by `rotate-token` and nowhere else; after a
  swap the new token is the one redacted and the old token is not.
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
- `~/.ssh/` — NEVER read, list, or open anything under it, for any
  reason, not even to "check" it. (Running `git push` over SSH is fine —
  ssh uses the key itself. If a push fails on auth, report it to the
  user; do not go digging in `~/.ssh/` to debug it.)

## Repo layout

- `Cargo.toml` — crate `pcms` 0.17.0, two binaries (`pcms`, `pcms-gui`) + library.
- `src/main.rs` — thin `pcms` CLI/server binary; behaviour lives in the library.
- `src/bin/pcms-gui.rs` — thin `pcms-gui` binary; no args opens the GPUI manager window, `-h`/`--help` and `-V`/`--version` print and exit 0, other args exit 2 with usage (no window). Windows GUI-subsystem binary; only help/version/error paths attach/allocate a console. The GUI is never a `pcms` subcommand.
- `install.sh` / `install.bat` — user-space installers that download the latest GitHub release, verify checksums, install both binaries, and register the manager launcher (Linux `.desktop` entry / Windows per-user Start Menu shortcut; failure warns, install still succeeds).
- `assets/fonts/` — embedded Fira Code weights + OFL license for `pcms-gui`.
- `src/gui/` — GPUI manager window and only the necessary UI components (medium buttons, labels, status display, tabs, theme); no text inputs or textareas.
- `src/manager.rs` — GUI backend snapshots/actions; delegates lifecycle actions to the sibling/`PATH` `pcms` CLI and never exposes the token.
- `src/lib.rs` — module list, `SERVER_NAME` / `VERSION` constants.
- `src/config.rs` — `conf.toml` (TOML) loading, defaults, XDG config/state-dir resolution, token generation, the `init` template, in-place token replacement (`rotate_token_in_file`).
- `src/auth.rs` — bearer-token check + Host allowlist (pure decision fn).
- `src/redact.rs` — error sanitisation; also the live token store (`token()` / `set_token()`, swapped on SIGHUP).
- `src/logging.rs` — `server.log` setup, size-based rotation.
- `src/screen.rs` — pure screen-space math (scale / size / mapping).
- `src/keys.rs` — pure keyboard event builders + Windows-only sender.
- `src/process_registry.rs` — `<state dir>/procs.json` persistence + GC.
- `src/mcp.rs` — JSON-RPC 2.0 dispatch for `POST /mcp`.
- `src/server.rs` — axum app, routes, auth middleware (reads the live token from the redactor), rebind loop, token reload (SIGHUP on Unix, config-file mtime watch on every platform).
- `src/cli.rs` — `pcms` subcommands (`init`/`start`/`status`/`logs`/`stop`/
  `serve`/`restart`/`rotate-token`/`enable`/`disable`/`skills`/
  `tunnel enable|disable|status`).
- `src/tunnel.rs` — optional public tunnel (embedded `opentunnel`
  client crate): identity under `<state dir>/opentunnel`, stable
  public hostname, failure-isolated serving task, display info.
  Off by default; never enable it against the real config in tests.
- `src/tools/` — one module per tool family + `mod.rs` (tool list,
  schemas, dispatch).
- `tests/integration.rs` — black-box tests against the real release
  binary; unit tests live in the modules they cover.
- `tests/property.rs` / `tests/garbage.rs` / `tests/stress.rs` —
  property, garbage/fuzz-style, and stress/soak suites (shared
  harness in `tests/common/mod.rs`); see TESTING.md.
- `SECURITY.md` — security policy, threat model, audit findings
  F1–F24. `TESTING.md` — test kinds, bounds, coverage honesty.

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

## Commit discipline — every commit is a verified green state

- Before ANY commit: `cargo build --release`, `cargo test --release`
  (full suite), `cargo clippy --release --all-targets -- -D warnings`,
  `cargo fmt --check` — all green, plus `git status` showing only
  intended files. Never commit a red state, never commit with failing or
  skipped tests, never commit "WIP" or "fix later" — if it is not green,
  keep working in the working tree until it is.
- Small, atomic, reviewable commits: one logical change per commit (one
  fix, one tool, one feature), with a clear message saying what and why
  (conventional style: `area: what changed`). A reviewer must be able to
  read the history top to bottom and understand the project evolving.
- Commit early and often — but only green states. Do not hoard a day's
  work into one giant commit; land each finished piece as soon as it is
  green.
- No junk in commits: no scratch files, no probe scripts, no temp
  configs, no commented-out code, no unrelated drive-by edits. Check
  `git status` and `git diff --stat` before every commit.
- Every meaningful user-visible pushed change must bump semver
  appropriately (patch for fixes, minor for features/breaking changes
  while pre-1.0) and update `CHANGELOG.md` in the same commit/push.
  No meaningful push without a version/changelog decision.

## Testing

- Kinds: unit (`--lib`), property + garbage
  (`--test property --test garbage`), integration
  (`--test integration`), stress/soak (`--test stress`). CI runs
  one step per kind; the local gate is the full
  `cargo test --release`. Details and bounds: TESTING.md.
- Property tests use constrained generators so the invariant is
  the real contract. A failing property writes
  `tests/proptest-regressions/*.txt` — commit that file with the
  fix, never gitignore it.
- Garbage tests obey a side-effect whitelist: mutating tools only
  ever get invalid arguments; valid executions are read-class
  tools against scratch paths only. Never add a valid
  screenshot/shell/download/write/kill call to a garbage test.
- Stress/soak tests stay bounded (fixed client/call counts, 60 s
  timeouts, finite producers). The real-binary soak is
  `#[ignore]`d with its manual command in TESTING.md.
- Coverage is reported (cargo llvm-cov artifact + job summary)
  with no threshold gate. Quote a coverage number only with the
  commit and date it was measured at; never inflate it.

## Release gate checklist

- A Cargo package version bump pushed to master automatically
  creates the matching tag and GitHub release. Do not create a
  manual tag for a version that was not bumped in that push.
- Before any release: full gate green locally (build, test,
  clippy, fmt), CI green on master, `Cargo.toml` version is the
  release version, CHANGELOG.md has a `## [X.Y.Z]` section for it
  (the release workflow extracts it as the notes and fails
  without it), README/ARCHITECTURE/SECURITY/TESTING consistent
  with the code.
- The release workflow (`.github/workflows/release.yml`) runs on
  master pushes, `vX.Y.Z` tags, and manual dispatch. On master it
  releases only when the Cargo package version changed from the
  push's previous commit. It validates the changelog section and
  full test suite, builds Linux + Windows x86_64 (required) and
  macOS aarch64 + Linux aarch64 (best-effort), packages both `pcms`
  and `pcms-gui` for each platform, then creates the tag and GitHub
  release with SHA256 files. Only the release job has
  `contents: write`.

## Docs

- ARCHITECTURE.md is the design record. Update both files whenever a
  design decision changes; never let the code and the docs disagree
  silently. If they do disagree, the code wins — fix the doc, and say
  so in the change.
- README.md is the user-facing doc; CHANGELOG.md records releases;
  SECURITY.md is the security policy/threat model; TESTING.md is
  the test record. Keep all of them consistent with the code.
