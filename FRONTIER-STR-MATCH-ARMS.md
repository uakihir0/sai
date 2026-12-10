# Str assignments inside match arm blocks — corpus-critical frontier

## Discovery (post-#721 probes, all confirmed)

- `str-varassign` PASS — `var text: Str = ""; text = "up"` outside matches works
- `str-inmatch` FAIL — same assignment inside a PLAIN SCALAR match arm block gates
- `tm-block-arm` PASS — U32 assignments inside tuple-match arm blocks work fine
- Conclusion: Str-typed assignments inside match arm bodies are gated,
  independent of the tuple work — a scan admission gap in the arm-body walk
  (primitive_if_branch_tail_shape_is_supported or the Str-family seeding
  across arm boundaries; `var text` outer scope mutation from inside arm
  blocks may not seed the Str family through the match scan).

## Why critical

The state-machine corpus idiom assigns text in every arm:
```sai
match (updated.room, action) {
    (Room.Workshop, Action.Look) => {
        text = "A brass key rests beside..."
    }
    ...
}
```
clockwork-escape-room and likely most of the 9 tuple-match packages need
this. Probe str-inmatch is the minimal repro.

## Investigation starting points

- scan: primitive_match_tail_shape_is_supported arm-body admission uses
  primitive_if_branch_tail_shape_is_supported — check how Str assignments
  to OUTER-scope vars admit inside branch bodies, and compare with the
  working if/else version (test `if c { text = "a" } else { text = "b" }`
  first — if that PASSes, mirror whatever if-branch admission does).
- str_admissions.locals seeding at lib.rs:22120 area.

## Verification

probes in /tmp/sai-multiinst: str-inmatch (want PASS, currently FAIL),
str-varassign, tm-block-arm (both PASS already). Binary note: the committed
binary post-#721 lacks SAI_DEBUG_OWNERS instrumentation (removed from PR);
patch saved at /tmp/owner-instrumentation.patch — apply locally when needed.

## CRITICAL UPDATE — not match-specific at all

`str-inif` FAIL: the same Str assignment inside if/else branches gates too!
`var text: Str = ""` + conditional assignment in ANY branch body is gated,
while U32 mutation inside branches works (tm-block-arm PASS) and
unconditional Str assignment works (str-varassign PASS). This is a general
Str-family x branch-body admission gap — conditional text selection is
ubiquitous in corpus packages, likely a LARGER frontier than tuple match.
Priority: highest. Investigate str_admissions seeding across branch
boundaries (lib.rs:22120) and how primitive_if_branch_tail admission
treats assignments to outer Str vars.
