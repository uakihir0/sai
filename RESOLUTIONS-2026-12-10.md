# Resolutions landed in PR #721 (2026-12-10) + next frontier data

## Resolved this round — all in `devin/tuple-match-literals` (PR #721)

1. **FRONTIER-TUPLE-MATCH** — fully resolved in three slices:
   - literal leaves `(0, b)` / `(0, 0)` in tuple patterns (scan admission +
     kernel leaf-wise checking, refutability correct)
   - inline tuple scrutinees `match (a, b)` (both `check_match_stmt` and
     `check_match_tail` — the parallel-path trap: keep them in sync)
   - unit constructor leaves `(Room.Workshop, Action.Look)` — corpus idiom
     end-to-end PASS. Payload constructor leaves in tuples NOT supported.

2. **FRONTIER-STR-MATCH-ARMS** — resolved: `str_stmt_block_unit` never
   implemented Assign; branch-block assignments to outer `var text: Str`
   now walk exactly like top-level ones (if/else AND match arms, since the
   match-arm walk funnels through the same block validation).

3. **Enum-typed record-field assignment** — `updated.room = R.B` gated
   because kernel `assign_place` only consulted primitive projections for
   Field places; now falls back to `nominal_field_projections` and the
   right side checks through `check_nominal_tail_expr`.

4. **Constructor leaves in composite call arguments** —
   `count([Action.Look, Action.Wait])` and `count([P(n: 1), P(n: 2)])`:
   scan admission `composite_call_argument_element_shape_is_supported`
   only knew scalar literals and binding paths; now mirrors keyed
   enum_unit_variant_sites / record_constructor_sites. Kernel was already
   ready (annotated-initializer path proved it).

## Corpus measurement after all of the above

**9/110** (was 8/110) — clockwork-escape-room flipped. The other 8
state-machine packages still fail — each multi-file, multi-gate.

## Negative knowledge confirmed this round (do NOT re-probe)

- Enum equality `==` WORKS with `@derive(PartialEq)` — bare enums without
  the derive correctly reject. Corpus enums all derive it.
- Payload constructors in expression position WORK for user enums
  (`E.Val(5)` constructor + match round-trips).
- `.len()` returns USize not U32 (re-confirmed; probe artifacts bit twice).
- `count(xs)` with a bound enum array variable passes — only the INLINE
  literal-in-argument position was gated (now fixed).

## Open frontier queue (ordered by suspected corpus frequency)

1. **`Option` core-enum expressions**: `Some(1001)` in expression position
   FAILED in a minimal probe while user-enum payload ctors pass — the
   synthesized core Option has dedicated machinery (`core_option_def` in
   kernel inputs); expression-position keying may be missing. Drinking-water
   and most multi-file packages use `Option<T>` fields + `Some(...)` in
   fixtures. Investigate scan keying for bare `Some`/`None` paths first.
2. **Unannotated array-literal inference** (`let xs = [Enum.A, Enum.B]`
   with no annotation) still gates — low priority: corpus usually passes
   literals directly as arguments (now works) or annotates.
3. Multi-file module resolution gates — untriaged; the 8 remaining
   state-machine packages need per-package owner-map bisect (owner
   instrumentation patch at /tmp/owner-instrumentation.patch, scan at
   /tmp/ownerscan.sh — re-apply, rebuild, scan, REVERT before committing).

## Round 2 resolutions (also PR #721)

5. **Option/core-enum equality** — `x == Some(1001)`, `m.v == Some(1001)`:
   kernel nominal-equality machinery existed but `partial_eq_nominals`
   evidence is only seeded from witnessable derivations; core enums carry
   no source derive. Spec 16.5.5 derives their comparison traits outright —
   evidence now seeds directly from resolved `Option`/`Result`/`Ordering`
   defs in record_type_defs. CAREFUL: probe `enum-eq` without `@derive`
   fails BY DESIGN — user enums need the derive.
6. **Direct-call leaves in composite call arguments** —
   `count([make(1), make(2)])` now admits calls keyed in
   direct_call_signatures (recursing into args). NOTE: the secondary leaf
   mirror `is_supported_direct_call_leaf_argument_shape` passes None for
   the signatures (lacks the param) — extending it is future work if a
   corpus shape needs it.
7. **Payload constructor leaves in tuple patterns** —
   `(Some(a), Some(b)) => a + b` for BOTH core Option and user enums,
   any tuple arity (4-wide verified). Scan site collection was already
   generic; admission + kernel binder were the gap. Kernel reuses
   `pattern_payload_leaf` — instantiation of core Option payload types
   works through the existing table.

## Confirmed negative knowledge round 2

- match scrutinee `xs[i].state` (index-then-field) WORKS.
- match arm body `None => return X` (early return in arm) WORKS.
- exhaustive enum match without `_` WORKS.
- bare `None` in tail position WORKS; `x == Option.None` (qualified) WORKS.

## NEXT SLICE (pinned precisely): bare `None` in comparison operands

`x == None` / `x != None` FAIL with umbrella-only output while the
qualified spelling passes. Used in real logic: drinking-water quality.sai
`rejection_reason(...) == None`. Since qualified passes, kernel equality
machinery handles None fine — the gap is bare-None keying/admission in
comparison operand position. Bare-prelude-variant resolution logic exists
scan-side at lib.rs ~18866 (`bare_prelude_variant` for patterns);
expression-position keying/comparison-operand admission needs the
parallel treatment. Kernel `check_operand_local_type` (body.rs:16583)
falls back to `check_initializer_value(expr, None)` — verify whether the
keyed unit-variant typing at body.rs:8107 is reachable through it.

## Remaining drinking-water gates after payload-tuple slice

Package still fails post-slice. quality.sai needs bare-`None`-equality
(above). Unverified: detection.sai, fixtures*.sai shapes — next bisect
target after the None slice. File-level bisect script: /tmp/fnbisect.py
(weak: only detects single-function gates).

## Round 3 probe results (unfixed — next queue)

### SLICE CANDIDATE: match arms returning a DIFFERENT Option instantiation

Probe matrix (all minimal, verified):
- `match x { Some(v) => Some(v), None => None }` with x/out BOTH
  Option<U32> — PASS
- same shape but x: Option<M> in, Option<U32> out — FAIL (even with
  annotated `let out: Option<U32> = match ...`)
- `Some(m.n)` constructor with projection arg OUTSIDE match — PASS
- record payload projection `value.n` inside arms — PASS
- two different Option instantiations in simple positions — PASS

Hypothesis: constructor expressions in match ARM TAILS key their payload
through the body-wide/scrutinee instantiation instead of the expected
arm result type. This is THE drinking-water shape (detection.sai lines
116-121: `match sensor { Some(value) => Some(value.id), None => None }`
mapping Option<Measurement> to Option<U32>). Fix direction: expected-type
propagation into match arm tail constructor checking — kernel
constructor_instantiations machinery (driver lib.rs:21378-21460)
currently re-keys only in "instantiation-known positions (annotated
initializers today)" — match arm tails with a known expected type are
exactly such a position.

### Other probe results

- `var x: Option<M> = None; x = Some(m)` — PASS (mutable Option assignment)
- array literal of direct-call results in tail position — PASS
- bare `None` equality still the top confirmed gate for quality.sai

### Remaining drinking-water gate inventory (exhaustive shapes probed)

1. bare-`None` comparison (quality.sai:79) — pinned slice, scan-side
2. cross-instantiation match arm constructors (detection.sai:116-121) —
   pinned above
3. fixtures*.sai unexamined — possibly record literals with Option fields,
   which pass per `some-field` probe. If those two slices land and the
   package still fails, bisect fixture files next.
