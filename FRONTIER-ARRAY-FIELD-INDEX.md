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
