# Multi-file derive gate — evidence collected (2026-12-08)

## Confirmed facts
- `@derive(Copy, Clone, PartialEq, Eq)` on enum: PASS single-file, FAIL multi-file (any file, even unused, even bare @derive... note: bare @derive is genuinely invalid - INVALID_ATTRIBUTE_ARGUMENT)
- derive on RECORD cross-file: PASS (x3 probe)
- foreign scan fix (PR #691) makes scan process derived enums (FSCAN-ENUM verified) but package still fails
- json diagnostics show ONLY the generic banner - pure admission gate, no semantic error
- `attribute_carrying_type_owner_stays_gated` test: attribute-carrying TYPE owners are intentionally gated in owner resolution. derive is special-cased somewhere for single-file but the exception doesn't cover the multi-file/foreign owner path

## Next step
Find where type owner resolution admits plain-derive attributes for local types, and extend the same exception to the foreign/cross-file owner path. Search: path_resolution / type owner gates in sai_driver near line 12035-12101 (attrs rejection sites for records/impls) — the enum equivalent and the cross-file owner validation.

## Probe harness notes
- `sai check` writes "check finished" to STDERR — use 2>&1 in harnesses
- `--format json` reveals real diagnostics hidden behind the banner
- probes need sai.package manifest to match corpus shape; single-file no-manifest behaves differently
