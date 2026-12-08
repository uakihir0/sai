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
