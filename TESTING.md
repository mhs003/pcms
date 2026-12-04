# Testing — pcms

The full local gate is:

```bash
cargo build --release
cargo test --release
cargo clippy --release --all-targets -- -D warnings
cargo fmt --check
```

`cargo test --release` runs every kind below. CI
(`.github/workflows/ci.yml`) runs the same suite split into one
step per kind, plus clippy/fmt (Linux and Windows), `cargo audit`
+ `cargo deny`, and a coverage report.

## Test kinds

| Kind | Location | Command | In CI | Bounds |
|------|----------|---------|-------|--------|
| Unit | `src/**/*.rs` (`#[cfg(test)]`) | `cargo test --release --lib` | yes, own step | Pure functions and module behaviour; temp scratch dirs only |
| Property | `tests/property.rs` | `cargo test --release --test property` | yes, with garbage | proptest, default 256 cases per property; constrained generators (below) |
| Garbage / fuzz-style | `tests/garbage.rs` | `cargo test --release --test garbage` | yes, with property | Arbitrary bytes/JSON/TOML and mutations; side-effect whitelist (below) |
| Integration | `tests/integration.rs` | `cargo test --release --test integration` | yes, own step | Real binary, free loopback port, temp XDG homes, fresh random token per test |
| Stress / concurrency | `tests/stress.rs` | `cargo test --release --test stress` | yes, own step | 16 clients × 25 calls, 60 s timeouts, finite `sleep` jobs only |
| Soak (in-process) | `tests/stress.rs` | (same command) | yes | 100 warmup + 1000 mixed calls; fd/RSS/state-file stability on Linux |
| Soak (real binary) | `tests/stress.rs` | manual, see below | no (`#[ignore]`) | 1000 sequential pings against a spawned scratch server |

The integration suite also asserts that the separate `pcms-gui`
binary is built, that `pcms --help` has no `gui` subcommand, and
that `pcms-gui --help`/`-h`/`--version`/`-V` print and exit 0 and an
unknown argument exits 2 — all without opening a window, so they
run headlessly (including on Windows CI, where captured
stdout/stderr pipes must not be replaced by a console). The GUI
argument parser itself is unit-tested in `src/bin/pcms-gui.rs`. The
manager backend's health parsing, file-URL escaping, and macOS
LaunchAgent plist generation are unit-tested. Opening the actual GPUI
window is a bounded manual smoke check against scratch XDG dirs, not
part of the automated suite.

Shared harness for the garbage/stress targets lives in
`tests/common/mod.rs` (in-process `AppState` builder + real-binary
server on a free loopback port with temp XDG homes).
`tests/integration.rs` keeps its own harness.

## Safety rules for tests

These outrank coverage and convenience (see also AGENTS.md):

- Scratch only: temp dirs under `/tmp`, temp
  `XDG_CONFIG_HOME`/`XDG_STATE_HOME`, this repo. Never the real
  home, never real user files, never `~/.ssh` (not even to check
  it exists).
- The production port (8765) is never tested against; a read-only
  `GET /health` is the only permitted contact. Test servers bind
  free loopback ports with fresh random tokens.
- Bounded everything: finite producers only (no endless output),
  capped file sizes, capped process counts and runtimes, explicit
  timeouts. Destructive operations target only files the test
  itself created in its own scratch dir.
- No sudo, no package installs, no `systemctl` against the real
  HOME, no live display interaction. UI tools are tested only for
  validation behaviour that needs no display.
- Cleanup: spawned servers/jobs are terminated and scratch dirs
  removed, including on failure (drop guards).

## Property tests

`tests/property.rs` pins invariants of the pure modules with
proptest. Generators are constrained so the invariant is the real
contract: redaction filler cannot itself contain the token,
screen desktops are realistic positive sizes, config values are
inside documented ranges except where the property is rejection.

Covered: redaction (secrets embedded anywhere never leak, 500-char
cap, idempotence on piecewise messages, log escaping), screen
math (`scale_for`/`image_size`/`to_desktop`/
`check_point_possibly_inside`/`round_half_even`), keyboard
builders (combo order/flags/extended set, arbitrary strings never
panic and error as `ValueError:`, text events as UTF-16 down/up
pairs including surrogate pairs), config round-trip + unknown-key
and port-range rejection, token rotation in the file (non-token
lines byte-identical, mode 0600 on Unix, malformed file
unchanged), and the path guard (under-root allowed, `..`/symlink
escape refused, sibling-prefix not a false positive).

**Regression seeds:** when a property fails, proptest writes
`tests/proptest-regressions/<target>.txt`. Those files are
**committed with the fix**, never gitignored, so the exact
failing case replays forever. `.gitignore` carries a comment
recording this policy.

## Garbage tests

`tests/garbage.rs` feeds arbitrary bytes, recursive arbitrary
JSON, and mutations of valid requests (truncation, type swaps,
deep nesting, invalid UTF-8, BOM, empty input, a 1 MiB string) to
`handle_raw`, asserting a well-formed JSON-RPC 2.0 envelope with
status 200/202/400 and no panic. Garbage arguments are dispatched
to all 24 tools under a side-effect whitelist: mutating tools get
only invalid arguments (wrong types, missing/unknown args,
protected or nonexistent scratch paths, out-of-range UI values, a
rejected download scheme, an untracked kill PID); the only valid
executions are read-class tools against scratch paths. No valid
screenshot/shell/download/write/kill call is made. Arbitrary and
mutated TOML must never panic `load_from`, and token rotation on
a mutated file either fails leaving it byte-identical or succeeds
with the new token loading.

## Stress and soak

`tests/stress.rs` is bounded by construction: 16 clients × 25
mixed safe calls (400 requests, all 200) inside 60 s; concurrent
start/get/kill-unknown registry races with finite `sleep 2` jobs
(unknown PIDs are refused, never signalled); token rotation under
load (old token ends 401, new token 200, no 5xx); and an
in-process soak of 100 warmup + 1000 mixed calls asserting fd
count, RSS (< 50 MiB growth), and state-file-count stability on
Linux.

The real-binary soak is ignored by default so the gate stays
fast. Run it manually:

```bash
cargo test --release --test stress real_binary_soak_1000_pings -- --ignored --nocapture
```

Manual smoke (scratch instance only, never production):

```bash
export XDG_CONFIG_HOME=/tmp/pcms-smoke/config
export XDG_STATE_HOME=/tmp/pcms-smoke/state
./target/release/pcms init
# set host = "127.0.0.1" and port = 18765 in the generated conf.toml
./target/release/pcms start
curl http://127.0.0.1:18765/health
./target/release/pcms status
./target/release/pcms stop
rm -rf /tmp/pcms-smoke
```

## Coverage

CI runs `cargo llvm-cov --release --summary-only` and uploads the
summary as an artifact and job summary. **There is no coverage
threshold gate** — the numbers are reported honestly, not gated,
and a fake 100% threshold must not be added.

Measured example: **82.97% line coverage** (7746 lines, 1319
missed) at commit `d74127e` on 2026-12-02, from the CI coverage
artifact of run 46932109042. That is a snapshot of that commit,
not a promise about any other tree.

## Windows test gap

CI builds and clippy-checks both binaries for the Windows target
(`x86_64-pc-windows-msvc` on `windows-latest`) on every change,
and the pure builders behind the Windows paths are unit-tested on
Linux. The full test suite is **not** run on Windows: the
integration tests exercise Unix-only paths (systemd
enable/disable, `/proc` liveness, Unix signals) that have not
been evaluated there, and no Windows runtime smoke run has been
done. Do not claim Windows runtime behaviour as verified until
it has been exercised on a real Windows machine. The same applies
to live screenshot capture/resize, enigo input against a real
display, and start-on-login actually firing at login.
