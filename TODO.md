<!-- TODO Reviewed 2026-11-20. -->

# Task tracking

Reviewed November 20, 2026. Recheck [live issues](https://github.com/john-cd/book_tooling/issues)
before starting work.

## Review evidence

At `9a7b290`, `just cargo test --workspace --locked --offline` passed 428 tests, including the
Unicode CLI regression and doctests. `just cargo clippy --workspace --all-targets --locked
--offline -- -D warnings`, `just format-check`, and `dprint check` also passed. Human review
markers remain pending.

## Hosted verification

On `develop`, [CI](https://github.com/john-cd/book_tooling/actions/runs/48701581407) passed at `ea7a5123` after the dependency lockfile refresh.
The [development image build and pinned tool checks](https://github.com/john-cd/book_tooling/actions/runs/48683202702)
passed on GitHub-hosted Linux at `2ad39502`.
Hosted cache export and reuse are tracked in [#107](https://github.com/john-cd/book_tooling/issues/107).
