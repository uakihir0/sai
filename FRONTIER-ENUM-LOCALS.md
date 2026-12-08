# Enum-typed local bindings: no scan-side nominal propagation (frontier)

## Probe matrix (integrated binary: main + #699 + #700)

| probe | shape | result |
|---|---|---|
| enumparam-eq-ifcond | `if phase == Phase.Active` param operand | PASS |
| enumvar-eq-ifcond | `var phase = Phase.Normal; if phase == ..` | FAIL |
| enumvar-eq-let | equality in let position | FAIL |
| immutable-let-enum-eq | `let phase = ..` immutable | FAIL |
| annotated-var-enum-eq | `var phase: Phase = ..` annotated | FAIL |
| reassign-qualified-unit | `phase = Phase.Active` bare assignment | PASS |

## Root cause (scan architecture)

Enum-typed LOCAL bindings never enter any scan-side nominal typing:
- `partial_eq_nominals` seeds ONLY from parameter type annotations
  (driver ~15904: `nominal_type_derives_partial_eq(*parameter.ty)`)
- `nominal_binding_record_names` is record-only — there is no enum
  equivalent table for bindings
- comparison admission paths check parameter bindings
  (`function_if_binary_condition_uses_parameter_bindings`)

Kernel likely fine (it types let bindings through initializer synthesis;
parameter equality proves the comparison machinery works) — scan admission
is the gate, but evidence seeding AND operand admission both need the
local-enum typing substrate.

## Implementation sketch

1. New scan table: enum-typed bindings (mirror nominal_binding_record_names
   for enums): seed from (a) annotated `var x: EnumT` annotations,
   (b) unannotated inits `let x = EnumT.Variant` / constructor calls —
   the scan already keys unit/tuple variant sites with their enum def,
   so the init hir → def lookup exists
2. Seed partial_eq evidence when the enum derives it (same helpers as
   parameter path: local_def_derives_partial_eq / foreign_scan variant)
3. Extend comparison operand admission to accept paths to seeded enum
   bindings (currently parameter-only paths)
4. Corpus impact: mutable enum state machines are pervasive
   (air-quality-monitor's `phase` being the archetype)

## Note: probe validity warning

Probes mixing loop contexts REQUIRE the integrated binary (#699 merged
or local merge) — a binary built off main alone lacks iteration seeding
and confounded one investigation round. Always confirm which PRs the
test binary contains.
