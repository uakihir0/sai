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
