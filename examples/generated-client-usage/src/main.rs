//! Prints the `sdkt call` commands built from the generated client.
//!
//! Run with `cargo run` inside `examples/generated-client-usage/`.
//! Nothing here touches the network: the example only constructs typed
//! arguments and renders the command a developer would run next.

use generated_client_usage::client::{contract_functions, MintCall, TransferCall};
use generated_client_usage::sdkt_call_command;

fn main() {
    // Placeholder contract ID and recipient: replace both with real values
    // before running the printed commands against a network.
    let contract_id = "<contract-id>";

    println!("Generated client functions: {:?}", contract_functions());

    let transfer = TransferCall {
        to: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string(),
    };
    println!(
        "{}",
        sdkt_call_command(contract_id, TransferCall::NAME, &transfer.args())
    );

    let mint = MintCall { amt: 100 };
    println!(
        "{}",
        sdkt_call_command(contract_id, MintCall::NAME, &mint.args())
    );
}
