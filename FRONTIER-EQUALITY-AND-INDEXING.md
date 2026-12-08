# Equality/indexing probe matrix (post-#702 binary)

## Works
- Plain non-generic enum equality incl. unit variants (`x == Q.Valid`) — #701
- Range iteration `for i in 0..n` and range bindings as indexes when the
  bound is USize-typed (`0..n` where n: USize, `0..xs.len()`)
- Variable indexing `xs[i]` with i: USize (param or local); arith expr indexes
- Module-qualified calls `util.double(x)` cross-file
- Indexed call args `takes(xs[0])` primitive+nominal — PR #702

## Gaps (confirmed probes)
- **Generic Option equality is entirely unseeded**: `x == y` for
  `x, y: Option<U32>` FAILS even for simple copy locals; `x == Option.None`,
  `x == Some(3)`, `x == Option.Some(3)` all FAIL. Non-generic control passes.
  Root cause: PartialEq evidence is a bare DefId set with no instantiation
  dimension — conditional evidence (T: PartialEq) is unrepresentable.
  PART OF THE INSTANTIATION EPIC, not a cheap fix. A pragmatic slice could
  seed evidence when the body's unique instantiation is all-primitive/Str.
- U32-typed index (`xs[i]` with i: U32) gates — CORRECT behavior, indexes
  are USize. Not a bug.

## borrow epic probe
- `borrow mut U32` and even immutable `borrow U32` params both FAIL —
  references entirely unimplemented. Deref `*x` untested but presumably same.
  The sai:process epic (25 pkgs) is gated behind this too: Stdout use is
  `borrow mut Stdout` everywhere. The two epics are coupled.

## Corpus note
- university-enrollment-planner: the ONLY non-generic error is the cascade;
  its blocker is inside the body slice — `decision.section_id == Some(id)`
  (Option equality) is one confirmed instance, likely not the only one.

## UPDATE: enum equality gap is wider than locals — PARAMS and FIELDS fail (sharp repro matrix)

On merged binary (post-#704/#705 content):
- `r == Role.Admin` where `r: Role` is a fn PARAM: **FAIL**
- `rule.role == r` / `rule.role == Role.Admin` (record field enum): **FAIL**
- `let r = rule.role; r == Role.Admin` (field via let copy): **FAIL**
- `rule.n == 3` primitive field: PASS
- enum let-bound-from-constructor locals: PASS (#701)
- NOTE: `Role.Admin` constructor site present in body → per line-20377
  seeding the enum SHOULD have PartialEq evidence. Yet param equality
  fails → the gap is likely in equality OPERAND typing/admission for
  params+projections, not evidence. Investigate both layers:
  (1) scan admission of equality operands whose binding is a param or
      projection-sourced copy; (2) kernel operand synthesis.

## Corpus frontier structure (post array-family fixes, still 5/110)

- Test-block hypothesis REJECTED: stripping tests → same 5 pass.
  Lib bodies themselves gate. 78/110 packages have test blocks but
  they are not the bottleneck.
- Error-count distribution: nearly all failing packages emit exactly
  1 generic FEATURE_NOT_IMPLEMENTED (one gating body each!) — the
  frontier is a SMALL number of shapes shared across packages.
  Outliers: greet-cli/hello-world (2, sai:process family),
  quota-ledger (5, incl. @cases — only 1 pkg uses @cases, skip).
- Two visible families: bare-generic (needs bisect) and
  distinct-nominal TYPE_MISMATCH (multi-instantiation epic — confirmed
  in nonogram-solver U32/USize and invoice-reconciliation
  InvoiceLine/PurchaseOrderLine).
- access-policy-review shapes inventory (typical bare-generic pkg):
  field-enum equality (`rule.action == request.action`) — CONFIRMED
  GATING, plus param-enum equality. Both in the matrix above.
- `?` try operator FAILS even in trivial use (result-try-operator
  probe) — separate gap, corpus usage TBD.

## MAJOR: multi-instantiation is THE dominant corpus blocker (measured)

- **86/96 Option-using packages have MULTIPLE distinct Option
  instantiations** (Option<Rule> arrays + Option<U32> ids in same pkg).
  Per-body uniqueness means any single fn mixing two instantiations
  gates. access-policy-review: 3; civic-service-request-triage: 4;
  invoice-reconciliation: 10.
- Minimal repro: `fn f(x: Option<Rule>) -> ... { ...take2(None, 3)... }`
  — the param seeds Option→Rule; the constructor/call needs
  Option<U32> → conflict → gate. Even `let z = take2(None, 3)` BEFORE
  the match fails (call-outside-match probe).
- Root: kernel types are bare `Nominal(def)` with NO instantiation —
  per-body uniqueness is a SOUNDNESS requirement of the erasure, not
  laziness. Proper fix = instantiation-aware kernel types (EPIC).
- Earlier enum-equality "gap" was a FALSE ALARM: probes lacked
  `@derive(PartialEq)`. With derive, param/field/matchbinding equality
  ALL PASS. Corpus enums derive correctly — equality is NOT a blocker.
- `.len()`/indexing/loops/match-init/nested-match/record-ctor-Some-
  fields/and-chains/bare-Err-returns — ALL VERIFIED PASSING.

## Epic slicing considerations (design needed)

- kernel already has `core_option_primitive_leaf` (body-wide single
  primitive leaf) — instantiation awareness exists in primitive form.
- Sound slice direction: per-BINDING instantiation tags in scan tables
  + per-constructor-site expected instantiation from signatures/
  annotations/scrutinee types; unification compares leaves. Primitive-
  vs-nominal leaf pairs are cheaply distinguishable; same-kind pairs
  (two records) need full tracking.
- Alternative smaller wins while epic is designed: `?` try operator
  (unimplemented, frequency TBD), `if xs[0]` kernel condition layer.
