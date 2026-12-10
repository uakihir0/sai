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
