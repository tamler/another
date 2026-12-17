# FLE-63 audit: behavior-preserving code reduction

Base SHA: `b680c23b9d93f3c1efe7405f98cfc2be583b13cf` (`origin/main`, fetched 2026-12-17).

Surveyed paths:
- `crates/another-core`
- `crates/another`
- `scripts`
- `crates/another-top` is not present at this base, so there was nothing there to audit.

Open PR scan:
- `gh pr list --repo tamler/another --state open` on 2026-12-17 showed #388, #389, #390, #393, #394, #395, #396, #397, #398 plus docs and roadmap PRs.
- `gh pr view 386` showed #386 is already merged at this base, so it is not an open-file blocker anymore.
- Follow-on reductions from `main` should avoid every file touched by the still-open core PRs above. Those candidates are marked `deferred: touched by open PR`.
- #393 already reduces duplication in `board`, `resources`, `atomic_write` and `publish`, so those files were not selected again here.

| File:line | Kind | Est. lines saved | Risk | Touched by open PR? | Follow-up note |
|---|---|---:|---|---|---|
| `crates/another-core/src/stats.rs:356,381` | `push.woke` and daemon `transport.wake` do nearly the same wake counting and `WakeRecord` assembly. A shared helper can remove the duplicated bookkeeping without changing output. | 20-30 | low | no | Good first follow-on candidate |
| `crates/another-core/src/checkout.rs:37` and `crates/another/src/needs.rs:325` | Same shell-safe single-quote escaping rules live in two places. A shared helper in `another-core` would remove duplicate quoting logic and keep existing tests. | 10-18 | low | no | Good first follow-on candidate |
| `crates/another/src/transport/herdr.rs:159,206,227` | `map_wake`, `map_status` and `map_list` each rebuild the same unreadable-answer detail strings, and wake/status both hand-build `Answer` from `run_bounded` output. | 12-20 | low | no | Good second-wave candidate |
| `crates/another/src/templates.rs:147,160` | Text listing and JSON listing both walk `TEMPLATES` directly. A small shared serializer/view layer would trim repeated field formatting code. | 8-12 | low | no | Safe but smaller payoff |
| `crates/another/src/plugin.rs:89,107,120` | Platform-specific executable naming and launch setup are already split by `cfg`, but a shared suffix / command-builder helper could trim repeated `Command::new(...).args(...)` and filename formatting. | 6-10 | low | no | Small cleanup only |
| `crates/another/src/daemon.rs:169,216,266` | The three service-definition writers repeat environment validation, path escaping and command-line assembly. A helper layer could shrink this, but the file is large and the escaping rules are easy to disturb. | 18-30 | medium | no | Worth doing only after lower-risk items |
| `crates/another-core/src/repo.rs:141,150,156` | Path-text helpers (`read_small`, `join_lexical`, `lexical`) can be tightened into a smaller helper surface and reduce repeated path normalization code. | 6-10 | low | no | Optional cleanup |
| `scripts/e2e-install.sh:39,44` | `expect` and `reject` share the same grep-and-fail plumbing and could collapse into one assertion helper without changing test coverage. | 4-8 | low | no | Optional cleanup |
| `crates/another/src/hooks.rs:351` | The hook wrapper still carries another copy of the same single-quote shell escaping logic used in `checkout` and `needs`. | 4-6 | low | yes: #389, #397, #147 | deferred: touched by open PR |
| `crates/another-core/src/transport.rs:744,774,1157,1163` | Weak-session rows repeat the blank-session-id SQL predicates for load/delete/update paths. This is reducible, but the file is already under active wake/presence work. | 12-20 | medium | yes: #390 | deferred: touched by open PR |
| `crates/another/src/cli.rs:2998` and nearby subcommand wiring | CLI command wiring still has some repeated option plumbing, but `cli.rs` is active in several open PRs and is not a safe place for follow-on reduction from `main`. | 10-20 | medium | yes: #388, #389, #390, #394, #395, #396, #397, #147 | deferred: touched by open PR |

## Recommended follow-on order

1. `stats.rs` wake bookkeeping helper
2. shared shell-word quoting helper for `checkout.rs` and `needs.rs`
3. `transport/herdr.rs` unreadable-answer helper if another reduction PR is wanted later
