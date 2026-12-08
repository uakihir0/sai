# Multi-instantiation epic — design direction (cheaper than kernel refactor)

## The problem (confirmed)

Kernel `LocalType::Nominal(def)` is bare — `Option<Rule>` and `Option<U32>` are the
same kernel type. Scan enforces ONE instantiation per generic def per body; any body
needing two (e.g. decide(): `Option<Rule>` scrutinee + `Option<U32>` accumulator)
gates. 70+ corpus packages use neither borrow-mut/process/f-string yet only 3 pass —
multi-instantiation is the dominant stage-0 blocker.

## Key insight: intern instantiations as synthetic defs

The kernel compares nominals by def IDENTITY. If the scan maps each distinct
(def, args) instantiation to a SYNTHETIC def id, then `Option<Rule>` and
`Option<U32>` become different kernel types automatically — the existing bare-def
comparison becomes sound with NO kernel type-system change.

Why this works:
- Constructor/pattern/projection tables already key by hir id and carry
  per-site substituted payloads — payload checking is already per-use correct
- The only unsoundness under naive relaxation is cross-instantiation VALUE FLOW
  (assignment/call-arg/return position) — exactly what nominal-identity comparison
  governs, and exactly what synthetic defs fix
- Derive evidence / equality admission key by real def — synthetic defs need a
  back-mapping (synthetic -> real def) for evidence lookup, a small table

## Rough shape of the work

1. Scan: replace `generic_instantiations: HashMap<DefId, Vec<Leaf>>` with a
   multi-map + interner producing synthetic defs; substitution sites use the
   per-use instantiation instead of the unique one
2. Kernel input: extend `record_type_defs` (or a side table) with synthetic defs
   aliasing their origin enum's variant tables — the kernel's variant lookup for
   constructors/patterns must resolve through the synthetic def
3. Equality/evidence lookups consult origin def via back-mapping
4. Migration can be incremental: single-instantiation bodies behave identically
   (synthetic def per body per instantiation is a superset)

## Watch out

- HIR/kernel DefId space: synthetic defs must not collide with real DefIds —
  use a disjoint index space or a wrapper key in the kernel tables
- Variant tables keyed by def need synthetic entries or indirection
- Cross-body consistency: a function's SIGNATURE instantiation must match at
  call sites — direct-call signature synthesis already substitutes per callee;
  synthetic defs must agree between caller and callee views of the same type
  (likely key the interner by (def, canonical-args) package-wide, not per body)

## Other frontiers (quantified this session)

- borrow mut: 33/110 packages | sai:process: 25 | f-string: 32 (overlapping)
- 73 packages use none of those three — blocked by stage-0 gaps, dominated by
  multi-instantiation
- z8 (`if c { p.items.len() } else { 0 }` branch tail) — expected fixed once
  #694 (root walk) + #695 (chain walk) both land; verify after merge
