# Tuple-scrutinee match leaf patterns — next slice (9 corpus pkgs)

## Probe-established boundary (all confirmed, binary post-#720)

- `match pair { (a, b) => a + b }` binding-only tuple destructuring: PASS
  (kernel machinery exists — tuple_match_patterns_destructure_leaf_wise tests)
- `(0, b)` / `(a, 0)` literal leaves: FAIL — even all-primitive tuples
- `(R.A, true)` enum constructor leaves: FAIL
- tuple scrutinee form irrelevant: param, bound, inline all fail identically
- nested scalar matches as workaround: PASS
- Corpus: 9 pure-logic pkgs match `match \(` — accessible-audio-release-auditor,
  civic-service-request-triage, clockwork-escape-room, drinking-water-incident-
  coordinator, ipv4-subnet-planner, key-rotation-readiness-auditor,
  offline-field-sync-reconciler, railway-interlocking-auditor,
  spaceflight-mission-operations. State-machine (state, action) idiom.

## Slice: literal/constructor leaf patterns inside tuple destructuring

Kernel tuple pattern machinery exists (body.rs CompositeType::Tuple 147-167,
kind-mismatch diagnostics ~403-440). Work needed: leaf-wise literal/ctor
comparison + partial-coverage exhaustiveness ((0,b) doesn't cover all → `_`
arm required and must be understood as covering the remainder). Check scan-
side admission too — primitive_match_tail_shape_is_supported may gate the
leaf shapes before the kernel even runs.

## Corpus scan infrastructure (this turn)

- /tmp/ownerscan.sh + SAI_DEBUG_OWNERS=1 env var (instrumented in cli.rs
  coverage gates, UNCOMMITTED on devin/callrecv-builtin-method — decide
  whether to keep; currently it prints only FIRST failing owner because
  .all() short-circuits)
- /tmp/owner-map.txt: full per-package first-owner map. Roughly half show
  a visible body owner; half NO-OWNER-VISIBLE (gated before body coverage —
  signature-level or earlier: borrow params live here!)
- Corpus still 8/110 post array-slices+builtin-methods: multi-gating universal.

## Negative knowledge (all PASS already — do not re-probe)

expr indexing xs[i-1], index assignment xs[i]=xs[i-1], record field assignment
through var copies, `not` operator, array literals of records with enum/str
fields, enum-field records in general.

## Str methods: len/is_empty only per stage-1 spec — split_whitespace/
contains/count are all unimplemented (probe-confirmed FAIL). Core-library
scope decision, not a bug. corpus-search-ranker needs it + borrow mut — skip
that package.
