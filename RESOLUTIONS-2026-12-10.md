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
