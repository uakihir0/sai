# Frontier after cross-file record epic (PR #692)

## Landed in PR #692 (devin/crossfile-record-usage, 4 commits)
- derive-carrying foreign records scan + instantiation seeding + projections
- foreign derive PartialEq evidence → cross-file enum equality (`role == expected`)
- nominal projection equality operands (`rule.action == request.action`)
- nominal projections as call arguments (`takes_role(rule.role)`) — kernel arg synthesis
- array `.len()` on projection receivers (`policy.rules.len()`) — type_method_receiver Field arm

## access-policy-review remaining blockers (all probe-verified, single-file repro unless noted)
1. **y2: match-bound pattern var projection** — `match Some(rule) { Some(r) => r.id, ... }` FAILS single-file.
   Pattern bindings of record type don't seed nominal_binding_record_names / nominal type identity,
   so `r.id` projection scan can't resolve the base. LIKELY FIX: extend pattern-binding seeding
   (the ctor-pattern binding logic near scan arm verification) into nominal tables.
2. **y1: comparison `primitive_proj > len_call`** — mixed operand shapes in comparisons:
   primitive projection vs method-call result. Comparison operand admission is narrow by design
   (see `computed_comparison_operand_unsupported` tests!) — extending it is a design decision.
   NOTE: corpus shape `principal.role_count > principal.roles.len()` needs exactly this.
3. **y3: mutable Option var as call arg cross-file** — `var a: Option<U32> = None; g(a)` passes
   single-file, fails when package has sibling model file (mechanism unclear — possibly scan
   ordering or foreign presence changing admission paths).
4. **y4: reassign from call result** — `a = g(a)` where both Option<U32>.
5. x3 shape: loop+indexed-match+`return rule.id` — blocked by y2 (same root).

## Probe matrix state (all PASS unless noted)
- cross-file derive records: ctor/projection/scalar Option fields/nested ctors — full
- cross-file enum equality + if-position — full
- real policy.sai standalone elements: has_role, matches (and-chains + field-eq), lowest_rule_id,
  Err/Ok variants, var-option-reassign — PASS
- real full package — FAIL on the 4 blockers above

## Verification
- binary: target/debug/sai fresh; probe harness in /tmp/rt (model.sai sed-copied from corpus)
- shard 800/800 green at commit 36d63a1e (len+arg commits); regression tests in interface_item_imports.rs
