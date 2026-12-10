# Tuple-scrutinee match leaf patterns — epic status (updated post-#721)

## DONE — PR #721 (open, stacked on #720)

- Literal leaves `(0, b)` in tuple patterns: kernel+scan+refutability, merged
  shape `(0,0)=>0, (x,y)=>x+y` passes; missing catch-all correctly rejects.
- Inline tuple scrutinees `match (a, b)`: kernel synthesizes composite type
  element-wise like unannotated let initializer; scan admits element-wise.
  BOTH check_match_stmt and check_match_tail needed separate dispatch cases
  (tail-position matches do NOT go through check_match_stmt!)

## DONE additionally this turn — constructor leaves (PR #721, 3rd commit)

- Unit ctor leaves `(Room.Workshop, Action.Look)` implemented end to end:
  scan registration descends into tuple arm patterns collecting ctor leaves
  (iterative stack walk at lib.rs ~18760), leaf admission accepts unit ctors
  in match context via admit_literals flag (shared with let-gating), kernel
  bind_tuple_pattern validates site.def==nominal element + empty payload.
- CORPUS IDIOM VERIFIED: match (s.room, action) with field-projection
  element + ctor leaves passes (tm-corpus-shape probe).
- Shard 833/833. Regression: tuple_match_constructor_leaf_patterns_check.
- REMAINING in epic: payload-carrying ctor leaves `(Action.Move(x), _)`,
  literal-inference corner (element types as LiteralVariable), qualified
  3-segment ctor paths in leaves (only plain 2-segment scan extended).

 `(Room.Workshop, Action.Look)`

- The actual corpus idiom in all 9 packages. Probe tm-inline-enum FAILs.
- Kernel: bind_tuple_pattern handles Lit/Wild/Binding/Tuple/Slice only —
  no PatKind::Ctor leaf case. Element types would be LocalType::Nominal.
  Enum machinery (check_enum_match_arms, validate/install ctor patterns)
  exists at arm level but is elaborate; leaf-level reuse is the work.
- Scan: tuple_pattern_leaf_bindings_mode rejects Ctor leaves (falls to `_`).
  enum_pattern_sites keyed by hir_id is the admission key. Note the mode fn
  takes no `inputs` — signature extension needed.
- Refutability: ctor leaf => refutable arm => catch-all still required
  (consistent with literal leaves; NO cross-product exhaustiveness analysis
  in stage-0 scope).
- UNSOLVED SUB-BINDING question: payload-carrying ctor leaves like
  `(Action.Move(x), _)` — payload binding install leaf-wise. Recommend
  unit-only first slice.

## Known gap (pinned, not blocking corpus): literal-inference corner

let-bound literal elements + literal leaves fail: `let a = 1; match (a, b)
{ (0, 0) => .. }` FAILS while param-element equivalent passes. Suspected:
element type is a literal-inference type (LiteralVariable) and
bind_tuple_pattern's Lit case requires LocalType::Concrete. tm-lit-scrut /
tm-bind-elem probes document. Corpus elements are enum/field typed — low
priority.

## Verification facts

- tuple param type syntax `(U32, U32)` is valid in signatures.
- Probe harness: single .sai files in /tmp/sai-multiinst with `// want PASS`
  first line (NOT ## — # is not a comment char!). Statements are newline-
  terminated (no semicolons). Types capitalized: U32 not u32.
- Shard post-#721: 832/832.
