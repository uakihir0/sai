# Array-of-record element access frontier (post-#697)

## Probe matrix (binary with #697 fix)

| probe | shape | result |
|---|---|---|
| iter-over-projection | `for x in series.readings` primitive elem | PASS (fixed in #697) |
| record-iter-no-projection | `for r in xs` unused binding | PASS |
| iter-binding-projection | `for r in xs { .. r.pm25 .. }` | FAIL |
| indexed-copy-projection | `let r = xs[0]; r.pm25` | FAIL |
| indexed-as-callarg | `takes(xs[0])` | FAIL |
| indexed-record-projection | `xs[0].pm25` | FAIL |
| indexed-array-projection-match | `match p.rules[0] { Some(r) => r.id }` (Option<R> elem) | PASS (older work) |

## Analysis

Record-typed array elements through INDEXING are unsupported: the indexed
access `xs[0]` never yields a usable record value in any position. The
Option<Rule>-element match path works because the scan keys those element
types through the variant-payload machinery. Plain `Array<R>` elements need
the nominal element type propagated through:
- scan: indexing type synthesis + nominal_binding seeding for copied bindings
- kernel: indexing type resolution for nominal elements (composite Array
  already interns Nominal elem — the len/type_method_receiver path reads it,
  so possibly only scan-side work)

## Iteration-binding projections

`reading.pm25` inside `for reading in xs` needs the iteration binding seeded
into nominal_binding_record_names — the desugared iterator match arm's
Some(binding) is synthetic machinery; the scan's payload seeding may not key
it. Investigate where the scan sees the desugared for-in structure.

## Independent known gaps queue

1. multi-instantiation (EPIC-MULTI-INSTANTIATION.md) — architectural
2. nominal array element access (this pin) — likely scan+kernel moderate epic
3. iteration binding nominal seeding — possibly subsumed by (2) if element
   typing lands
4. single-file + inherent-method candidate paths still reject test blocks
   (only mixed-items path skips them) — small consistency follow-up

## Scoping update (verified this session)

- kernel `check_builtin_index` returns the interned composite elem type directly —
  composite Array already interns `Nominal(def)` elements, so the kernel needs NO
  changes for nominal element indexing
- scan admission for indexing exists (`primitive_projection_base_shape_is_supported`)
  but scan type synthesis (`primitive_types`) is PrimTy-only — nominal types never
  propagate through indexing scan-side
- Epic shape: scan-side nominal propagation through indexing —
  (a) synthesize nominal types for keyed index expressions (new side table,
      mirroring nominal_field_projections), (b) seed nominal_binding_record_names
      for copies of indexed elements, (c) admit nominal-typed index results in
      value positions through the same tables projections use
- Iteration-binding projections (`reading.pm25` in `for reading in xs`) likely
  need the desugared iterator match-arm binding seeded the same way — check how
  scan sees IntoIterator desugar structure first

## Implementation shortcut discovered

`CompositeBindingShape::Nominal(DefId)` ALREADY EXISTS (body.rs:144) with
`composite_initial_bindings` carrying full shapes (incl. Nominal array elements)
into the kernel. The scan builds these shapes from signatures (driver ~54849).
So the epic is PURELY scan-side propagation: extend the projection/indexing
fixpoint so that (a) index expressions over Array{Nominal} bases record nominal
types in a side table, (b) copies seed nominal_binding_record_names, (c) the
existing nominal projection/call-arg admissions read those tables unchanged.
No kernel work, no new type representations needed.

## Scan-side substrate confirmed

`resolve_composite_binding_shape` (driver ~54899) resolves full composite
shapes — including `Nominal` array elements — for parameters at signature
scanning time. The scan therefore has everything needed to propagate nominal
element types through indexing/iteration without any new resolution machinery:
thread the shape table into the projection fixpoint and record per-hir nominal
types for index expressions, then the existing nominal projection/copy/call-arg
admissions work unchanged.

## Post-#698 probe results

- indexed-copy-projection (`let r = xs[0]; r.pm25`) — PASS (fixed in #698)
- indexed-record-projection (`xs[0].pm25`) — PASS (fixed in #698)
- indexed-as-callarg (`takes(xs[0])`) — STILL FAILS even after adding an
  Index arm to is_supported_direct_call_argument_shape keyed on
  nominal_field_projections. The admission addition alone is insufficient —
  either a second admission layer gates the call or the kernel's argument
  synthesis needs the nominal element type. REVERTED the ineffective arm;
  needs real debugging (probably scan-side argument verification ordering
  or kernel operand synthesis for index args).
- iter-binding-projection (`for r in xs { r.pm25 }`) — FAILS. The scan sees
  the desugared iterator match; seeding item_binding requires recognizing
  the desugared shape in the fixpoint and resolving the iterable's element
  type (composite shapes for path iterables; ConstructorArrayElem for
  projection iterables). Moderate complexity, no kernel work expected.

## Corpus impact note (post-#698 binary, all merged work included)

Corpus remains 4/110 — array-element indexing alone does not flip packages
because the dominant processing pattern is `for r in xs { r.field }`, which
additionally needs iteration-binding seeding. The two fixes are a PAIR:
expect corpus movement only when both land. air-quality-monitor's exact
remaining error confirmed as `reading.quality`/`reading.pm25` iteration
binding projections (no other error surfaces first).

## RESOLVED: indexed call arguments (PR #702)

`takes(xs[0])` gated at BOTH layers — the scan admission arm alone was
correctly diagnosed as insufficient. The kernel's `check_signature_call_args`
argument walk had no `ExprKind::Index` arm at all (fell to catch-all).
Fix = scan admission arm (base-chain rooted in local OR keyed nominal)
+ kernel arm typing through `check_builtin_index`. Both primitive and
nominal elements pass; mismatched element types still gate.

## RESOLVED (PR #703/#704): T.from conversions + record-element filled arrays

- `T.from(x)` lossless conversions type through the spec §16.8.5 table
  (kernel assoc-function arm + scan admission in operand/value/callarg
  positions). Literals stay outside (no speculative adoption).
- `Array<R, N>.filled(r)` record elements key + composite shape seeding
  for let bindings + copy-edge propagation. Index read/write/iteration pass.

## OPEN: copy-of-param-array into nominal indexing

`let ys = xs; ys[0].v` (xs: Array<R,N> param) still FAILS while the
primitive version passes. Primitive proves composite copy propagation
works (kernel consumes the shape directly); the nominal projection
keying at the projection fixpoint doesn't fire for the copied binding
even though it reads the same table — suspected fixpoint timing or a
second table layer (merged_nominal_fields vs inputs keying). Probe:
`param-array-direct-index` passes, `copy-array-index-via-let` fails.

## OPEN: filled constructor in tail position with ctor fill value

`fn f() -> Array<R,4> { Array<R,4>.filled(R(v:0)) }` FAILS in tail
position only; let-position passes. Narrow admission gap.

## OPEN: Option<T> filled arrays (dominant corpus shape!)

`Array<Option<U32>, 4>.filled(Option.None)` FAILS — needs the generic
instantiation element resolution (Option as lang-rooted or foreign
generic enum). 72 corpus files use .filled, most with Option elements.
This is the single most valuable array follow-up.

## UPDATE: Option<T> filled arrays mostly WORK (post-#704 binary)

Corpus-dominant patterns verified PASSING:
- `Array<Option<Audit>, 4>.filled(None)` bare-None fill (198 corpus uses!)
- `xs[0] = Some(a)` / `xs[i] = Some(a)` writes incl. qualified `Option.Some`
- match-read of elements, var-index writes, `Array<Option<U32>,4>` param arrays
- copies of arrays: index-read AND iteration (early copy propagation)

## OPEN gaps (small)
- `.filled(Option.None)` — QUALIFIED None as fill value FAILS (bare None
  passes; corpus never uses qualified — non-corpus edge)
- `if xs[0]` — indexed Bool as if condition FAILS even after scan
  admission arm added (primitive_if_condition_shape_is_supported) —
  kernel-side condition typing is the remaining layer; uninvestigated
- `.filled(false)` Bool arrays read/write fine; only the if-cond shape gaps
- `.filled(TaskState.Pending)` enum-variant fill values — untested, 3 uses

## Root cause pattern documented
Pre-loop keying walks vs in-loop propagation: index/iteration keying ran
once before the fixpoint; copy shapes only appear mid-fixpoint. Fixed by
early ordered copy propagation before the keying walks (forward-only edges).

## UPDATE 2: qualified unit variant fills FIXED in PR #705

`check_value_against_local_type` nominal leaf (body.rs ~1846) only
consulted `enum_unit_variant_sites` for `ExprKind::Path` values —
the qualified spelling `Option.None` is a Field expr and fell through
to `Err(())`. Fixed to accept `Path | Field`. `.filled(Option.None)`
now passes incl. end-to-end write/match-read. Negative controls hold.

## NEW GAP: user-enum-TYPED filled arrays (`.filled(TaskState.Pending)`, 3 corpus uses)

`Array<State, 4>.filled(s)` fails even with a plain param-path fill
value `s: State` — so the gap is NOT the fill value shape but the
ENUM-as-element layer: either array_filled keying fails to resolve
user-enum elements (single-segment `State` — note `record_type_defs`
does contain enums since "Option"/"Result" resolve through it, so
keying may actually succeed) or downstream nominal-typed params/elems
don't type. Uninvestigated — bisect which layer first.

## UPDATE 3 (post-#704+#705 merged binary) — enum fills CLOSED

Verified on merged binary (main incl. #704 + #705 content):
- `Array<State, 4>.filled(s)` param-path fill: PASS
- `Array<State, 4>.filled(State.On)` qualified variant fill: PASS —
  THE corpus shape `.filled(TaskState.Pending)` (3 uses) unblocked
- `Array<Rec, 4>.filled(r)` record param-path: PASS
- record_type_defs DOES include user enums (DefKind::Enum in module
  scope scan ~56925) — the earlier enum-elem failure was pre-#704
  missing machinery, not a resolution gap.

## Corpus status on merged binary: still 5/110

Array-fill family fully fixed but no NEW package clears — blockers are
stacked. quota-ledger's distinctive remaining blocker: `@cases`
attribute (stage-3 property testing, spec §14) — BUT only 1 corpus
package uses it. Low value. The generic FEATURE_NOT_IMPLEMENTED gate
dominates all 105 failing packages; per-package bisect needed to find
the next high-frequency shape. NEXT ANALYSIS NEEDED: for each failing
package, bisect first failing BODY shape (not error code — all
generic) — e.g. strip test blocks first since test-only shapes may
gate packages whose lib code is fine.
