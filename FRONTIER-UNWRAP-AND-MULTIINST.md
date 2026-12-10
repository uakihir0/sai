# Frontier: unwrap landed + multi-instantiation evidence sharpened (session 3)

## LANDED: Option.unwrap v0 (commit af48615c, PR #721)
`x.unwrap()` types through the body-wide unique instantiation leaf —
same discipline as integer `checked_*` outputs. Receiver shapes:
- PASS: parameter/local-binding path receivers, direct-call receivers
  (`make().unwrap()`, incl. cross-file qualified calls), index receivers
  into primitive/record arrays (type_method_receiver gained an Index arm
  delegating to check_builtin_index).
- STILL GATED: indexing arrays whose ELEMENT is a generic instantiation
  (`arr: Array<Option<U32>, 2>` then `arr[i]` gates — the array element
  representation `ConstructorArrayElem::{Primitive,Str,Record}` has no
  generic-instantiation variant; ~26 use sites in sai_driver). This is
  ipv4-subnet-planner's dominant shape (`plan.decisions[i].unwrap()`).
  Epic: extend ConstructorArrayElem + array element interning.
- Soundness verified: non-Option receiver rejects; payload at wrong
  type (`let y: USize = x.unwrap()` with x: Option<U32>) mismatches;
  multi-instantiation bodies gate conservatively.
- Regression test: `option_unwrap_checks` in check_empty_source.rs.
  Shard 839/839 green.

## Corpus measurement post-unwrap: 9/110 UNCHANGED
Multi-gate confirmed: unwrap is a necessary condition for 57 packages
but never the last one. No package flips on unwrap alone.

## DECISIVE probe matrix: cross-instantiation fails EVERYWHERE
All probes mono-file, `record M { id: U32 }`, binary at af48615c:
- `sameinst-let-match`: `let x: Option<U32> = match y { Some(v) => Some(v), None => None }`
  with y: Option<U32> — PASS. Let-position constructor seeding through
  match arms WORKS at same instantiation.
- `crossinst-minimal` (input Option<M>, same construction) — FAIL.
- `xinst-construct-only` (construct, never use x) — FAIL.
- `xinst-noconstruct` (`let x: Option<U32> = make()` + use) — FAIL.
- `xinst-tail` (`match sensor` as TAIL of `-> Option<U32>` body) — FAIL.
CONCLUSION: cross-instantiation never worked in ANY position. The
888cbbcb return-seeding hoist fixed same-instantiation output flows,
not cross-instantiation. Earlier "PASS" probes with crossinst names
were actually same-payload-type shapes — probe names lie, re-read
definitions before trusting them (they're in /tmp/sai-multiinst on
the session machine; regenerate from this file if lost).

## Why the existing verifier can't just be widened (soundness proof sketch)
`verify_output_positions` (lib.rs ~21078) guards only let/assign
positions whose RHS is a direct Call. Even if binding positions were
fully tracked, USE positions are the gap: `x == y` with x: Option<U32>,
y: Option<M> kernel-types both as bare `Nominal(option_def)` — equality
of different-instantiation values would unsoundly check. Same for call
arguments and copy chains. Sound multi-instantiation REQUIRES
use-position flow verification — exactly the slice-1 design in
EPIC-MULTI-INSTANTIATION.md (scan-side per-binding flow filter).
No cheap subslice exists; treat as the multi-turn epic it is.

## The call-return conflict hard gate (lib.rs ~16315)
`xinst-noconstruct` dies at the call-return merge: call output [U32]
conflicts with param-seeded [M] → `return Ok(None)` before the verifier
runs. Comment admits: "Tracked call-output flows are a follow-up slice."
DO NOT just relax this — unannotated `let z = make()` bindings would be
unsound (verifier can't see their instantiation).

## drinking-water-incident-coordinator gate analysis (does NOT use unwrap!)
Its Option use is match/comparison-based. `finding_for` (detection.sai)
has SIX cross-instantiation match-let bindings:
  `let sensor_id = match sensor { Some(value) => Some(value.id), None => None }`
input Option<Measurement> → output Option<U32>, purely body-internal
(Option<U32> never appears in any signature). This is the narrowest
epic entry point: no signature representation change needed, only
body-internal flow verification.
Also present: `var selected: Option<Measurement> = None` with
assignments in loop/match-arm blocks (`selected = Some(measurement)`)
— record-payload constructor assignment to outer vars, verify these
pass once cross-instantiation is fixed.
Owner scan: single owner DefIndex(9) gates the package.

## Fresh owner map (post-af48615c binary, all 76 failing packages)
Full data: /tmp/owner-map.txt (regenerate: apply
/tmp/owner-instrumentation.patch, build, run /tmp/ownerscan.sh).
State-machine owners unchanged: civic DefIndex(24), key-rotation
DefIndex(18), railway DefIndex(11), spaceflight DefIndex(30),
accessible-audio DefIndex(2), ipv4 DefIndex(11). 21 packages show
NO-OWNER-VISIBLE (umbrella/signature-level gates).
NOTE: owner indexes are per-package def ordering, not cross-comparable.

## Instrumentation lifecycle (IMPORTANT)
SAI_DEBUG_OWNERS patch is NOT committed — apply patch, build, copy
binary to /tmp/sai-instr-bin, `git apply -R` immediately. Never commit
the instrumentation. Working tree is clean as of this pin.

## Next-session priority order
1. EPIC-MULTI-INSTANTIATION slice 1 (scan-side per-binding flow filter)
   — the corpus-defining epic; drinking-water is the ideal testbed
   (body-internal only, no signature surface).
2. ConstructorArrayElem generic-instantiation element (array-of-Option
   indexing) — unlocks ipv4-subnet-planner + insertion-sort idiom;
   needed by the unwrap leverage to materialize.
3. #721 merge once CI green (10 slices accumulated — consider whether
   to keep stacking or land).

## UPDATE (same session, later): indexed-receiver slice LANDED (b69972f6)
Scan-side `primitive_method_receiver_is_chain`/`_root_path` now admit
`ExprKind::Index` chaining to the root, kernel types via check_builtin_index.
- PASS: `arr[i].unwrap()` direct on Array<Option<U32>,N> — THE corpus shape.
- STILL GATED (next sub-slices, both diagnosed):
  1. `plan.decisions[i].unwrap()` — field-projection array base: scan-side
     `array_field_projections` keying uses ConstructorArrayElem which cannot
     represent Option elements; kernel Field arm exists but scan never seeds
     instantiated-generic element arrays. Fix: resolve core Option/Result in
     the array-field element scan (line ~13405 elem_base lookup misses
     synthetics).
  2. `arr[i].checked_add(1)` — primitive-method-on-index: receiver chain
     admitted but something upstream still gates (scan arg validation or
     integer-method dispatch ordering); NOT yet root-caused.
- `arr-opt-idxbind`/`arr-opt-idxmatch` PASS — match/binding uses of indexed
  Option elements work at parity (they did before this slice too).

## SESSION 4 BREAKTHROUGH: multi-instantiation inference slice LANDED (commit 6238ee9a)
Two-part slice eliminating ALL instantiation gates in drinking-water:
1. **Constructor-inference for unannotated lets**: `let sensor_id = match sensor
   { Some(v) => Some(v.id), None => None }` — the scan now infers the binding's
   instantiation from constructor-bearing match/if/block initializers, seeding
   binding_instantiations + constructor sites. ORDERING IS LOAD-BEARING:
   inference must run BEFORE match-pattern seeding (which reads
   binding_instantiations for scrutinee paths). Implemented as scan_lets
   closure in check_function_body_primitive_local_block (lib.rs ~20907-21140);
   constructor_instantiations/record_field_value_instantiations hoisted to
   function level.
2. **Tuple scrutinees whitelisted**: `match (sensor, lab)` of
   multi-instantiated bindings no longer counts as untracked use in verifier.
Soundness preserved (probes sound-crosstrack/sound-confusion FAIL correctly).
Shard 840/840 green, regression test multi_instantiation_bodies_with_tracked_flows_check.

## REMAINING drinking-water gates are NOT instantiation gates
Owner-attributed scan (XINST instrumentation, now stripped from tree):
- XINST-GATE-22542 = KERNEL Unsupported return (sai_ty body.rs
  check_primitive_local_block_body — only 4 return points; the dominant one
  is `check_block` Err → Unsupported, i.e. some statement shape inside the
  kernel walk rejects). Hits: latest_qualified, finding_for (detection),
  rejection_reason (quality), recovery_evidence_ready,
  finding_is_exposed_to_zone (response).
- XINST-GATE-22255 = scan-side primitive_let_statement_shape_is_supported
  false in statement walk. Hits: decide_zone, assess (response).
- Owner attribution caveat: mapping DefIndex→function was inferred from scan
  ordering, NOT verified. Probe evidence is contradictory: near-verbatim
  single-file probes of finding_is_exposed_to_zone (while-idxrec2) and
  recovery_evidence_ready shapes (tupscrut-fieldproj, match4-or) all PASS.
  Either attribution is wrong or the gate needs the full cross-module context.
- Umbrella error: all gates funnel into FEATURE_NOT_IMPLEMENTED stage-0
  diagnostic with count 1 — error count useless for bisecting; per-owner
  instrumentation is the ONLY attribution mechanism. Instrumentation recipe:
  /tmp/owner-instrumentation.patch + gate tags (see session history).
- `loop {}` diverging body FAILS — not usable as neutral trivial body in
  bisect experiments.

## Multi-file probe infrastructure pitfall
Reduced multi-file probe packages (subset of drinking-water files + custom
lib.sai) fail at STAGE 0 with bare FEATURE_NOT_IMPLEMENTED even though the
full package gets past stage 0. Cause unknown — possibly module-tree or
use-resolution constraints. Single-file probes are reliable; multi-file
bisects must mutate copies of the FULL package (/tmp/dw-full layout works).

## NEXT (priority order)
1. Rebuild owner instrumentation, scan /tmp/dw-full, get VERIFIED per-function
   gate attribution (numbers may differ from the guess above).
2. Kernel-side: instrument check_block Err paths in sai_ty body.rs to find
   which statement shape rejects in latest_qualified/rejection_reason —
   both are small functions; prime suspects: while-loop bodies with
   early `return`, nested if-return shapes, comparisons of field projections.
3. Scan-side 22255 in decide_zone/assess: bool accumulation loops
   (var flags + while + nested if/else-if chains + match-as-statement with
   arm assignments) — corpus-ubiquitous imperative shape, likely blocks
   many other packages too.

## SESSION 4 LATE — decisive re-measurement, previous attribution was WRONG
Rebuilt owner instrumentation (SAI_DEBUG_OWNERS prints UNSUPPORTED-FN-OWNER
at final attribution, not gate-fire time). Ground truth for drinking-water
at commit 6238ee9a (inference slice + tuple whitelist):
- **Exactly ONE unsupported owner in the entire package: DefIndex(9).**
  XINST-GATE fires (10 hits) are NOT final failures — the scan retries owners
  in different modes and most eventually succeed. Gate-fire counting is
  meaningless; only UNSUPPORTED-FN-OWNER attribution counts. All earlier
  per-owner gate attributions (7 functions) were artifacts of this confusion.
- DefIndex(9) identity not yet confirmed by name, but strong circumstantial
  candidate: `site_name` (detection.sai:12, first function in the package).
  NEXT TURN FIRST TASK: confirm by printing owner NAME in instrumentation
  (one-line change) or correct-constructor neuter bisect.

## The drinking-water umbrella error is emitted ONCE GLOBALLY
FEATURE_NOT_IMPLEMENTED "stage 0" is the catch-all for ANY gate anywhere —
not stage-0 specific. Mixed probe (one passing + one gated fn) — needs
reverification; empty packages also emit it. Error COUNT is useless for
bisecting; use UNSUPPORTED-FN-OWNER attribution only.

## NEW CRISP GATE: early return inside while in a Str-returning body
Probe matrix (all single-file, committed binary 6238ee9a):
- `str-while-litret` FAIL: fn -> Str, while loop, `if cond { return "found" }`
  inside loop, string-literal tail. Even a LITERAL early return gates.
- `u32-while-litret` PASS: identical shape returning U32.
- `u32-while-fieldret` PASS: return site.id (field of indexed record) fine.
- `str-noloop` PASS: Str field projection without loop fine.
- `str-while-idxret` FAIL: the exact site_name shape (return site.name).
=> The gate is Str-body + while-loop early-return, NOT field projection.
  Investigation coordinates: the Str body validation machinery
  (str_stmt_block_unit family, lib.rs ~41299; previous session added Assign
  there). The Str admission walk likely lacks while-loop-with-returns.
  NOTE: `site_name` in detection.sai is exactly this shape — if DefIndex(9)
  is confirmed as site_name, this single slice may flip drinking-water.
CAUTION — probe-authoring bug pattern: `return index` where index: USize in a
U32-returning fn is a TYPE ERROR not a gate (u32-while-idxret was such a false
signal). Always match probe types exactly.

## Cross-module verification: NOT the gate
Two-file probes work fine (twofile PASS: cross-module record ctor + qualified
call + field projection). xmod probe: cross-module version of latest_qualified
shape (field-projection array len/index, Option<M> var assigned in nested
match inside while, multi-line and/or chains, snapshot-by-value call in chain)
ALL PASS. The xreal "reproduction" was a false positive caused by empty-package
umbrella behavior, NOT a real gate reproduction.

## Infrastructure notes
- Instrumented binary (owner + XINST tags) currently in target/debug/sai —
  tree is CLEAN at 6238ee9a; rebuilding loses it. Keep or rebuild with
  /tmp/owner-instrumentation.patch + 2-line tag insertion (see history).
- Probe corpus: /tmp/sai-multiinst — many stale entries; trust only post-6238
  probes listed in this file.
