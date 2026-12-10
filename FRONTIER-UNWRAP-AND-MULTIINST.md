# unwrap + multi-instantiation — the two biggest corpus frontiers (2026-12-10 analysis)

## unwrap: 57/110 corpus packages use `.unwrap()` — the single highest-frequency gate

- 733 of the uses are in `assert` test statements; receiver shapes are
  index-exprs (`ordered[position]`), plain vars, call results
  (`validation.required_block_size(...).unwrap()`)
- Spec stage: unwrap is technically a Stage-2 item (16.1.6) — Stage 1 has
  Option/Result as types/variants only. BUT implementing early is legal
  (staging is a MUST-provide floor), and all typecheck ingredients are
  stage-1: `panic`/`unreachable` exist with C-Never coercion (body.rs:1326),
  Never type exists, builtin inherent-method dispatch exists for primitives.
- ZERO packages use closure methods (.map/.filter) — no closure machinery
  needed for the unwrap slice.

### Implementation shape (designed, not started)

- Scan keys each unwrap call-site hir_id with the payload type (sidecar
  pattern like constructor sites); kernel reads it for the result type.
- v0 scope: mono-instantiation bodies only — payload type = the body's
  unique Option instantiation. Most corpus uses are mono-instantiation.
- Receiver shapes needed: plain vars (binding_instantiations), index
  elements of Array<Option<T>> (composite element sidecar), call results
  (per-callsite output instantiation machinery exists).
- Kernel: extend builtin method dispatch — receiver Nominal(option_def),
  method `unwrap`, result type from keyed site. Diverging None branch is a
  panic — typecheck-level it's just Never-coercible, no codegen concern
  for `sai check`.

## multi-instantiation architecture (the deep one)

Probe-verified facts:
- `fn f(x: Option<M>, y: Option<U32>) -> U32 { 0 }` FAILS — conflicting
  SIGNATURE mentions never sign ("Signatures are internally
  mono-instantiation (conflicting ones never sign)" lib.rs:31550).
  Signature-level relaxation is a large architectural epic — corpus mostly
  does NOT need it (conflicts arise through locals/call returns).
- Tail-position cross-instantiation match NOW WORKS (post seeding hoist):
  `let sensor = make() /* Option<M> */; match sensor { Some(v) =>
  Some(v.n), None => None }` as a TAIL passes.
- The same match BOUND TO A LOCAL fails even annotated:
  `let out: Option<U32> = match sensor {...}` FAIL while tail passes.
  Same-instantiation let-bound matches pass — position is irrelevant,
  instantiation flow verification for the match VALUE is the gap.
- scan-instrumentation fact: no gate in lib.rs:20850-21460 fires for the
  signature-conflict case (it never reaches body scan).

### negative knowledge round 3 (do not re-probe)

- `for i in 0..n` range loops PASS, `break` PASS, `i -= 1` PASS,
  `arr[0] = Some(1)` index-assign of Option elements PASS.
- ipv4-subnet-planner additionally needs: unwrap (ordering.sai),
  pub const POOL_CAPACITY cross-file (const items!).
- array literals of call results in tail position PASS.

## immediate queue re-ranked

1. **unwrap v0 (mono-instantiation)** — highest corpus leverage by far
   (57 packages). Design above.
2. let-bound cross-instantiation match values — needed by drinking-water
   detection.sai (6 sites). Architectural, hard.
3. pub const cross-file items — ipv4-subnet-planner + 18 others use named
   constants; earlier analysis said permanently incompatible at stage 0 —
   RE-VERIFY whether const items are stage-gated or just unimplemented.
