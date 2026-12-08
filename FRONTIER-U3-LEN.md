# u3 frontier: array-len on field-projection receiver in let-initializer position

## Isolated matrix (probes on post-#693 binary)

| probe | shape | result |
|---|---|---|
| direct comparison | `p.count > p.items.len()` as tail/if-cond | PASS |
| param receiver let | `let n = xs.len(); count > n` (xs: Array param) | PASS |
| projection receiver let | `let n = p.items.len()` — EVEN UNUSED | FAIL |
| `let n = p.items.len(); n` return | FAIL |
| `let n = p.items.len(); if n > 0` | FAIL |

Conclusion: the let-initializer itself gates. Comparison-position len-of-projection
works (PR #692 added receiver typing in `type_method_receiver` kernel-side +
comparison-operand admission scan-side), but the initializer path never got the
same treatment.

## Facts

- scan admission `primitive_value_expression_shape_is_supported` Call arm
  (driver ~+193 within the fn) admits method calls rooted at a preceding-binding
  path — should already cover `p.items.len()` (root `p` is a param). So the
  gate is likely in scan-side TYPE SYNTHESIS of the initializer or kernel-side
  initializer checking, not shape admission.
- kernel `type_method_receiver` (body.rs:13615) DOES handle Field receivers
  through `array_field_projections` — returns interned Composite::Array.
  So the kernel can type the receiver when reached.
- Suspect: scan-side primitive_types synthesis for initializers never types
  `p.items.len()` as USize, OR the kernel's let-initializer checking does not
  route method calls through the same len dispatch the comparison walk uses.
- Next step: instrument whether the kernel's method-call checking is reached
  for the initializer, or read how array-len comparison operands synthesize
  types (is_supported_direct_call_comparison_operands_shape region) and mirror
  whatever the initializer path is missing.

## access-policy-review status

Still blocked by the multi-instantiation architectural limitation
(FRONTIER-INSTANTIATION.md) — decide() needs Option<Rule> + Option<U32> in one
body. That epic is the dominant corpus blocker.
