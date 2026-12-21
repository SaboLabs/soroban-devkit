# `sample_token` (Source-Only Audit Fixture)

This directory is **not a buildable Cargo project** and intentionally has no
`Cargo.toml`.

`src/lib.rs` is a minimal Soroban contract source fixture used by
`scripts/smoke_examples.sh` and `sdkt audit`:

```bash
sdkt audit examples/sample_token/src/lib.rs
```

- `transfer` demonstrates a correctly guarded privileged entrypoint
  (`_from.require_auth()`).
- `admin_action` **deliberately** omits `require_auth()` so that `sdkt audit`
  produces a deterministic `AUTH-001` finding. Do not copy this pattern into
  production contracts.

If you are looking for a buildable Soroban contract or standalone Cargo
example, run `sdkt init <project>` or see `examples/fuzz_demo/` and
`examples/generated-client-usage/`.
