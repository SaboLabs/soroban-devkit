//! Verifies the checked-in generated client (`client.rs`, produced by
//! `sdkt generate client` from `crates/sdkt-cli/tests/fixtures/us_old.wasm`)
//! builds the exact `TYPE:VALUE` arguments `sdkt call` expects.
//!
//! If `client.rs` is stale or hand-edited, these assertions fail; the fix
//! is to regenerate it (see `../README.md`), never to edit it by hand.

use generated_client_usage::client::{contract_functions, MintCall, TransferCall};
use generated_client_usage::sdkt_call_command;

#[test]
fn contract_functions_lists_the_fixture_functions() {
    assert_eq!(contract_functions(), ["transfer", "mint"]);
}

#[test]
fn transfer_call_builds_exact_args() {
    let call = TransferCall {
        to: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string(),
    };

    assert_eq!(TransferCall::NAME, "transfer");
    assert_eq!(
        call.args(),
        ["address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"]
    );
}

#[test]
fn mint_call_builds_exact_args() {
    let call = MintCall { amt: 100 };

    assert_eq!(MintCall::NAME, "mint");
    assert_eq!(call.args(), ["u32:100"]);
}

#[test]
fn generated_calls_render_exact_sdkt_call_invocations() {
    let transfer = TransferCall {
        to: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string(),
    };
    assert_eq!(
        sdkt_call_command("<contract-id>", TransferCall::NAME, &transfer.args()),
        "sdkt call <contract-id> transfer \
         --args address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"
    );

    let mint = MintCall { amt: 100 };
    assert_eq!(
        sdkt_call_command("<contract-id>", MintCall::NAME, &mint.args()),
        "sdkt call <contract-id> mint --args u32:100"
    );
}
