# Generated client usage example

This example shows the full loop for a client produced by
`sdkt generate client`: generate the client from a contract's spec, include
it in a crate, construct a typed call, and turn it into the
`sdkt call <contract-id> <function> --args TYPE:VALUE ...` command that
invokes the contract. Nothing here needs network access, an RPC endpoint,
or a deployed contract — the generated client is plain, dependency-free
Rust, and the `sdkt call` step is printed, not executed.

The contract used is the existing repository fixture
`crates/sdkt-cli/tests/fixtures/us_old.wasm`, which exposes two functions:
`transfer(to: address)` and `mint(amt: u32)`. All commands below run from
the repository root of a clean checkout.

## 1. Generate the client

```bash
cargo build --bin sdkt
./target/debug/sdkt generate client \
  crates/sdkt-cli/tests/fixtures/us_old.wasm \
  -o examples/generated-client-usage/client.rs
```

For each supported function the generator emits a `*Call` struct with typed
fields, a `NAME` constant, an `.args()` method that encodes the call as
`TYPE:VALUE` argument strings, and a `<Fn>Output` return-type alias. It
also emits `contract_functions()`, listing every generated function name in
spec order. The output is deterministic: the same WASM always produces the
same bytes.

`client.rs` in this directory is that output, checked in unmodified. Never
edit it by hand — regenerate it (step 5) so it stays byte-identical to a
fresh generation.

## 2. Include the generated client in a crate

This directory is a standalone crate (deliberately not a workspace member,
so `cargo test --workspace` is unaffected). `src/lib.rs` includes the
generated file as a module instead of copying it:

```rust
#[rustfmt::skip]
#[path = "../client.rs"]
pub mod client;
```

`#[rustfmt::skip]` keeps `cargo fmt` from reformatting the generated file,
which would break the byte-identical guarantee from step 1.

## 3. Build a call and render the invocation

`src/main.rs` constructs the generated call structs with typed values —
no hand-written `TYPE:VALUE` strings — and prints the resulting commands:

```rust
let transfer = TransferCall {
    to: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string(),
};
println!(
    "{}",
    sdkt_call_command("<contract-id>", TransferCall::NAME, &transfer.args())
);

let mint = MintCall { amt: 100 };
println!(
    "{}",
    sdkt_call_command("<contract-id>", MintCall::NAME, &mint.args())
);
```

`TransferCall::args()` returns
`["address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"]` and
`MintCall::args()` returns `["u32:100"]`. Each string becomes one
`--args` value on the CLI (the flag is repeatable), so the printed output
is:

```text
Generated client functions: ["transfer", "mint"]
sdkt call <contract-id> transfer --args address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF
sdkt call <contract-id> mint --args u32:100
```

Run it:

```bash
cargo run --manifest-path examples/generated-client-usage/Cargo.toml
```

## 4. Invoke the contract

Replace `<contract-id>` with a deployed contract's ID (`C...`) and the
placeholder recipient with a real account address, then run the printed
command, adding the network flags your deployment needs, for example:

```bash
sdkt call <contract-id> transfer \
  --args address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF \
  --network-profile testnet
```

`sdkt call` is the read-only invocation path (simulation, no signing or
submission); the same generated arguments work with `sdkt invoke` for a
signed, submitted transaction.

## 5. Regenerate and verify `client.rs`

Whenever the fixture (or the generator) changes, regenerate `client.rs`
with the command from step 1 and commit the result. To verify the
checked-in file is still byte-identical to a fresh generation:

```bash
./target/debug/sdkt generate client \
  crates/sdkt-cli/tests/fixtures/us_old.wasm \
  -o /tmp/client.rs
diff examples/generated-client-usage/client.rs /tmp/client.rs
```

The `diff` must print nothing (exit code 0).

## Tests

```bash
cargo test --manifest-path examples/generated-client-usage/Cargo.toml
```

The tests construct `TransferCall` and `MintCall`, assert the exact
`.args()` strings, the `NAME` constants, and `contract_functions()`, and
assert the exact rendered `sdkt call` invocations. They run offline and
fail if `client.rs` is stale or hand-edited.
