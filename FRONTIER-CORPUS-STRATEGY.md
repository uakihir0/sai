# Corpus failure stratification (110 packages, binary ~= main@#699 + indexed-callarg)

Measured by extracting the first non-generic error per failing package.

## Tier 1: sai:process dependency resolution — 25 packages

`stage 3 feature 'dependencies' is not implemented for 'sai:process'`

A quarter of the corpus declares a dependency on the `sai:process`
system interface. Stage-3 dependency resolution is unimplemented:
parse the dependency declaration, resolve the built-in interface,
expose its types/functions. Bounded pipeline-frontier work — NO deep
type semantics involved. Highest-value next epic.

## Tier 2: multi-instantiation signature — ~12 packages

First error is `TYPE_MISMATCH: expected X, found Y` where X and Y are
two DIFFERENT nominal types from the same package (or U32 vs a record).
Consistent with the per-body single-instantiation constraint: evidence
collides when one body needs the same constructor shape at two types.
Examples seen: U32/ScreeningRecord, ProductionBatch/ComponentLot,
InvoiceLine/PurchaseOrderLine, Ballot/Candidate. This is the
architectural epic pinned in FRONTIER-INSTANTIATION.md.

## Tier 3: tail

- `@cases` attribute unimplemented (>= 1 package: quota-ledger)
- BREAK_OUTSIDE_LOOP false positive (1) — likely desugar/scan gap
- `as` casts: only 8 of 68 clean-fail packages use them; full epic,
  moderate value
- Option constructor inference: deliberate slice boundary

## Key insight

The first generic error line ("stage 0 feature sai check is not
implemented") is a CASCADE of the real error that follows it — always
read the second error. Many "clean" packages (no borrow/process/fstring)
are actually blocked by stage-0/3 pipeline features, not body types.

## CORRECTION: `as` casts do not exist in sai

Spec §6.10 (D-SYN-05): SAI has NO cast expression — `as` after an
expression is rejected with NO_AS_CAST by design. The corpus ` as `
hits were string literals and use-aliases. The real conversion idioms:

- lossless widening: `T.from(x)` — U64.from dominates (13 uses in 6 files)
- checked narrowing: `T.try_from(x)` (returns Option) — UNUSED in corpus
- modular narrowing: `x.wrapping_to<T>()` — unused

Probe: `U64.from(x)` / `U32.from(byte)` FAIL while `x.wrapping_add(1)`
passes. The inherent-method table (body.rs ~13440) covers RECEIVER
methods only — `T.from` is an ASSOCIATED function on the type itself,
a distinct callee shape needing its own admission+typing path.
Bounded self-contained fix, moderate corpus value (6 files).

## T.from implementation pointers (next-turn start)

- Branch started: devin/primitive-from-conversion (off main, empty)
- HIR: `U64.from(x)` — callee shape unknown, inspect lowering of
  path `U64.from` (likely ExprKind::Field or multi-segment path in
  Call callee). Check lower.rs path resolution for primitive-type-first
  segments.
- Kernel entry: check_direct_call body.rs:13871 — add arm BEFORE the
  method receiver logic: detect primitive-type-rooted callee path with
  terminal segment `from`, validate single argument is a losslessly
  widening integer source, type as target primitive.
- Widening rules: spec §6.10 + §16 — T.from(x) is LOSSLESS only:
  same-or-wider unsigned<->unsigned, signed<->signed, U8..U64 widths;
  check exact table in spec/16 or types spec before implementing.
- Scan: value-admission needs the same shape arm (search
  is_supported_direct_call_argument_shape callers for the shared
  operand admission helper).
- Verify probes in /tmp/rt2: u64-from-u32, u32-from-u8 should PASS;
  narrowing U32.from(x: U64) must FAIL (lossless-only).
- REMEMBER: cargo fmt before push (CI fails fast otherwise).

## if-expr constructor inference — FIXED (PR #708, branched off #707)

`let s = if c { E.A } else { E.B }` unannotated failed: structural
initializer inference read `inputs.enum_unit_variant_sites` — populated
only AFTER the fixpoint — while `leaf_nominal_def` ran INSIDE it. The
scan-local `enum_variant_sites` (keyed body-wide, position-independent)
is now threaded through `structural_init_nominal_def`/`leaf_nominal_def`.
Branch agreement already existed (`then_def == els_def`) — soundness free.
Shape appears in 39/110 packages; construction-permit-review passes end
to end. Branch is stacked on #707 (unit-payload) — merge #707 first.

## probe harness warning — sai record syntax

Record types are `pub type Name { pub field: T }` NOT `pub record`.
`pub record` is a parse error — probes using it report FAIL spuriously
(parse errors and gates both suppress `check finished`). Several probe
matrices in earlier sessions may have false negatives for record shapes.
Always copy exact syntax from sample/*/src/model.sai files.

## `?` operator — epic-dependent, confirmed reasoning

`validate(x)?` yields payload T2 while the fn returns Result<T, E>:
two different Result instantiations in one body — the per-body unique
instantiation rule forbids it regardless of the Try typing machinery.
`?` is unimplementable before multi-instantiation slice-1 lands.
Corpus usage confirmed rare but load-bearing in validation packages
(home-energy-bill-auditor 4x, profile-check 3x).

## ACTIVE INVESTIGATION: array literals of records (59/110 pkgs — fixtures pattern!)

REPRO MATRIX (probes in /tmp/rt2, binary = devin/if-expr-constructor-inference):
- `[1, 2, 3]` primitive tail at `Array<U32, 3>`: PASS
- `[(1,2),(3,4)]` tuple elements: PASS
- `[a, b]` record PARAMS at `-> Array<Comp, 2>`: **FAIL**
- `let a = Comp(id:1); [a, a]` let-bound in tail: **PASS** (!!)
- `[Comp(id:1), Comp(id:2)]` constructors direct (THE corpus fixtures shape): **FAIL**
- `let arr = [a, a]` unannotated let: **FAIL** (composite let-inference, expected)
- `.filled(Comp(...))` arrays of records otherwise work fine (construct/index/iterate/write)

KEY FACTS: kernel `check_value_against_local_type` Nominal arm already handles
`ExprKind::Call` via check_direct_call + Path/Field unit variants — machinery exists.
The params-FAIL/lets-PASS split implies array-literal element leaf seeding or
cross-element unification treats constructor-inferred locals differently from
nominal params. Investigate: (1) scan composite_return_shape resolution for
`Array<Comp, N>` — is Nominal array-element leaf seeded? (2) kernel
check_array_literal_elements cross-element unification for nominal leaves.
Start at body.rs:1740 (array elementwise check) and scan-side
composite shape construction for array type annotations.

This blocks the 49 fixtures.sai packages — highest-value bounded target.

## Loop state at handoff
- PRs #707 (unit payload) + #708 (if-expr inference, stacked on #707) — CI in flight.
  MERGE ORDER: #707 first, then rebase/merge #708 (it contains #707's commit).
- corpus 6/110 measured on the #708 binary: air-quality-monitor,
  construction-permit-review, free-shipping-check, greenhouse-freeze-alert,
  library-loan-policy, temperature-converter.
- open-source-license-review bisect: error survives stubbing review_inventory AND
  policy.review bodies — it is in fixtures.inventory (array literal of record ctors)
  = the array-literal gap above. quota-ledger still 5 errors, unexplored.
- probe harness: `pub type X { pub f: T }` is record syntax; `pub record` is a
  parse error (false FAILs). Copy syntax from sample model.sai files.

## array-literal-of-records — DECISIVE isolation (next implementation target)

REPRO MATRIX on top of earlier pins — the gate is the STATEMENT-LESS fast path:
- `[a, b]` record params, body = ONLY the array tail: **FAIL** — kernel
  elementwise check NEVER FIRES (measured: zero ARRDBG instrumentation hits)
- SAME body plus any let statement (`let z = 0`): **PASSES** — elementwise
  fires, `check_local_path` synthesizes Nominal fine for direct param paths!
- `[x, y]` primitive params statement-less: PASSES (primitive path unaffected)
- copies/ctor-inferred lets as elements pass regardless of statements
- kernel machinery fully works: nominal param seeding, composite array
  elementwise check (body.rs:1740), Nominal leaf Call/Path handling all fine.

INVESTIGATION POINTER: the statement-less gate in the driver scan
(~lib.rs:20855): `block.stmts.is_empty() && tail.is_some() &&
tail_binding.is_none() && !(all the is_supported_* flags)` — OR
composite_return_shape is None for `Array<Comp, N>` return types and the
statement-ful cases route through a different seeding path. Measure which:
log composite_return_shape.is_some() scan-side for both probe bodies.
`resolve_composite_binding_shape`/`nominal_composite_leaf_def`/
`resolve_const_array_type` are the shape chain. NOTE: instrumentation was
REVERTED (git checkout body.rs) — reapply if needed. Branch for the fix
should be fresh off main once #707/#708 merge.

This gates the 49 fixtures.sai packages — highest-value bounded target.

## CI/merge state at this pin
- #707 (unit payload): ubuntu green, windows pending. MERGE FIRST.
- #708 (if-expr inference): stacked on #707 (contains its commit), CI running.
  After #707 merges, #708 may need rebase or merges cleanly since it builds on it.

## contracts (requires/ensures) — unimplemented, low value

`requires x <= 100` gates. Only 3 corpus packages use contracts
(quota-ledger among them — its 5 errors are contract-dominated).
`old(...)`/`result`-in-ensures/match-in-ensures make this a large
semantic feature, not a bounded fix. SKIP for the frontier; quota-ledger
is out of reach. Meanwhile confirmed: `Option<Ledger>` mono-instantiated
record Option with if/else constructor yield PASSES on the #709 binary.

## const-generic array lengths — MEDIUM feature (not bounded), 19 pkgs

`Array<Bool, CELL_COUNT>` gates at LOWERING: `lower_const_arg`
(sai_hir/lower.rs:7427) only handles INT/CHAR/BOOL literal tokens —
an IDENT path lowers to error type. `ConstArg` (types.rs:181) has no
Path variant at all. Implementation surface: (1) HIR ConstArg::Path
variant + lowering, (2) path resolution to const defs, (3) const
evaluation (at least literal initializers), (4) resolve_const_array_type
+ all array-length consumers. 19 corpus packages use it but most are
also multi-inst/process blocked; life-grid-lab is the clean mono case.
Bounded-medium: possible in one focused session with fresh context.

## corpus on #709 binary (array literals, no #708): 6/110
air-quality-monitor free-shipping-check greenhouse-freeze-alert
library-loan-policy open-source-license-review temperature-converter
(construction-permit-review needs #708 merged — will return to 7+)

## NEW bounded gaps (probed on #709 binary, repro in /tmp/rt2)

1. ~~variable index write through field projection~~ — FALSE ALARM: the probe used a
   U32 index; array indexing requires USize. With USize the exact corpus shape
   (`updated.scenes[updated.count] = Some(..)` inside `if count < len`) PASSES.
   LESSON: probe index expressions must be USize — type errors and gates are
   indistinguishable in the PASS/FAIL harness. clockwork-escape-room's remaining
   blocker is the tuple scrutinee only (plus #708's if-expr inference).
2. **tuple match scrutinee**: `match (room, action) { (R.W, A.L) => .. }` FAILS even for
   primitives with wildcard — wholesale unimplemented. 12 corpus packages use `match (`.
   Bigger feature: tuple patterns exist in destructuring but scrutinee synthesis +
   multi-pattern coverage is new machinery. Medium-sized.

## merged-binary expectation
Once #708+#709 merge: corpus should show 7/110 (cpr+oslr both in).
clockwork-escape-room blocked by gaps 1+2 above.
