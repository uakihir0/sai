# Test-block epic — THE dominant corpus blocker (89/110 packages)

## Quantified impact (this session)

- 89/110 corpus packages contain `test "..." { }` blocks
- 69/73 of the "clean" packages (no borrow-mut/process/f-string) have them
- Even a bare `test "simple" { let x = f() }` in an otherwise-passing package
  fails the WHOLE check with the generic FEATURE_NOT_IMPLEMENTED
- `assert` INSIDE functions already works — only the test item itself gates

## Pipeline facts (verified this session)

- Parsing: `test` is a contextual keyword; `TestDecl` AST exists (sai_syntax/ast.rs:630)
- Item tree: `ItemTreeKind::Test` exists (sai_resolve/package_scopes.rs:5191)
- HIR: `ItemKind::Test { name }` — carries ONLY the name, no sig
- **Lowering: `lower_test_owner` EXISTS (sai_hir/lower.rs:3978) — test bodies ARE
  lowered as owner bodies**
- The stage-0 walk just never enumerates test owners for body checking

## Implementation sketch

A test block is semantically a zero-parameter unit-returning function for
typechecking purposes. Entry points:

1. Find where top-level function owners get enumerated for checking (the callers
   of `check_function_body_shape_dispatch` — driver ~8636) and add test owners
2. `FnSig` synthesis problem: tests have no HIR sig. Options: (a) synthesize an
   empty-params/unit-ret sig in the arena at the dispatch site, (b) special-case
   a sig-less entry path into `check_function_body_primitive_local_block` with
   `sig.params` empty and no return type — inspect what the body walk actually
   reads from sig before choosing
3. Candidate layer (sai_cli): the mixed-items/primitive candidates must admit
   test items instead of rejecting the whole owner set — this is likely where
   the early gate fires (even empty tests fail before any body checking)
4. Assertions inside test bodies should already work (assert-in-fn passes)
5. Test-only semantics (harness generation, test running) is OUT of scope for
   `sai check` — only typecheck admission matters

## Order of operations for the corpus after this lands

1. test blocks (this epic) — unblocks body checking of 69 clean packages
2. multi-instantiation (EPIC-MULTI-INSTANTIATION.md, synthetic-def interning) —
   the next blocker most of those packages will hit
3. borrow-mut (33), process (25), f-string (32) — separate slices
