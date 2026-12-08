# Multi-instantiation-per-body architectural limitation (THE corpus frontier)

## Confirmed root cause (probe-isolated, this session)

The kernel compares nominal types by their BARE DefId — `Option<Rule>` and `Option<U32>`
are the same kernel type. Soundness relies on the scan enforcing ONE unique instantiation
per generic nominal def per body. Any body mentioning two different instantiations of the
same generic type gates with FEATURE_NOT_IMPLEMENTED.

Minimal repro pair:
- PASS: `var acc: Option<U32> = None; acc = wrap_opt(v)` — single instantiation
- FAIL: `match policy.rules[0]` (scrutinee types Option<Rule>) + `acc = wrap_opt(rule.id)`
  (call returns Option<U32>) — two instantiations in one body, even though no value
  actually flows unsoundly

access-policy-review's decide() fundamentally needs this: matches on `Option<Rule>`
array elements AND accumulates `Option<U32>` rule ids in the SAME body. So does
lowest_rule_id's caller, and likely most non-trivial corpus bodies.

## Probe-verified mechanism facts (all confirmed with instrumentation this session)

1. Match-arm payload binding seeding WORKS — even for generic Option: ARMLEAF showed
   `leaf=Some(Record(DefId))` and ARMSEED-INSERT fired for `Some(rule)` on an
   `Option<Rule>` scrutinee. The scan substitutes core param leaves through
   `generic_instantiations` when building enum_tuple_variants (substitute_core_param_leaf).
2. Scan keys bare-`Some` constructor sites with correct substituted payload.
3. Kernel never runs for conflicting bodies (CTORLEAF never fires) — the scan gates
   upstream, consistent with the unique-instantiation sign-off.
4. z5-no-match passes: `acc = lowest_rule_id(acc, v)` outside any match — because the
   body then has only the Option<U32> instantiation. Same call inside a match on
   Option<Rule> fails. Definitive conflict evidence.

## Where the enforcement lives

- scan: generic_instantiations entry insertion sites (~15870/16019/16081/16212/16488/
  16601/16663/20216) — conflicting second mention returns None / gates
- kernel: LocalType::Nominal(def) is bare — lifting the restriction requires
  instantiation-aware nominal types (Nominal(def, args)), a deep kernel change
  touching unification, constructor checks, projection synthesis, equality evidence

## What still works (verified on merged main)

- cross-file derive records/enums end-to-end: constructors, projections, equality,
  call args, .len() receivers, indexed match on array projections, nested matches,
  early-return Err guards, len comparisons (p.role_count > p.roles.len() PASSES)
- lowest_rule_id complete shape in isolation — PASSES
- nested Decision constructor match arms — PASSES
- The ONLY remaining decide() blocker is the instantiation conflict

## Other open items (unchanged)

- u3 oddity: `let n = p.roles.len(); if p.role_count > n` FAILS while direct
  comparison passes — worth a small investigation
- constructors directly as match-arm bodies: t2 `match x { Some(r) => Some(1), None => None }`
  FAILS while if-nested constructors pass (t1) — scan shape corner, independent of
  instantiation (single-instantiation probe)
- y3 cross-file mutable Option var as call arg — may actually be this same conflict
- sai:process/effects/owned/f-string — untouched epic (32 corpus packages)
