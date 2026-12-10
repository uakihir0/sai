# Array-field-index frontier — RESOLVED (PR #718) + post-merge landscape

## What landed (PR #718, open — CI running)

- `o.sites[0].id` — indexing an array-of-records FIELD PROJECTION — now
  keys the element's nominal identity through `merged_array_field_projections`
  (the same hir-id table `.len()` receivers and iteration already consume);
  previously only `ExprKind::Path` bases keyed via `composite_initial_bindings`.
- Copies of array-typed projections (`let arr = o.sites`) seed the composite
  shape the annotation/`.filled` paths seed, so `arr[0].id` keys exactly like
  the direct chain. Implementation: sai_driver/src/lib.rs ~20153-20260.
- Probes: arrrec-direct-chain/letbind/via-bind/field/ret-elem/param-chain/
  construct + arrprim controls ALL PASS; full ladder 51 correct / 6 wrong
  (documented contracts+slices future work only).
- Shard 828/828 green post-rebase (incl. PR #717 test-block fix).

## CRITICAL correction to earlier pins (do not re-investigate)

- user-enum-in-Result was NEVER a frontier: artifact of naming probe enum
  `Err` colliding with core `Err` constructor. Non-colliding names pass in
  every position (match/construct/T/E). ALREADY PINNED at e0c2d6fd.
- while/for/arrays/assert/break/idx-assign/filled(None)/or-chains/
  cross-module consts: ALL already work. Static grep counts do NOT predict
  gates.

## Post-merge corpus landscape (measured with BOTH #717+#718 fixes)

- Corpus STILL 8/110 — no package was gated solely by tests+array-indexing.
  Multi-gating is universal.
- 25/102 failures are process-dependency packages (sai:process — separate
  stage-3 epic, includes trivially small ones like hello-world).
- 77/102 are pure-logic failures — the real frontier.

## New gates probed this round (corpus-search-ranker bisect)

- `borrow T` / `borrow mut T` non-receiver PARAMETERS gate at the SIGNATURE
  level (empty body FAILs) for ALL types (scalar/record/array). Only
  `self: borrow Self` receivers work. Only 10/77 pure-logic packages use
  borrow-mut though — NOT dominant. Borrow checking is Stage 1 per roadmap
  (impl/05) but `borrow T` as a TYPE should arguably admit at stage 0 —
  design decision needed before investing.
- `for _ in q.split_whitespace()` FAILs — Str splitting iteration; only
  1/77 packages — skip.
- break statements, `entries[i] = entries[i-1]` index assignment,
  `Array<Option<H>,4>.filled(None)`: ALL PASS already.

## Recommended next-turn investigation

The pure-logic failures have NO located diagnostics (umbrella only) —
bisect small ones directly: corpus-search-ranker (196 lines, shapes now
partly probed — remaining suspects: nested submodule calls
`ranking/order`.precedes, Str methods .len()/comparison on Str, early
returns with Err constructors inside if-chains), reading-log (199),
life-grid-lab (205 — but spec-invalid const-item array sizes cap it!),
clockwork-escape-room (219). A cheap high-value instrument: re-add the
UNSUPPORTED-FN-OWNER eprintln to cli.rs coverage gates (2 sites, ~line
4212/4392 pattern) to print which owner bails per package.

## REFINED root diagnosis: call-output array shapes never seed (next slice)

Probe matrix (px-* harness, binary with #717+#718 both):
- `nums()[0]` indexing a primitive-array call result: PASS
- `docs()[0]` record-array indexing + binding the element: PASS
- `for n in nums()` iterating ANY call-result array (primitive OR record): FAIL
- `for n in {let ns = nums(); ns}` — iterating a let-bound copy of a call
  result: FAIL (even primitive!)
- `docs().len()` on a call result: FAIL
- `for d in ds` / `xs[0].v` with ds a PARAM array of records: PASS
- field-projection arrays (`s.sites`): PASS everywhere post-#718

Root cause pinned: `composite_initial_bindings` seeds ONLY from (1) type
annotations, (2) `.filled` constructions, (3) copy propagation — see the
comment at lib.rs:~17446. A let initializer that is a direct CALL returning
`Array<E, N>` never seeds the shape, so iteration (which keys the iterable
through the composite shape for ALL element types) and `.len()` receivers
fail even when the callee's signature return type spells the array exactly.
Indexing escapes because the kernel types `expr[i]` directly from the
signature return type without needing the composite table.

Implementation sketch: scan-side, key "array call sites" (call hir-id →
(elem shape incl. ConstructorArrayElem::Record def, len)) from the callee
signature return type — the multi-instantiation epic's per-callsite return
machinery already computes these instantiations (direct_call_signatures /
transparent signature tables). Then: (a) seed composite_initial_bindings
for let bindings whose init is such a call exactly like the `.filled` path
at lib.rs:~17480-17500; (b) extend range_for_stmt_shape_is_supported
(lib.rs:28580) to admit ExprKind::Call iterables when the call's array type
is keyed; (c) len receiver walk needs the same treatment (body.rs:10672
consumes array_field_projections — check where len resolves receiver array
types for paths vs calls).

ALSO still open from this round:
- `for tok in text.split_whitespace()` — Str-split iteration unimplemented
  (1/77 pkgs, low value)
- borrow/borrow-mut non-receiver params gate at signature level (10/77,
  stage-1 design decision needed — roadmap puts borrow CHECKING in stage 1
  but borrow TYPES should arguably typecheck at stage 0)

Corpus idiom frequency: `for x in mod.fn()` direct-call iteration appears
in corpus-search-ranker, reading-log, clockwork-escape-room,
api-rate-limit-simulator, robust-statistics-lab, turn-based-duel (sampled) —
likely the most common remaining single gate shape in pure-logic packages.

## RESOLVED: call-output array iteration (PR #719, open)

Three surgical edits to sai_driver/src/lib.rs:
1. let-walk seeds composite_initial_bindings from PrimitiveCallOutput::Composite
   array shapes (~17510, inside the existing ExprKind::Call init branch)
2. range_for_stmt_shape_is_supported admits ExprKind::Call iterables when the
   callee signs Composite Array output (~28580)
3. iteration-element keying reads Nominal elem defs through direct_call_signatures
   for call iterables (~20345) — same shape as the path/projection cases
Verified: iter direct/bound for primitive+record elems PASS; soundness —
non-array iteration and elem type mismatches still reject; ladder unchanged;
shard 829/829.

## Still open (next-turn candidates, prioritized)

- `.len()` on call results (`nums().len()`) FAILS — len receiver walk doesn't
  read call-output shapes; same flavor as this slice, probably small.
- corpus-search-ranker remaining gates: split_whitespace iteration (3 uses!),
  borrow mut params (insert_ranked) — package stays gated without them.
- borrow/borrow-mut non-receiver params: signature-level gate, ALL types.
  Stage-0 typecheck of borrow types is arguably correct scoping (borrow
  CHECKING is stage 1) but is a design decision + large slice. 10/77 pkgs.
- The len receiver walk also doesn't key `.len()` for call outputs — check
  body.rs:10672 consumption of array tables when implementing.

## #718 MERGED (930a12e2, cumulative 27). #719 rebased onto it, in CI.

## len-on-call-output investigation head start (next turn)

KERNEL SIDE ALREADY WORKS: type_method_receiver (sai_ty/typeck/body.rs:~13729)
handles ExprKind::Call receivers via check_direct_call — composite array
outputs type correctly kernel-side. Therefore `nums().len()` gates SCAN-side:
the receiver-method signing / len admission walk in sai_driver accepts path
and field-projection receivers (array_field_projections) but never consults
direct_call_signatures for Composite outputs. Find the scan-side len receiver
admission (search: receiver_augmented_signatures construction ~lib.rs:16254,
the len receiver walk near array_field_projections len consumption) and add
the call case mirroring the field case. Estimated small slice — same pattern
as PR #719's three edits.

## len refinement post-#719: `let ns = nums(); ns.len()` PASSES — bound-copy len is FIXED by the composite seeding. Only DIRECT `nums().len()` still gates, scan-side (kernel handles Call receivers already via type_method_receiver/check_direct_call). Narrow slice: find scan admission of len builtin receivers and add the direct-call case.

## len scan-side investigation pointers (exact search results)

- receiver-method signing walk: sai_driver/src/lib.rs:19869-20637
  (scan_receiver closure at ~20461, receiver_augmented_signatures mutated
  at 20609) — this signs RECORD inherent methods, NOT array len builtins.
- Array len builtin has NO dedicated scan walk found yet — grep for
  len/USize in scan region 16000-22000 yields only array_filled machinery.
  Since `s.sites.len()` passes, len admission either rides the general
  method-call verification or a builtin path not yet located. Next step:
  instrument or read how `array_field_projection_len_method_checks` test's
  shape flows — find where the len call's primitive output is keyed for
  field receivers, then mirror for direct-call receivers reading
  direct_call_signatures Composite outputs.
- State: #719 in CI (ubuntu/windows green, macOS queued). After merge:
  rebase len work onto main.

## ROOT CAUSE PINNED: builtin-method-on-direct-call-receiver gate

`primitive_method_receiver_is_chain` (sai_driver/src/lib.rs:22769) admits:
Path / Field-recursion / Call-only-when-callee-is-Field (method chains).
A direct call receiver `nums()` has a PATH callee → no match → tail
admission at ~21820 rejects → umbrella. Same for primitive_method_receiver_
root_path (22790) which returns None for direct calls — resolution-sensitive
sites keying on the root path need a no-root-valid case. FIX SKETCH: admit
Call receivers whose callee is a plain Path when direct_call_signatures
keys the call (signature-validated output); root-path consumers must treat
direct-call receivers as valid-without-local-root (nothing to resolve —
the kernel's builtin method table validates the receiver type itself).
Check statement-position admission sites too (same helpers reused).
Soundness: admitting more receiver shapes is safe — kernel re-validates
everything (builtin method table checks receiver type/method/args).
