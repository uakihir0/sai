# Equality/indexing probe matrix (post-#702 binary)

## Works
- Plain non-generic enum equality incl. unit variants (`x == Q.Valid`) — #701
- Range iteration `for i in 0..n` and range bindings as indexes when the
  bound is USize-typed (`0..n` where n: USize, `0..xs.len()`)
- Variable indexing `xs[i]` with i: USize (param or local); arith expr indexes
- Module-qualified calls `util.double(x)` cross-file
- Indexed call args `takes(xs[0])` primitive+nominal — PR #702

## Gaps (confirmed probes)
- **Generic Option equality is entirely unseeded**: `x == y` for
  `x, y: Option<U32>` FAILS even for simple copy locals; `x == Option.None`,
  `x == Some(3)`, `x == Option.Some(3)` all FAIL. Non-generic control passes.
  Root cause: PartialEq evidence is a bare DefId set with no instantiation
  dimension — conditional evidence (T: PartialEq) is unrepresentable.
  PART OF THE INSTANTIATION EPIC, not a cheap fix. A pragmatic slice could
  seed evidence when the body's unique instantiation is all-primitive/Str.
- U32-typed index (`xs[i]` with i: U32) gates — CORRECT behavior, indexes
  are USize. Not a bug.

## borrow epic probe
- `borrow mut U32` and even immutable `borrow U32` params both FAIL —
  references entirely unimplemented. Deref `*x` untested but presumably same.
  The sai:process epic (25 pkgs) is gated behind this too: Stdout use is
  `borrow mut Stdout` everywhere. The two epics are coupled.

## Corpus note
- university-enrollment-planner: the ONLY non-generic error is the cascade;
  its blocker is inside the body slice — `decision.section_id == Some(id)`
  (Option equality) is one confirmed instance, likely not the only one.
