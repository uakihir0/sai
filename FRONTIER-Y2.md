# y2 root cause pin (match-bound projection)

## Confirmed boundary
- `Holder.One(r) => r.id` on NON-generic enum payload: PASS (seeding at driver 19006 works)
- `Some(r) => r.id` on core generic Option<Rule>: FAIL

## Root cause
scan seeding (crates/sai_driver/src/lib.rs ~19006, the let-else/match arm ctor-pattern seeding)
reads `site.payload` leaves and requires ConstructorFieldType::Record(def). For generic enums
(Option<T>), the payload leaf is a PARAMETER leaf — substitution through the scrutinee's
instantiation (the body's unique generic_instantiations for the Option def) never happens,
so no ConstructorFieldType::Record materializes and the binding never seeds
nominal_binding_record_names. The fix must mirror the substitution the consumption merge
uses for foreign param payload leaves: resolve the instantiation for the enum def in this
body, substitute param index → concrete leaf, then seed.

## Where
- seeding site: ~19006-19060 (per-arm ctor pattern walk; same shape also at let-else ~18990)
- instantiation table: generic_instantiations keyed by DefId in the per-body scan
- foreign enum param payloads: param_tuple_variants carry ForeignPayloadLeaf::Param(idx)
  (substitution exemplar in the consumption merge)

## Other confirmed blockers for access-policy-review
1. y1: `primitive_proj > arr.len()` — comparison operands are design-narrow (see
   computed_comparison_operand_unsupported tests) — needs design decision to extend
2. y3: mutable Option var as call arg — single-file PASS / cross-file FAIL (unexplained ordering)
3. y4: `a = g(a)` reassignment from call result — unstudied

## Verification state
- PR #692 merged (0014c69d); branch devin/match-binding-projections = main, clean tree
- shard 800/800 green on merged state; probes in /tmp/rt
