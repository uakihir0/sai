# Agent notes

## Environment

- `cargo`/`rustc` on PATH are mise shims with no configured version and fail.
  Build/test with the rustup toolchain bin first on PATH:
  `PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH" cargo check ...`
- Building or executing large test binaries directly from `target/` on this
  external volume can stall in macOS policy/dyld checks. For local validation,
  use an internal-disk target dir such as `CARGO_TARGET_DIR=/tmp/sai-target`;
  test binaries then run without the copy-to-`/tmp` workaround. On this machine
  `/tmp` directories can disappear during long-running sessions, so prefer
  stable paths under `$HOME/tmp` for long-lived target dirs, source archives,
  and rebase worktrees.
- Never share one `CARGO_TARGET_DIR` between worktrees on different branches:
  a validation build in a scratch worktree relinks `debug/sai` in place, so
  probe programs silently run against the wrong branch's binary and every
  feature probe reads as a false regression. Give each long-lived worktree
  its own target dir, and rebuild the probe binary after any validation run
  that shared one.

## Verification

- Integration shard: `cargo test -p sai_cli --test check_empty_source`
- Workspace unit tests: `cargo test --workspace`
- Format: `cargo fmt --check` (run `cargo fmt` before committing)

## Workflow

- Do not push doc-only commits to a PR branch while its CI is pending — every
  push re-triggers the full three-platform matrix. Pin design-doc findings on
  a separate branch or hold them until after merge.
- `crates/sai_cli/tests/check_empty_source.rs` is a large repetitive test file
  that conflicts on almost every stacked PR (branches append test functions at
  the same tail anchor). Naive union merging corrupts it (unclosed delimiters).
  The reliable resolution: start from current main's file, extract the branch's
  complete added test functions (`#\[test\]\nfn name() {` through the next test
  or EOF) from the branch version, append them to main's content, apply any
  deliberate deletions separately, then validate the integration shard before
  pushing.
- GitHub branch protection is not configured; macOS CI jobs queue for hours
  while ubuntu/windows finish in ~10-25 minutes. Merging once ubuntu passes is
  established practice here (windows/macOS cancellations on superseded merge
  commits are just concurrency effects).
- Probe programs quickly with a scratch package: `sai.package` containing
  `package acme:empty @ 0.1.0` / `compiler ^0.1` / `source "src"` /
  `targets { wasm32-core, wasm32-wasi }` plus a `src/lib.sai`. sai syntax notes:
  arrays are `Array<I32, 4>` (not `[I32; 4]`), logical operators are the
  keywords `and`/`or`/`not`, bitwise-not is `~` (not `!`), labels are written
  `'outer: loop` with a colon, mutable bindings use `var`, records are
  `type P { x: I32 }` with `P(x: 1)` construction, methods need explicit
  receivers (`self: borrow Self`).

## Remaining scan-mirror gaps and parity holes

- Tuple-scrutinee `match` in `-> Str` bodies now covers the kernel's
  path-scrutinee composite slice and inline tuples with definite element
  shapes, positional tuple/slice patterns, primitive literal leaves, enum
  constructor leaves, and statement/scalar/composite/loop positions. Inline
  scrutinee elements that need unconstrained numeric inference (bare numeric
  literals, pure-literal arithmetic, and shapeless shift results) still gate
  scan-side although the kernel accepts them. Inline array literals now infer
  definite element shapes, including numeric literals and seeds constrained
  by a peer, while all-numeric arrays and nominal-element arrays remain
  gated. Operator elements with a
  definite operand (`a + 1`, comparisons, logical operators, unary operators)
  now infer and diagnose exactly in both checkers. Record nominal tuple
  elements participate as opaque identities in both checkers; direct field
  projection from a destructured record leaf remains outside both checkers'
  tuple-match slice.
- Record-shaped enum constructor patterns now mirror MISSING_FIELD,
  DUPLICATE_FIELD, RECORD_FIELD_NEEDS_NAME, and unknown/named-field wording
  and spans scan-side. One remaining structural hole is binding-with-subpattern
  shorthand (`Shape.Circle(x @ _, y)`): the kernel accepts it when `x` is
  unused, while the scan mirror still reports UNKNOWN_FIELD because payload
  leaf resolution only handles plain `sub: None` binding puns.
- Enum constructor payload mutable bindings now follow the kernel's
  context-sensitive boundary: direct enum matches admit only value bindings,
  while tuple-scrutinee constructor leaves also admit `var` bindings. Borrow
  bindings gate in both positions.
- Unannotated composite literals with nested peer-free operator trees
  (`var ys = [(1 + 2) + a, 3]` unannotated), exact composite-projection
  elements (`var ys = [pair.0, 2]`), and unannotated tuple-literal
  destructuring (`let (a, b) = (x, 1)`) still need deeper scan-side inference.
  Concrete-peer arithmetic, direct integer-literal arithmetic, comparisons,
  logical operators, shifts, and method-call leaves infer; projected receivers
  and composite-projection leaves remain gated because numeric holes in
  inferred source composites need provenance-aware constraint propagation
  rather than an early `I64`/`F64` default. Annotated forms fully work.
- Scan-side inference for mutated literal seeds (`var total = 0.0` accumulated
  then method-called) — needs the deep literal-pin machinery in
  `str_seed_resolve`/`str_default_unresolved_literals`.
- METHOD_NOT_FOUND precision: scan gates unknown-method calls where the kernel
  diagnoses. Evaluated and deferred as low ROI (complex diagnostic emission path).
- Assignment positions with composite/composite mismatches validate exactly, but
  kernel-gated shapes (match/if yielding composites against scalar expectations)
  gate in both checkers — verified parity, do not "fix".
