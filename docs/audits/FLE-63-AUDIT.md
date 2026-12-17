# FLE-63 audit: behavior-preserving code reduction

Base SHA: `b680c23b9d93f3c1efe7405f98cfc2be583b13cf` (`origin/main`, fetched 2026-12-17).

Surveyed paths:
- `crates/another-core`
- `crates/another`
- `scripts`
- `crates/another-top` is not present at this base, so there was nothing there to audit.

Open PR scan:
- `gh pr list --repo tamler/another --state open` on 2026-12-17 showed #387, #388, #389, #390, #393, #394, #395, #396, #397, #398, #401 and #402 plus docs and roadmap PRs (#391, #392, #399, #400).
- `gh pr view 386` showed #386 is already merged at this base, so it is not an open-file blocker anymore.
- Follow-on reductions from `main` should avoid every file touched by the still-open core PRs above. Those candidates are marked `deferred: touched by open PR`.
- #393 already reduces duplication in `board`, `resources`, `atomic_write` and `publish`, so those files were not selected again here.

| File:line | Kind | Est. lines saved | Risk | Touched by open PR? | Follow-up note |
|---|---|---:|---|---|---|
| `crates/another-core/src/stats.rs:356,381` | `push.woke` and daemon `transport.wake` do nearly the same wake counting and `WakeRecord` assembly. A shared helper can remove the duplicated bookkeeping without changing output. | 20-30 | low | yes: #401 | deferred: touched by open PR |
| `crates/another-core/src/checkout.rs:37` and `crates/another/src/needs.rs:325` | `needs::word` can reuse the already-public `another_core::shell_word` after its existing `clean()` pass, which keeps the current behavior and tests while trimming the duplicate quoting body. | 6 | low | yes: #401 | deferred: touched by open PR |
| `crates/another/src/transport/herdr.rs:73,265` | `ask` and `wake` both turn `run_bounded` success output into `Answer`; `status` and `list` already share `ask`. A small helper could remove the repeated `Answer` assembly without changing transport behavior. | 6-10 | low | yes: #401 | deferred: touched by open PR |
| `crates/another/src/daemon.rs:216,266` | `systemd_unit` and `task_xml` both extract and validate `exe`, `home` and `log` before they apply their platform-specific quoting. Only that setup is shared. | 6-8 | medium | no | Worth doing after the tiny safe cleanup |
| `crates/another-core/src/repo.rs:150` | `join_lexical` still branches on `rel.is_absolute()` even though `Path::join` already handles that lexically. Collapsing only that branch trims a few lines without touching `read_small` or `lexical`. | 3-4 | low | no | Smallest safe cleanup left from this pass |
| `crates/another-core/src/transport.rs:744,774,1157,1163` | Weak-session rows repeat the blank-session-id SQL predicates for load, delete and update paths. This is reducible, but the file is already under active wake and presence work. | 12-20 | medium | yes: #390 | deferred: touched by open PR |
| `crates/another/src/cli.rs:2998` and nearby subcommand wiring | CLI command wiring still has some repeated option plumbing, but `cli.rs` is active in several open PRs and is not a safe place for follow-on reduction from `main`. | 10-20 | medium | yes: #388, #389, #390, #394, #395, #396, #397, #147 | deferred: touched by open PR |

## Recommended follow-on order

1. `repo.rs` `join_lexical` branch cleanup
2. `daemon.rs` shared `systemd_unit` and `task_xml` setup helper
3. Re-check the deferred `stats.rs`, `checkout.rs` plus `needs.rs`, and `transport/herdr.rs` rows after #401 lands
4. Re-check the deferred `transport.rs` and `cli.rs` rows after their current open PRs land
