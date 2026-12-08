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
