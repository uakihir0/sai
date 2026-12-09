# Post-multi-instantiation corpus frontier (pinned at PR #716 open)

Corpus: 8/110. The remaining 102 failures ALL still emit the umbrella
FEATURE_NOT_IMPLEMENTED (measured), but most are multi-gated. Key
measurements and probes (probe harness fixed: correct manifest format is
`package acme:probe @ 0.1.0 / compiler ^0.1 / source "src" / targets {
wasm32-core }` — the cargo-style manifest silently fails everything;
builder: /tmp/sai-multiinst/mkprobe.sh).

## Dominant frontier: test blocks (84/102 failing pkgs!)

- Even a TRIVIAL test block fails an otherwise-passing package:
  `test "x" { assert true }` on a one-function package → FAIL. Test
  blocks are not ignored; they gate the whole package (probe testblock-
  triv FAILs, notest PASSes — wk2-* harness dirs).
- 84/102 failing packages use test blocks; 84 use assert; @cases in 1.
- Implementation pointers: `lower_test_owner` (sai_hir/src/lower.rs:3978),
  test/property owner resolution pipeline (lib.rs ~59005-59040 collects
  TopLevelOwnerKind::Test descriptors and resolves them — tests ARE
  inventoried, SymbolKind::Test exists). The umbrella is coverage-driven:
  find where the coverage gate treats test owners as unchecked. The
  correct slice is presumably type-checking test bodies like zero-param
  Unit functions through the existing body scan; assert statements inside
  need statement support — unknown whether assert already works in normal
  fn bodies (PROBE THIS FIRST).
- This is the biggest available corpus unlock — most packages are
  multi-gated but test blocks are nearly universal, so NOTHING flips
  without them.

## const-item array lengths are SPEC-INVALID — not a gap

- `Array<Bool, CELL_COUNT>` (named const ITEM in size position) fails with
  the proper diagnostic CONST_ARG_NOT_SIMPLE, and per spec D-TYPE-07 /
  §5.2.2 this is CORRECT: "A const argument can only be a literal or the
  name of a const parameter. The name of a const item is not a const
  argument" (docs/design/decisions.md:317). life-grid-lab and similar
  corpus packages use this shape — they can NEVER pass `sai check`; the
  corpus ceiling is below 110. Do not implement this. Literal sizes and
  array mutation/indexing already work (arr-lit/arr-mut/arr-pass PASS).
- HIR note: ConstArg has only Int/Char/Bool; a named const in size
  position arrives as GenericArg::Type with a path resolving to a const —
  lib.rs:33868-33900 already diagnoses it correctly.

## contracts (requires/ensures): 6 pkgs, deeper gate

- zz-contract / zz-contract-ensures FAIL; zz-nocontract PASSes.
- Experiment: removing the 4 signature admission gates
  (`!sig.requires.is_empty() || !sig.ensures.is_empty()` at lib.rs ~8281,
  11341, 14497, 14565) compiles clean but does NOT fix the probes — a
  downstream gate exists (uninvestigated). Contracts are verification
  metadata, so admission-without-verification is sound for type checking,
  but the slice is unfinished. Design question: does stage-0 typecheck
  contract expressions (old()/result bindings are contract-only syntax)?
- Note quota-ledger ALSO uses @cases (test-generation attribute) — even
  with contracts fixed it stays gated. Multi-gated packages are the norm.

## per-package first-gate scan (located diagnostics)

- quota-ledger: `@cases(500)` attribute unimplemented (located diagnostic)
  + contracts.
- mini-task-board: `use sai:process.{Stdout}` — stage 3 dependency
  feature. process/env/stdout packages are a separate large epic.
- life-grid-lab, api-rate-limit-simulator, corpus-search-ranker: NO
  located diagnostics — generic umbrella only — gates are in silent-bail
  body scanning; need bisect. Given test blocks gate trivially, they are
  the likely primary cause everywhere.

## Slice<T>: 1 pkg only — skip

- `Slice<Byte>` in a signature gates even without use (zz-slice-unit
  FAILs), but only telemetry-frame-decoder uses it corpus-wide. That
  package also needs test blocks, `frame.as_slice()`, range indexing
  `frame[0..7]` — multiple features. Not worth it.

## Recommended next-turn order

1. Merge #716 when green.
2. PROBE whether `assert` works in normal fn bodies; probe test-block
   anatomy (params? return? attributes?).
3. Implement test-block body type checking — the 84/102 unlock. Start
   from the coverage gate: find where test owners count as unchecked.
4. Expect a second wave of once-hidden gates after test blocks admit:
   assert semantics, @cases, tuple shapes in test bodies, etc.

## UPDATE: test-block gate REMOVED (PR #717, open)

Root cause chain fully diagnosed and fixed: plain `sai check` was
intended to skip test items entirely (the `--tests` split, documented
in cli.rs comments), and the mixed-items multi-file path already did —
but the single-file detectors (single-function/const-set/inherent-
method) disqualified any file containing a test, AND the non-mixed
coverage gates counted test owners against their whitelists/cross-
checks. Fix completes the split consistently. Verified:
- single-file fn+test, empty test, test with type error inside: all PASS
- test-ONLY package still gates (soundness — no silent pass)
- corpus unchanged at 8/110: no package was single-gated by tests —
  BUT this was a necessary universal unblock; 84/102 failing packages
  carry test blocks, so nothing carrying them could ever flip before.

## Post-test frontier data points

Closest-to-flipping packages (tests but no for/process/@cases/effects):
- drinking-water-incident-coordinator — uses `while` loops (unsupported)
- home-energy-bill-auditor — unexamined
- telemetry-frame-decoder — Slice + as_slice + range indexing

`while` loops appear in 52/102 failing packages — likely the next
dominant gate after tests. `for` loops appear in 97/102 but array
for-loops already check (see test array_field_projection_iteration_
checks) — presence is not gating; needs per-package bisect.

## BREAKTHROUGH DIAGNOSIS: user-defined enums as Result's E parameter (next highest-value slice)

Probe matrix (wk2-* harness, all confirmed):
- `Result<U32, Err>` in signatures/passthrough: PASS — type level fine
- `Err(Err.Bad)` construction at tail, no control flow: **FAIL**
- `match x { Ok(v) => v, Err(_) => 0 }` on `Result<U32, Err>` param: **FAIL** (all forms: wildcard, binding, variant pattern)
- `match` on `Result<U32, U32>`: PASS — primitive E fine
- `Err(Rec(v:1))` record payload in Err: PASS — records fine
- `Ok(Err.Bad)` enum payload in Ok (index 0): PASS — index 0 fine
- `Some(Err.Bad)` in Option: PASS
- `fn f() -> Err { Err.Bad }` bare enum return: PASS
- while loops / for loops over arrays / or-chains / const-in-body / Str fields / enum-in-record / rec-array-from-fncalls: ALL PASS already — static presence greps are NOT predictive of gating!

Precise boundary: **user-defined ENUM types in the Err/E position (parameter index 1) of core Result gate both construction and matching**. This is idiomatic error handling — at least 15 corpus packages (regex-visible only for *Error/*Err names; real count higher): bounded-bytecode-verifier, bounded-expression-evaluator, cluster-capacity-planner, corpus-search-ranker, home-energy-bill-auditor, life-grid-lab, marsh-survey-review, ...
Implementation pointer: the epic's constructor machinery re-keys core payloads by fixed positions — Some/Ok index 0, Err index 1. Since index-0 enum payloads pass and index-1 fails even for MATCH (not just constructor seeding), suspect a deeper issue in how Result's E parameter instantiation composes with user-defined enum nominals — possibly the enum's own admission when it appears only through a Result instantiation, or core-nominal special-casing that whitelists primitive/record E types. Start from match-userresult FAIL since it has no constructor seeding involvement.

unit types in generics (`Result<(), E>`) are NOT a gate (result-unit probes pass); early returns are NOT a gate per se.

## ROOT CAUSE PINNED: ConstructorFieldType has no Enum variant

`sai_ty::typeck::body::ConstructorFieldType` (body.rs:216) is
`Primitive | Str | Record(DefId) | Unit | Array` — NO Enum variant.
The core-enum payload substitution (lib.rs:16827 `substitute_core_param_leaf`)
maps `InstantiationLeaf::Nominal(def)` to `ConstructorFieldType::Record(*def)`
UNCONDITIONALLY — a user-defined enum in Err's E position is typed as a
record, so neither construction nor matching can type the payload.
Consistent with every probe: records pass (Record is correct), enums
fail, index-0-enum-in-Ok passes?? — hmm, NOTE: Ok(Err.Bad) PASSED, which
seems inconsistent with the same wrong typing — worth checking whether
the index-0 path has a different admission (maybe bare-variant payloads
check by coincidence through the mono path, or match admission differs).
Implementation shape: add `Enum(DefId)` to ConstructorFieldType +
discriminate enum vs record defs at substitution (driver knows enum
defs) + kernel payload typing for enum constructor fields + match
pattern admission. Medium slice. Verify against probes: tail-nested-ctor,
match-userresult*, early-ret-err*.

## CI state at pin time

- PR #716 (constructor per-callsite seeding): ubuntu+windows green,
  macOS queued >1h — merge when green.
- PR #717 (test-item skip): CI started. Local shard 827/827 green.

## Refinement probes (same session)

- `match` on `Option<ErrEnum>` (enum in T position): PASS — matching works
- `Err(e)` where e is a pre-bound enum VARIABLE (no constructor literal):
  FAIL — the gate is not literal-constructor-specific
- So: identical `Nominal→Record` substitution mistyping exists for both
  Some/Ok (index 0) and Err (index 1), yet ONLY the E position fails —
  in every use form (construct-literal, construct-variable, match wild,
  match binding). Either the kernel's Record-typed payload handling
  accidentally covers enum unit variants in the index-0 paths, or an
  additional E/Err-specific gate exists downstream. The implementer
  should not assume ConstructorFieldType::Enum alone fixes it — trace
  why `match x { Err(_) => ... }` gates even though the pattern binds
  nothing.

## CORRECTION on scope (supersedes E-position theory)

- `match` on `Result<ErrEnum, U32>` (enum in T position): FAIL — NOT
  E-position-specific
- `match` on `Result<U32, RecRecord>` (record in E): PASS
- `match` on `Option<ErrEnum>`: PASS (confirmed) — Result-specific, not
  core-generic-wide
- Yet `Ok(Err.Bad)` construction passes while `Err(Err.Bad)` and `Err(e)`
  fail — construction and matching gate differently.

Revised boundary: matching ANY `Result` with a user-defined enum in
EITHER parameter position gates; constructing the enum-carrying variant
gates (Err with enum payload) but `Ok` with enum payload does not;
Option is unaffected everywhere. The interaction is plural — implementer
must trace match scrutinee admission for Result instantiations carrying
user enum nominals AND the constructor admission asymmetry. The
ConstructorFieldType-no-Enum finding likely explains construction;
match admission is a separate site to find (start from the scrutinee
type admission path — primitive-E matches pass, so something whitelists
E/T leaf kinds).


## CRITICAL CORRECTION — the user-enum-in-Result frontier DOES NOT EXIST

The probe enum was named `Err` — colliding with the core Result variant
constructor `Err` in pattern/expression resolution. With a non-colliding
name (`BillError`), EVERYTHING passes: construction (`Err(BillError.Bad)`),
matching with wildcard or binding, both parameter positions. User enums
in Result already work — the pinned "frontier" was a probe artifact.
ConstructorFieldType-no-Enum is NOT a defect.

The real (minor) defect the probes did expose: declaring an enum named
`Err` breaks core Result pattern matching — a name-collision resolution
issue. Corpus relevance is probably zero (no sane package names an enum
`Err`); do not prioritize. home-energy-bill-auditor's actual gate is
still unknown — needs genuine bisecting.
