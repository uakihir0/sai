# Epic: per-site generic instantiation (Option/Result) — THE corpus frontier

## Evidence of dominance
- 86/96 Option-using packages use multiple distinct instantiations;
  82 use 2+ in a SINGLE FILE. access-policy-review 3, civic 4,
  invoice 10 distinct.
- Minimal repro: `fn f(x: Option<Rule>)` + any `Option<U32>`
  construction in the same body (even before the match) gates.
  Separate bodies with different instantiations PASS (per-body table).
- Array-nested instantiations (Array<Option<Rule>, N>) DO seed the
  global table today and conflict with scalar uses.

## Why per-body uniqueness is load-bearing (not laziness)
Kernel types erase instantiation: everything is `Nominal(option_def)`.
Without uniqueness, `take2(x)` with x: Option<Rule> passed to an
Option<U32> param would unsoundly check. Any relaxation must restore
flow-soundness another way.

## Kernel is instantiation-agnostic (key measurement)
- body.rs has ZERO direct `generic_instantiations` uses (~10 incidental
  "instantiation" mentions). The DRIVER pre-resolves payload leaves
  (ConstructorFieldType etc.) through the global table and hands the
  kernel concrete types. Instantiation awareness is a scan-side
  concept today — the kernel never needs it for payload checking.

## Slice-1 design candidate: scan-side per-binding instantiation flow filter
Sound, no kernel type-model change:
1. Scan tracks instantiation per BINDING (params, lets, copies —
   propagate along copy edges like other scan products in the fixpoint).
2. Constructor sites resolve expected instantiation from flow context
   (annotation / callee signature param / assignment target / return).
   Needs scan-side expectation propagation — new machinery.
3. Flow points (call args, assignments, returns, constructor payloads)
   compare expected vs actual instantiation; mismatch → gate body
   (conservative, sound). Ambiguous/unconstrained constructions gate
   as today.
4. Kernel unchanged: admitted bodies are still mono-instantiation PER
   FLOW TRACK, so bare-Nominal kernel typing stays sound.
Corpus reality check: `decide()` in access-policy-review never FLOWS
Option<Rule> values into Option<U32> contexts — the tracks are
parallel — so a flow filter admits them where the global table rejects.

## Alternative: full instantiation in kernel LocalType
Nominal(def) → Nominal(def, leaves). Correct-general but touches every
unification/comparison/constructor path in the kernel — much larger.

## Open questions
- How do constructor sites currently infer payload when context-free?
  (`let x = Some(3)` — unannotated.) Does inference already exist or
  is annotation always required? Determines machinery reuse.
- Interaction with the projection fixpoint: instantiation per binding
  must join the same fixpoint as nominal_binding_record_names.

## Queue behind epic
- `?` try operator (confirmed unimplemented; corpus frequency TBD)
- sai:process+borrow (25-33 packages, separate epic, stage-3)

## Experiment result (negative knowledge): disabling conflict gates does NOT unlock bodies

Hacked all 10 uniqueness conflict gates to first-wins — the minimal
multi-instantiation repro STILL FAILS and corpus stays 5/110. The
uniqueness GATE is not the bottleneck: downstream scan machinery
CONSUMES the single instantiation (e.g. `substitute_core_param_leaf`
resolves direct-call signature payload leaves through the one table —
with first-wins, the wrong leaf propagates and the body gates anyway).
Conclusion: no shortcut exists — the work is genuinely per-site
instantiation resolution at every consumer, not removal of the guard.
This also means the epic cannot be validated incrementally by
payoff-ceiling hacks; implement slice-1 properly.

## Constructor-site payload inference: does not exist today
`let x = Some(3)` unannotated FAILS even in mono-instantiation bodies.
All constructor typing today is expectation-driven (annotations,
signatures, filled-array element types). Corpus code is written in
that style (e.g. `var matching_allow: Option<U32> = None`), so a
scan-side expectation-propagation design matches reality.

## Slice-1 implementation map (detailed, from source reading)

### Key structural facts
- Param seeding point (~lib.rs:16005-16082): `collect_generic_instantiations_recursively`
  ALREADY extracts per-parameter instantiation leaf vectors at seeding time.
  The conflict `return Ok(None)` there is the wholesale gate. Per-binding
  seeding here is nearly free — the data is in hand.
- Consumers of the global table: 52 `generic_instantiations` uses. Key ones:
  - tuple-variant payload substitution (lib.rs:20250 area): qualified tuple
    variant sites substitute leaves through THE global table —
    `substitute_foreign_payload_leaf(leaf, instantiation)`.
  - `substitute_core_param_leaf` (lib.rs:16700ish): direct-call signature
    payload leaf substitution — again global-table driven.
  - These substitution HELPERS are already per-instantiation in form — they
    take `instantiation: Option<&Vec<InstantiationLeaf>>`. The work is
    choosing the RIGHT instantiation per site instead of the global one.

### Incremental implementation order (each step sound, gate stays as safety net)
- A) `binding_instantiations: HashMap<BindingId, (DefId, Vec<InstantiationLeaf>)>`
  scan-side. Seed at: param seeding (data in hand), annotated lets (same
  extraction path), iteration bindings over typed arrays. Propagate through
  copy edges in the existing fixpoint (mirrors nominal_binding_record_names).
  ADDITIVE — no behavior change.
- B) Flow-point checks (THE soundness crux): at direct-call args,
  assignments, returns, constructor payloads — wherever a generic nominal
  value flows into an instantiated context — compare the binding's actual
  instantiation (A) leaf-wise against the expectation's. Mismatch or unknown
  → gate (same user-visible outcome as today, never weaker).
- C) Constructor sites: already expectation-driven; verify each expectation
  position (annotation/sig/return) keys the site leaves per-site rather than
  through the global table. Mostly mechanical substitution-source swaps.
- D) ONLY THEN: uniqueness conflicts stop being wholesale gates — bodies
  admit when per-flow-track consistent. Corpus repro validation:
  `fn f(x: Option<Rule>)` + `Option<U32>` construction in-body must pass;
  `take2(x)` cross-track flow must still fail.

### Negative knowledge reinforcement
Kernel erasure means unsoundness ONLY via same-def cross-instantiation flow.
Different defs never confuse. Non-generic values never confuse. The flow
filter only needs instantiation data for generic-nominal bindings — most
bindings in most bodies are irrelevant, keeping the fixpoint cheap.

### Tuple scrutinee / const-generics deprioritized (measured)
- tuple `match (a, b)`: 12 pkgs but 11/12 are multi-instantiation anyway —
  epic-first. Only clockwork-escape-room benefits before the epic.
- const-generic array lengths: 19 pkgs, same overlap. Lowering+eval feature.

## Slice-1 progress state (branch devin/epic-per-binding-instantiation, 2 wip commits)

DONE (compiles clean, NO behavior change, not yet fmt-clean — run cargo fmt before push):
- `binding_instantiations: HashMap<BindingId, (DefId, Vec<InstantiationLeaf>)>` declared (~15795)
- param seeding: direct `Option<Rule>`-shaped params seed it (~16045 area)
- annotated lets seed it inside seed_let_binding (composite shape block)
- copy_edges propagation added in the fixpoint (after nominal name copies) +
  entries_before/after convergence accounting updated

NEXT STEPS (in order):
1. Trace how annotated-let constructor sites (e.g. `var y: Option<U32> = None`)
   currently key constructor leaves THROUGH THE GLOBAL TABLE — search the
   scan for where annotation-driven constructor expectations resolve leaves
   (probably near enum_tuple_variant_sites/unit variant keying ~18000-18400).
   These must read the annotation's own per-site extraction instead.
2. Then the conflict hard-gates (`return Ok(None)` at seeding points) can
   soften to erase-entry; bodies whose flows are all per-site-consistent pass.
3. Soundness backstop BEFORE softening anything: flow positions where a
   binding of unknown/different instantiation reaches an instantiated context
   must gate — the per-binding table makes cross-track flows detectable
   (compare leaf-wise at direct-call args first — the dominant corpus flow).
4. Validate with the minimal repro ladder: param+annotated-scalar passing,
   cross-track call still failing.
- fmt reminder: `cargo fmt` before any push; full shard currently 821 on main.

## Slice-1 BREAKTHROUGH state (branch devin/epic-per-binding-instantiation, 4 wip commits)

**minimal-multiinst PASSES for the first time** — param `x: Option<Rule>` +
`var y: Option<U32> = None` + `y = Some(3)` + match-on-x all in one body.
Mono regressions: none observed in probes (shard NOT yet run).

Implemented:
- binding_instantiations (params, annotated lets, copy propagation) — step A
- constructor_instantiations seeded at annotated-let init + assignment positions
- constructor_variant_names tracking at both keying sites
- per-site payload re-substitution for core Option/Result at assembly time
- EXPERIMENTAL: both conflict hard-gates softened to erase-entry

**WARNING — NOT MERGEABLE in current form**: gate softening without flow
verification is UNSOUND. Bodies pass whenever per-site resolution happens to
cover them; cross-track flows are not yet checked. Required before PR:
1. Pattern payload substitution per scrutinee binding (match x { Some(r) }
   payload must resolve through x's instantiation — currently still global
   table, which conflicts erase → payload untyped → some bodies still gate)
2. Flow verification: any position where a generic-nominal value flows into a
   context expecting a different instantiation of the same def must gate —
   direct-call args first. Anything unverifiable must gate (conservative).
3. Full shard + mono regression probes.

Validation ladder state: minimal-multiinst PASS, mono-match PASS,
mono-scalar PASS, cross-track-call FAIL (incidental — verify after flow checks).

## CRITICAL negative result — per-site constructor/pattern substitution alone has ~zero corpus payoff

Measured on the experimental branch (pre-rebase, missing #709): 6/110 — the
same six as merged main. Even with BOTH conflict gates unsoundly softened AND
per-site constructor+pattern substitution implemented, NO additional corpus
package passes. Interpretation: real corpus multi-instantiation bodies flow
generic values through many more positions than constructor/match sites —
direct-call args (`validate(x)?`), copies, method calls, field projections —
so partial per-site coverage never completes a whole body. The epic only pays
off when per-site resolution covers essentially ALL flow positions, i.e. the
full flow-verification design. This is a large multi-turn implementation.

Implication for prioritization: the epic's marginal unlock is backloaded —
nothing merges usefully until flow coverage is nearly complete. Consider
whether bounded non-epic work (tuple match 12pkg, const generics 19pkg,
sai:process+borrow 25-33pkg independent epic) yields merges sooner. The
sai:process+borrow epic is INDEPENDENT of multi-instantiation and blocks most
mono-instantiation packages.

## Flow verification design (required for sound merge)

Existing machinery discovered:
- `adopt_called_signature_instantiations` (lib.rs:30234): adopts callee
  instantiations into the body table, conflicts silently erase.
- `signatures_covered_by_body` (~30320): filters out call signatures whose
  instantiations mismatch the body table — ALREADY a body-wide flow filter.
- Callee-side signing (55641): callee fn signatures carry their own
  instantiation table derived from the callee's annotations.

The remaining soundness hole: the ARGUMENT at a call site may belong to a
different instantiation track even when the callee matches the body table —
kernel compares bare DefIds. Required closure: at each direct-call site, for
each argument that is a path binding with a known binding_instantiation,
compare its leaves against the callee signature's instantiation for the
corresponding param nominal def; mismatch → drop the call's keying (conservative
gate). Same check needed at copy/assignment positions (binding_instantiations
propagation must GATE conflicting copies, currently silently propagates) and
at return position. Untracked flow positions involving generic-nominal values
(method calls, indexing, binary ops, field projections of generic values)
must conservatively gate while any multi-instantiated def is live in the body.

State: branch devin/epic-per-binding-instantiation rebased onto main@#709,
5 wip commits, shard 820/820 green, minimal-multiinst PASSes experimentally.

## heba bisection confirms epic dominance (no bounded bypass)

home-energy-bill-auditor emits ONLY the stage-0 umbrella diagnostic. Root
cause chain discovered:
- The umbrella (`check_incomplete_diagnostic`, cli.rs:1868 `if
  !check_slice_is_supported`) fires when the package's root coverage classes
  all fail — coverage includes BODY analyzability per the comment at
  cli.rs:8255 ("verifies every owner resolved and supported before the slice
  reports covered, so an unanalyzable body still gates"). One unsupported body
  construct silently collapses the whole package to the umbrella with no
  location info — costly to bisect (this note saves future bisection time).
- heba passes fully when quote.sai bodies are stubbed. Individual-function
  stubbing never passes because the unsupported constructs are spread across
  bodies: `validate_usage(usage)?` + `Ok(BillQuote...)` construction means
  quote's body handles BOTH `Result<U32, BillError>` (call return) and
  `Result<BillQuote, BillError>` (its own return) — two Result instantiations
  in one body even after desugaring `?` to a match. CONFIRMED: heba is
  multi-inst-blocked, not a bounded target.
- Validated as NOT blockers (probe PASS in heba context): const declarations,
  cross-module const imports AND their use in body comparisons, private
  helper fns, match on record-field enum scrutinee with unit variants.

## Independent-unlock quantification (decisive prioritization data)

Packages blocked on each feature WITHOUT multi-instantiation overlap:
- const generics alone: 1 pkg (life-grid-lab)
- tuple match alone: 1 pkg (clockwork-escape-room)
- sai:process+borrow alone: 12 pkgs — but requires synthesizing the sai:process
  package (Env/Stdout/ExitCode), `owned` param annotations, effects clauses,
  and `borrow` — a large multi-feature epic, confirmed by hello-world shape
  (`use sai:process` fails stage-3 "dependencies not implemented").
- everything else: multi-instantiation epic.

CONCLUSION: multi-instantiation is the only high-payoff target; its payoff is
backloaded on full flow-position coverage. The mergeable path is the pinned
flow-verification design: per-site resolution + conservative gating of
untracked flow positions while multi-instantiated defs are live.

## Flow verifier implemented but has a false-positive bug (wip commit, branch tip)

Design implemented: defs multi-instantiated in a body keep per-site
resolution only when every path use of their bindings is a verified position
(match scrutinee / same-instantiation copy end). Otherwise constructor and
pattern per-site entries are dropped, restoring mono-erasure gating (sound).

Validation ladder after the verifier + rebase onto main@#709:
- record-side-only (param x matched, mono): PASS
- mono-scalar (no param): PASS — proves assignment seeding + constructor
  re-substitution machinery works when the verifier does not run
- same-track-copy (y: Option<Rule> = x): PASS — copy whitelisting works
- cross-track-call take(x): FAIL — correct soundness gate
- cross-track-copy (let z = x unannotated): FAIL — over-conservative but
  sound (z has no annotation so the copy is not whitelisted; acceptable)
- minimal-multiinst / scalar-side-only / no-match-at-all: **FAIL — FALSE
  POSITIVES**. `var y: Option<U32> = None; y = Some(3)` fails whenever a
  second instantiation merely EXISTS in the body (x param even UNUSED).
  Since mono passes, the verifier's untracked-use detection is wrongly
  firing. Suspects, in order:
  1. constructor callee paths `Some`/`None` may resolve through
     resolved_plain_local_path_binding to something in binding_instantiations
     (they are path EXPRESSIONS inside call/init positions and the use-walk
     visits them) — most likely: `None` in `var y: Option<U32> = None` and
     `Some` in `y = Some(3)` are path expressions; if they resolve to any
     binding id present in the table the use counts as untracked.
  2. hir_id keying mismatch between constructor_instantiations (rhs hir id
     of the CALL) and enum_tuple_variant_sites keys.
  3. whitelist scrutinee hir_id mismatch (less likely — same node).
  Next step: instrument which binding/def pairs land in untracked_defs for
  the no-match-at-all probe; fix 1 is likely to skip paths that do not
  resolve to LOCAL bindings (check what resolved_plain_local_path_binding
  matches — maybe restrict by PatKind::Binding locals only).
Shard state unknown after verifier — run before continuing.

## Slice-1 PR #710 created — sound multi-instantiation accepted

Validation ladder all correct: minimal-multiinst/scalar-side/same-track-copy/
mono-scalar PASS; cross-track-assign/init/call FAIL. Shard 822/822.
Key design fix this session: soft fallback (drop per-site resolution) was
INSUFFICIENT — kernel bare-DefId equality accepts cross-track copies with no
constructor involved. Redesigned to a hard gate: any non-whitelisted path use
of a multi-instantiated binding rejects the body (`return Ok(None)`), same
mechanism as the former conflict gates. Assignment LHS whitelisted as write
positions (visit_block_expressions DOES walk assign lhs/rhs — was the false
positive cause).

## OPEN soundness question under investigation (pre-PR-merge critical)

Probe on the epic branch: `let z = make()` (make() -> Option<Rule>) + `var y:
Option<U32>` + `y = z` — PASSES. This is a genuine wrong-accept IF the body
typechecks the copy. Two theories: (a) the copy really typechecks — erasure
unsoundness, regression vs main's hard gates — must fix before merge;
(b) `make()` is unsigned (coverage-filtered) making z opaque and the copy
uncheckable — vacuous pass, possibly pre-existing on main. z is unannotated
so binding_instantiations never sees it: the verifier cannot track
call-return instantiations yet — a real gap either way. Awaiting main-binary
comparison build in /tmp/sai-main-check.

## Slice-1 finalized — soundness regression caught and fixed pre-merge

The initial push had a REAL soundness regression caught by probing against a
main-built binary (worktree /tmp/sai-main-check — keep this technique):
`let z = make()` (make() -> Option<Rule>) + `var y: Option<U32>` + `y = z`
PASSED on the branch but FAILED on main. Root cause chain:
1. `entry.remove()` softening was semantically wrong — erasing conflicting
   seeds made coverage-filter behavior diverge from main unpredictably.
2. Even with correct keep-first semantics, the vacuous-copy hole remains:
   on main the seeding hard gate was the ONLY thing rejecting such bodies —
   downstream never type-checks opaque-value copies. So call-return conflicts
   MUST keep the hard gate: restored `return Ok(None)` for
   call_return_instantiations conflicts, while annotation/param seeds
   (verifier-tracked) use keep-first.
3. Existing test generic_let_annotations_check encoded the old invariant —
   its no-cross-flow conflict case is now SOUNDLY accepted (constructor
   checking is leaf-exact regardless of which track the global table holds);
   test updated with explanation. Return-position cross-flow cases in it
   still gate via the verifier.

Final validation: probe ladder all correct (minimal-multiinst PASS,
cross-track assign/init/call/call-return FAIL, mono/same-track PASS),
shard 822/822, corpus 7/110 unchanged. CAREFUL: corpus measurement is
contaminated if cargo builds run concurrently — measure only after all
builds settle (false readings of 6/110 and 1/110 observed).

## Follow-up slices in payoff order
1. Call-output instantiation tracking + `?` operator — the dominant corpus
   shape; requires seeding binding_instantiations from callee output
   instantiations per call site, and match-on-call-result scrutinee support
   (scrutinee currently must be a path binding).
2. Direct-call argument verification against callee instantiations.
3. User-enum constructor per-site resolution (currently global-table —
   leaf-exact so sound, but acceptance is seed-order dependent).

## Slice-1 boundary clarification + extensions (pushed in 2f4faac8)

Adversarial review results (all sound, two completeness gaps fixed):
- shadow-copy `let x = y` passing is SOUND — unannotated shadow binding
  inherits the source instantiation via copy propagation, so the copy is
  same-track. Not a bug.
- FIXED: nested if/loop blocks were not scanned for copy-end whitelisting
  (only ExprKind::Block recursion) — copies inside `if true { let z = x }`
  falsely gated. Added If/Loop arms.
- FIXED: return positions — tail/`return` operands whitelisted when the
  binding instantiation matches the output type instantiation.
  return-x-sound PASS, return-x-wrong-track correctly FAILs.
- if-let scrutinees work (they lower to Match regardless of source).

## HARD BOUNDARY discovered — signature-level conflict gate

`pub fn f(x: Option<Rule>) -> Option<U32>` gates EVEN with a trivial body —
the owner's own signature mentioning one def at two instantiations is
rejected before body analysis (the verifier debug never fires). This is
sound-necessary today because callee signatures carry ONE instantiation
table per def — callers cannot verify per-position — so conflicting
signatures must not sign anyway. Slice-1 acceptance = multi-instantiation
INTRODUCED IN THE BODY with consistent signature positions. Relaxing the
signature gate requires per-position signature instantiation
representation — a slice-2+ prerequisite for the corpus `validate(x)?`
shape (which is exactly a signature-conflicting callee + caller pattern).

## CORRECTED quantification — `?` operator is nearly absent from corpus

Only **2/110** packages use the `?` operator. The 86 multi-instantiation
packages use explicit match-on-call-result instead. Slice-2 does NOT need
the Try operator at all — major scope reduction.

Dominant corpus flow shapes (from access-policy-review etc.):
1. match on INDEXED element `principal.roles[index]` — scrutinee is an
   Index expression, not a path binding — needs scrutinee-expression
   instantiation resolution beyond plain paths.
2. helper functions taking Option params called with locals — needs
   direct-call argument verification (per-callsite coverage).
3. constructor expectations inside match arms (`Some(candidate)` as the
   arm value) — expectation flows from match-result type / output type.
4. var + reassignment in loops with call/constructor RHS.

Baseline probe results on slice-1 binary: call-result-match works already
when instantiations don't conflict (mono). The conflicting case
(validate: Result<U32,E> vs f-output: Result<Out,E>) is the precise
slice-2 target. Slice-2 pieces: (a) seed unannotated call-result bindings
from callee output instantiation, (b) seed constructors at return/tail
positions from output instantiation, (c) relax coverage filtering to
per-callsite verification, (d) convert the call-return hard gate back to
tracked status once (a) lands.

## Slice-2 implementation plan (per-callsite verification)

Threading constraint discovered: `direct_primitive_call_sites` keying runs in
the per-body driver loop (line ~57315) BEFORE the body scan, but per-callsite
argument verification needs binding instantiations computed IN the scan —
circular dependency. Resolution: instantiation SEEDS are syntactic (params +
annotations need no fixpoint) — compute them in a pre-pass before call
keying; copy propagation stays scan-side refinement. Then:

1. Pass UNFILTERED primitive_function_call_signatures into call keying plus
   the pre-pass binding instantiations.
2. At each call site: for each argument path binding with known
   instantiation, compare against the callee signature's instantiation for
   the param's nominal def (per-def comparison is exact because callee
   signatures are internally mono-instantiation). Mismatch/unknown → the
   call does not sign (conservative). Constructor/composite args: existing
   shapes. Calls with no generic-nominal positions sign as today.
3. Thread the callee OUTPUT instantiation into `inputs.direct_call_signatures`
   or a parallel table keyed by call hir id — the scan then seeds unannotated
   call-result bindings into binding_instantiations (piece a), and constructor
   seeding at return positions uses output instantiation (piece b).
4. Once call-results are tracked, convert the call-return conflict hard gate
   back to keep-first (tracked) — carefully: only conflicts where BOTH seeds
   are tracked can soften; untracked adoptees still gate.

The kernel PrimitiveCallOutput::Record is bare-DefId erased — fine, because
the scan-side verification is what makes erasure sound, same as the rest of
the slice architecture.

## Status update (post-#710 merge, slice-2 in flight)

**Merged**: #710 — slice-1 per-binding tracked instantiation bodies (3
soundness rounds: cross-track assignment hard gate, call-return conflict hard
gate, nested-block/return whitelisting). Corpus reconfirmed 7/110 after merge.

**PR #711 (open)**: piece (b) DONE — constructors at instantiation-known
positions (return positions + annotated-let initializers) seed from the
position's expected instantiation, propagating structurally through match
arms / if branches / nested blocks via shared `seed_expectation_constructors`.
Probe ladder rebuilt at /tmp/sai-multiinst/run.sh (15 probes, all correct —
note: sai comments are `//`, NOT `##`; probes are package-shaped with
sai.package + src/lib.sai, harness regenerates them).

**Remaining slice-2 pieces**: (a) call-result binding seeding, (c) coverage
relaxation, (d) conflict softening — exactly as planned above.

## CRITICAL soundness addition to the slice-2 design (not in original plan)

**Danger case — direct call scrutinee**: `match make_opt_rule() { Some(r) => .. }`
in an otherwise-mono body (body table: `Option -> [U32]`). If coverage
relaxation signs this call, the kernel types the result instantiation-blind,
and pattern payloads would substitute at the keep-first `[U32]` track while
the actual payload is `Rule` — UNSOUND, and no binding use exists for the
flow verifier to catch (the scrutinee is a call expression, not a path).

Resolution (chosen): key `pattern_instantiations` not only by scrutinee
*binding* but also by scrutinee *call hir id* — the per-callsite output table
already carries exactly this instantiation keyed by call expression hir id.
Lookup order in match-pattern seeding: (1) scrutinee is a plain path with
tracked binding → binding instantiation; (2) scrutinee is a direct call with
per-callsite output → callsite instantiation; (3) neither → no re-substitution
(erased fallback gates naturally in multi-inst bodies). Same applies to
if-let scrutinees.

**Soundness invariant clarification** (validates the whole architecture): the
kernel compares nominals by bare DefId and is fully instantiation-blind; the
scan overlay is the SOLE soundness guarantor for multi-instantiation bodies.
Therefore coverage relaxation cannot introduce unsoundness BY ITSELF — it only
widens what the kernel types. Unsoundness would require a flow position where
(a) the kernel accepts instantiation-blindly AND (b) the scan neither
verifies the instantiation nor gates the body. The audit checklist for any
new whitelisted position: constructor positions (seeded), copy ends
(compared), match/if-let scrutinees (pattern re-substitution), returns
(output comparison), call args (GATED — non-whitelisted), arithmetic (GATED).
Record-constructor embed positions are NOT yet instantiation-compared —
conservative false negative (`field-ctor-embed-conservative` probe documents).

## Per-callsite table implementation notes (piece a/c groundwork)

`adopt_called_signature_instantiations` (lib.rs:30561) already walks every
direct call at owner level AND resolves callee targets (plain paths +
module-alias field paths through ModuleMemberIndex). Extending it to record
`HashMap<HirId /* call expr */, (DefId, Vec<InstantiationLeaf>)>` per-callsite
output instantiations is mechanical — the data is in hand at the walk.
Pass to the scan through `inputs` mirroring `body_generic_instantiations`
(owner-tagged RefCell). Then: seed `let z = call()`/`var z = call()` bindings
into binding_instantiations scan-side, soften the call-return conflict hard
gate to keep-first ONLY for defs with at least one tracked seed, and relax
`signatures_covered_by_body` for output-only conflicts. Ordering: per-callsite
table first (no behavior change), scan seeding second (probes), coverage last.

## Slice-2 scope expansion — THREE additional required pieces (probed, post-#710)

Representative analysis of `access-policy-review` (the corpus-dominant shape):
its `decide` body instantiates `Option` at THREE tracks (U32, Role, Rule) and
exercises every remaining gap in one function. Mono versions of ALL shapes
below already pass on main — the gaps are multi-instantiation-only. Probes
live in /tmp/sai-multiinst (`multi-*` prefix, all currently WRONG(FAIL) =
gated, want PASS):

1. **multi-indexed-scrutinee** — `match policy.rules[index]` / `match xs[i]`:
   pattern re-substitution keys off scrutinee path BINDINGS only; indexed or
   field-projected scrutinees have no binding → erased fallback → gate.
   Fix: derive the array element type scan-side (annotation-driven array
   shapes for direct arrays; record field types via `record_composite_fields`
   for projected ones), resolve the element's generic nominal instantiation,
   key pattern_instantiations by scrutinee-expression shape. NOTE: mono
   bodies handle this fine today (`indexed-scrutinee-mono`/
   `indexed-scrutinee-field` PASS) because the mono table carries the single
   instantiation — only multi bodies need the per-site keying.

2. **multi-call-arg** — `lowest_rule_id(matching_allow, rule.id)` with tracked
   `matching_allow: Option<U32>`: the flow verifier gates ALL call-argument
   uses of tracked bindings. Fix = the per-callsite argument verification
   already designed above (pre-pass syntactic seeds + per-def comparison
   against callee param instantiations). This is the circular-dependency
   piece — the hardest of the three.

3. **multi-record-field-ctor** — `Decision(rule_id: Some(rule_id))`:
   constructors in record-constructor FIELD positions erase in multi bodies.
   Fix: seed constructor_instantiations for record-constructor field values
   from the field's annotated type — the scan's record tables
   (`record_composite_fields`/`records`) carry field types, mechanical.

Also confirmed: `call-arg-matching`/`record-field-ctor` mono baselines pass,
so no kernel work is needed — all three are scan-overlay keying gaps.

Slice-2 completion definition (unblocks the dominant corpus shape):
call-output tracking (a/c/d) + pieces 1-3 above. Ordering suggestion:
3 (mechanical) → 1 (moderate) → a/c/d (call outputs) → 2 (hardest, needs
pre-pass). access-policy-review is the acid test — when it checks end-to-end,
the dominant shape is unlocked.

wip commit on devin/epic-slice2-call-instantiation: per-callsite output
instantiation table collected owner-side (`body_call_output_instantiations`
inputs field, both adoption call sites) — NO consumers yet, behavior-neutral
(probes 15/15). Scan-side seeding deliberately withheld: seeding without
conflict softening is useless (conflicts hard-gate before scan) and risky
(false-positive gates on currently-passing bodies whose untracked z flows
freely-but-soundly at the single table track). Seeding MUST land together
with the conflict softening + coverage relaxation.

## CRITICAL discriminator finding — record constructors with generic fields gate UPSTREAM of field-init checking (post-#711 investigation)

Probe matrix (all in /tmp/sai-multiinst):
- `zz-scalarrec` (scalar-only record constructor in multi body) — PASS
- `zz-genericrec-nocons` (`D(rule_id: o)` — generic field, value is a plain
  param, NO constructor involved) — FAIL
- `zz-bare`/`zz-matchonly`/`zz-nomatch` — FAIL
=> The gate is NOT constructor keying. Instrumentation proof: the record
constructor walk's args loop NEVER FIRES in multi bodies (fires 3x in mono).

ROOT CAUSE (lib.rs ~17864): the record-constructor walk ABANDONS the whole
constructor (`return`) unless EVERY field resolves via `composite_field_def`,
and that helper enforces mono-table consistency: instantiation-spelled field
types (`Option<U32>`) must match the body table's seed for the base def
exactly. In a multi body the table seeds the first track (e.g. Rule), the
field declares U32 -> mismatch -> helper returns None -> constructor abandoned
-> body bails (umbrella error) BEFORE any field-init or constructor-in-field
keying runs.

FIX DESIGN (next slice piece, prerequisite for multi-record-field-ctor):
record constructor generic fields need PER-SITE instantiation keying like
everything else in the epic:
1. Parse the field type text once per constructor site: split_generic_type_text
   + resolve_text_instantiation_leaf -> (field_def, leaves), keyed by
   (constructor hir id, field symbol) or per-field-value hir id.
2. ConstructorFieldType::Record stays bare kernel-side; soundness comes from
   scan verification of the VALUE flows: field-value positions become a new
   whitelisted class ONLY when the value's instantiation matches the
   field-declared leaves exactly (constructor values seed from the declared
   leaves — the seeding implemented in the wip commit; path/copy values
   compare instantiations like copy ends). Mismatch/untracked -> not
   whitelisted -> verifier gates.
3. The mono-table consistency check in composite_field_def stays for mono
   bodies; in multi bodies the per-site table takes over. Simplest correct
   gate change: admit the field when EITHER the table consistency holds OR
   the body multi-instantiates the base def (per-site verification then
   guards). NOTE: abandoning the constructor walk also loses the structural
   diagnostics — keep the walk running and only loosen the leaf consistency.

wip state on devin/epic-slice2-call-instantiation (local, unpushed):
- per-callsite output instantiation table (owner-side collection only)
- record-field constructor seeding (constructor_instantiations keyed from
  declared field types) — correct in principle but INSUFFICIENT alone:
  blocked by the upstream gate above. Sound because seeding is inert until
  consumed; keep for the per-site field slice.
- probe harness /tmp/sai-multiinst/run.sh: 20 pass + 7 documented WRONG
  (multi-call-arg, multi-indexed-scrutinee, multi-record-field-ctor, zz-*)
  which are exactly the remaining slice-2 scope.

## wip WARNING — multi-record-field slice PARTIAL, do not merge as-is

Branch devin/epic-slice2-call-instantiation tip (f495b19b onward) implements:
composite_field_def multi-loosening (binding-count test), per-site
record_field_value_instantiations table, constructor seeding, verifier
whitelisting of matching-instantiation field-value paths, hard gate for
unverifiable shapes (calls/match-if composites in generic field positions).

Probe status: zz-bare/zz-nomatch/zz-scalarrec PASS (correct). BUT:

1. **SUSPECTED SOUNDNESS HOLE — field-ctor-embed-conservative now PASSES
   (want FAIL!).** `Box2(o: x)` with x: Option<Rule> into field o: Option<U32>
   — cross-instantiation embed must gate. Hypothesis: the verifier's use-scan
   (or visit_block_expressions itself) does not descend into record
   constructor field-value arguments, so x's use is invisible — whitelisting
   correctly refuses but nothing gates. INVESTIGATE FIRST: check whether
   visit_block_expressions / the use-scan walk descends into record
   construction args (ExprKind record-construction variant). If not, either
   extend the walk or add explicit record-field use scanning to the verifier.

2. zz-genericrec-nocons FAILS but should PASS — `D(rule_id: o)` matching
   instantiation path value — the whitelist should cover it. Same root
   cause candidate as (1): if the verifier walk never visits the field-value
   path expression, it cannot whitelist it either — whitelisting happens in
   a visit_block_expressions walk keyed on hir ids, but if the visitor never
   descends into record constructor args the path is never seen. CONFIRMS
   the visitor-descent hypothesis — both symptoms have one cause.

3. zz-matchonly/multi-record-field-ctor still FAIL — constructors inside
   match arms flowing to record construction — uninvestigated, possibly
   same root cause or match-arm tail propagation.

FIX ORDER: (a) verify/extend expression descent into record constructor
field values in whatever walk the verifier uses; (b) re-run ladder —
expect zz-genericrec-nocons PASS, field-ctor-embed-conservative FAIL
restored; (c) then investigate zz-matchonly; (d) full shard + new
regression tests before any PR. The mono record-field-ctor baseline and
the rest of the ladder still pass — no mono regression observed.


## RESOLVED — record-field slice landed as PR #712 (design corrections)

The earlier "SUSPECTED SOUNDNESS HOLE" warning was a FALSE ALARM caused by a
mislabeled probe: `field-ctor-embed-conservative` actually contained a
SAME-instantiation embed (renamed field-same-flow without changing content).
True cross probes (`field-ctor-embed-cross`, `field-ctor-call-cross`) correctly
FAIL — the verifier use-scan does descend into record constructor args (they
are `ExprKind::Call` in HIR, no dedicated variant).

Final landed design (supersedes the earlier sketch):
- composite_field_def admits whenever leaves resolve — NO count test, NO
  consistency precondition. Key insight: per-position verification is exact,
  so admission needs no precondition; and admission is strictly additive
  (currently-passing bodies unaffected).
- record_field_value_instantiations keyed by field-value hir id carries
  (def, leaves, diverging) — diverging = leaves != body-wide seed.
- Verification hoisted OUT of the multi_defs conditional: diverging positions
  can appear in count-1 bodies (`zz-matchonly`: single Option<Rule> param,
  U32 field with constructor values — sound, now passes).
- Whitelisting applies to ALL positions (consistent ones too — the multi
  use-scan watches every use, so even same-track embeds need the whitelist);
  hard gates apply only to DIVERGING positions (consistent mono bodies must
  keep accepting direct calls — table consistency + #710 call-return gate
  already make them sound).
- mismatched local paths hard-gate unconditionally — uniform, equivalent in
  all cases (mono-consistent mismatch is impossible; multi is covered by
  use-scan anyway; diverging needs it).
- zz-genericrec-nocons original probe was INVALID: two Option mentions in
  the signature hit the pre-existing signature-conflict boundary, not the
  field slice. Rewritten with local annotated binding — passes.

Probe ladder now 27/29; remaining multi-call-arg + multi-indexed-scrutinee
are the next slices.


## wip indexed-scrutinee slice — keying proven, mono-table interference isolated (branch devin/epic-slice2-indexed-scrutinee)

Implemented: indexed match scrutinees over record-field arrays key pattern
instantiations from the field's declared element type — `match p.rules[i]`
with `rules: Array<Option<Rule>, N>` keys `[Rule]`. Collection lives INSIDE
the source-file conditional scope (record_composite_fields visibility),
collects into indexed_pattern_instantiations early, merged into
pattern_instantiations at its declaration. Instrumentation PROVES keying
fires correctly (IDXSCRUT-KEY) and re-keying applies (PATREKEY site_present=true).

Residual failure isolated by probe matrix:
- zz-idx-noy (no other Option binding) — PASS
- zz-idx-ybefore — PASS; zz-idx-nomatch (y only) — PASS
- zz-idx-withy (`var y: Option<U32>` + indexed match) — FAIL
- zz-idx-letbind (`let e = p.rules[0]; match e`) — FAIL — e unseeded, NOT
  indexed-specific
- **zz-idx-withx (adds unused `x: Option<Rule>` param) — PASS — DECISIVE**

Interpretation: when binding_instantiations/table carries the [Rule] track
(signature seeds table[Option]=[Rule] keep-first), mono substitution is
consistent everywhere and the body checks. When the ONLY track evidence is
the field declaration and the table seeds a DIFFERENT track ([U32] from y),
something beyond the pattern re-key still consumes the mono seed — prime
suspect: scan-side array element projection substitution for the scrutinee
expression itself (ConstructorArrayElem leaf substitution uses the body-wide
table), which the re-key does not cover. zz-idx-letbind failing separately
confirms unannotated projection-init bindings never seed binding_instantiations
(possible additional slice: seed element instantiations into let bindings
from indexed/projection inits — would fix letbind AND activate the verifier).

Next debugging step: instrument the scrutinee element type construction
(array_field_projections consumption in sai_ty or the scan's indexing type
assembly) to find where table[U32] leaks into the scrutinee/pattern
consistency. Alternatively, wider fix: per-site element instantiation keying
for indexed expressions mirroring constructor_instantiations.


## indexed-scrutinee debug — layer isolated: kernel inputs identical, mono-table seed content is the differentiator

Decisive instrumentation results:
- Both passing (zz-idx-noy, zz-idx-withx) and failing (zz-idx-withy) cases
  reach scan end; final enum_pattern_sites are structurally IDENTICAL
  (Some-variant payload len 1, None len 0 — re-keying applied in all cases).
- generic_instantiations.len() == 1 in ALL three — even zz-idx-noy! The
  record-declaration transitive seeding puts SOMETHING in the table even
  without any explicit Option binding.

Therefore the kernel receives essentially the same sites input; the gate is
either (a) the table VALUE difference ([U32] vs [Rule]) consumed by scan-side
substitution of the scrutinee element projection — primitive-vs-nominal leaf
kind mismatch is NOT erasable even by the instantiation-blind kernel — or
(b) seed-order dependent table content.

NEXT DEBUGGING STEP (cheap, decisive): print the actual table VALUE
(generic_instantiations content, not just len) in zz-idx-withy vs
zz-idx-withx vs zz-idx-noy. If withy=[U32] while noy/withx=[Rule]:
- hypothesis confirmed: scrutinee element mono-substitution at [U32]
  mismatches re-keyed pattern payload [Rule] at leaf-kind level.
- candidate fixes, cheapest first:
  1. Seed-order: transitive record-field seeding already runs pre-fixpoint;
     check whether let-annotation seeding OVERRIDES occupied entries rather
     than keep-first — if so, make it keep-first so the field track wins
     (constructor positions re-key per-site anyway, so this is sound).
  2. Proper fix: per-site keying of indexed scrutinee element instantiation
     mirroring constructor_instantiations — requires finding where the scan
     admits/substitutes indexed array element types for the kernel.


## BREAKTHROUGH — indexed-scrutinee slice COMPLETE, PR #713 open

Root cause found and fixed: the mono-table interference was NOT in the
kernel (kernel inputs were byte-identical across passing/failing cases —
kernel never consumes generic_instantiations at all). The failure was
scan-side: the payload binding seeding behind PROJECTION ADMISSION
(lib.rs ~18990) read the mono-substituted enum_pattern_sites payload, so
`r` in `Some(r)` seeded as a record ONLY when the body-wide table agreed
with the field declaration. `r.id` then failed admission and the scan
bailed — regardless of correct kernel-side pattern re-keying.

Fix (two parts, both in the PR):
1. Indexed scrutinees `match p.rules[i]` over record-field arrays
   `Array<Option<Rule>, N>` key arm patterns at the declared element type
   (indexed_pattern_instantiations, collected in the source-file scope,
   merged into pattern_instantiations).
2. The payload binding seeding prefers indexed_pattern_instantiations
   over site.payload when present.

Verification: probe ladder 34/36 correct — multi-indexed-scrutinee and
ALL zz-idx-* variants pass; cross-track soundness probes still fail;
shard 823/823 green incl. new regression tests. Remaining wrongs:
multi-call-arg (the hard remaining slice) and zz-idx-letbind (let-bound
projection scrutinee `let e = p.rules[0]; match e` — unannotated
projection-init bindings never seed binding_instantiations; separate
small slice: seed element instantiations into let bindings from indexed
inits — would also feed the verifier).

Seed-order mechanism fully confirmed with TABLE-VAL instrumentation:
table[Option] content is keep-first by seed order params -> return type
(hard gate on conflict!) -> let annotations -> transitive record fields.
zz-idx-withy had [U32] (fail), withx/noy had [Rule] (pass) — the fix
makes the outcome independent of this ordering for indexed scrutinees.

## Remaining epic scope after #713
1. multi-call-arg — per-callsite argument verification (the hard one,
   pinned design: pre-pass signature seeding, circular dependency)
2. zz-idx-letbind — projection-init let seeding (small)
3. call-output tracking + coverage softening (pinned)
4. corpus re-measure after #713 merges — access-policy-review shape is
   now: record-field ctor (#712 merged) + indexed scrutinee (#713) +
   call-arg (missing) — so full unblock still needs multi-call-arg,
   but corpus pkgs whose bodies lack cross-function Option passing may
   already flip.


## CORPUS 8/110 — access-policy-review UNBLOCKED (#712+#713 combined binary)

The dominant-shape representative package passes end-to-end with the
indexed-scrutinee slice on top of the record-field slice. Full passing
list: access-policy-review, air-quality-monitor, construction-permit-review,
free-shipping-check, greenhouse-freeze-alert, library-loan-policy,
open-source-license-review, temperature-converter. Next frontier remains
multi-call-arg for the packages whose bodies pass Option values across
function boundaries.


## BREAKTHROUGH — multi-call-arg slice COMPLETE (per-callsite verification), probe ladder 44/44

The final slice of the multi-instantiation epic is implemented and verified:

**Architecture** (differs from the original pinned plan — no pre-pass needed):
1. `signatures_covered_by_body` no longer filters — every generic signature is
   visible to every body. Soundness moved entirely scan-side (rejection is
   always sound; over-signing is contained because the scan gates acceptance).
2. `adopt_called_signature_instantiations` now also collects per-callsite
   callee instantiation maps (`body_call_signature_instantiations` inputs
   field, owner-tagged, both call sites + interface_use_queries initializer).
3. Scan-side verification (inserted before the flow verifier):
   - argument paths to tracked bindings must match the callee's per-def
     instantiation exactly (whitelisted when matching; mismatch rejects)
   - untracked path args sound only when callee agrees with the body table
   - non-path non-literal args at instantiation-bearing positions reject in
     divergent calls (nested call outputs — documented conservative gap)
   - param positions typed primitive/Str skip verification (position-aware
     via kernel signature parameters)
   - call outputs flowing into tracked bindings must match the target track;
     untracked targets verify against the body table
4. `let z = make()` call-result bindings SEED binding_instantiations from the
   per-callsite output instantiation (in seed_let_binding; annotations still
   win) — piece (a) landed. Copy propagation composes naturally.

**Verification**: probe ladder 44/44 correct — multi-call-arg, zz-callarg-*,
zz-callout-only ALL pass; cross/monoincons/cross-assign soundness probes all
correctly fail. Shard 824/824 green. One test updated
(call_return_instantiation_propagation_check): independent conflicting
call-output tracks now correctly check (was the old conservative gate);
added cross-assignment negative assertion. Corpus 8/110 unchanged — no
regression, no new adds: remaining packages need ORTHOGONAL features
(tuple match, const generics, process+borrow, `?`), not more multi-inst.

**Remaining conservative gaps** (documented, sound):
- constructor calls with payloads as call args in divergent calls reject
- nested call outputs as arguments reject in divergent calls
- method-call instantiation verification unchanged (pre-existing erasure)
- zz-callout-only passed unexpectedly — payload-free unit variant args are
  safe by construction


## Post-epic corpus frontier analysis (PR #715 merged, #716 open)

Corpus still 8/110 after the completed multi-instantiation epic — the
remaining 102 failures need ORTHOGONAL features, not more instantiation
work. Feature-presence greps are unreliable (they measure usage not
gating); per-package bisect findings:

**telemetry-frame-decoder** (smallest pure-logic pkg, 146 lines) gates:
- `Slice<Byte>` params — CONFIRMED gate: even `fn f(frame: Slice<Byte>) -> U32 { 0 }`
  fails; the signature type itself is unsupported (zz-slice-unit). BUT
  only 1 failing corpus package uses Slice — low value alone.
- also uses: test blocks, `frame.as_slice()`, range indexing `frame[0..7]`,
  assert statements — each a separate feature, package not worth flipping.

**contracts (requires/ensures)**: 6 pkgs use them, probes confirm they gate
(zz-contract FAILS). Experiment: removing the 4 signature gate sites
(lib.rs `!sig.requires.is_empty() || !sig.ensures.is_empty()` at ~8281/
11341/14497/14565) compiles clean but does NOT fix — a deeper downstream
gate exists (contract HIR expressions likely gate in body scan or sig
processing). Unfinished; changes discarded but trivially reproducible.

**quota-ledger** shapes otherwise simple (records, Option arithmetic,
if/else) — contracts plausibly the primary gate IF the downstream gate
is found.

Next frontier candidates by estimated value: unknown — needs per-package
bisect automation (harness stub: /tmp/bisect_pkg.sh incomplete).

## EPIC COMPLETE (PRs #710-#716 all merged)

The multi-instantiation epic is fully landed in main:
- #710 per-binding tracked instantiation bodies
- #711 constructor seeding at instantiation-known positions
- #712 record constructor field values verified per-site
- #713 indexed match scrutinee keying (+payload seeding re-key priority)
- #714 indexed-projection let binding seeding (+early keying walk)
- #715 per-callsite generic call verification (filter liberalization,
  scan-side post-check, copy propagation; corpus-neutral but soundness-
  preserving)
- #716 constructor payloads seeded per-callsite at call argument
  positions — merged after macOS queue delay; cumulative merged PRs: 25

Post-epic: corpus 8/110. The frontier shifted to orthogonal features —
see FRONTIER-POST-MULTIINST.md: test-item skip (PR #717), then
user-enums-in-Result (ConstructorFieldType::Enum) as the next big slice.
