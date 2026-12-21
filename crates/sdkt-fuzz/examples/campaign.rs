//! Offline example of running a deterministic fuzz campaign against a
//! compiled Soroban contract using `sdkt-fuzz`.
//!
//! Run with:
//! ```bash
//! cargo run -p sdkt-fuzz --example campaign
//! ```

use std::collections::BTreeMap;

use sdkt_fuzz::{run_campaign, CampaignInput};

const US_NEW: &[u8] = include_bytes!("../../sdkt-cli/tests/fixtures/us_new.wasm");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = CampaignInput::new(US_NEW, [42u8; 32])?;
    input.cases = 4;

    let result = run_campaign(&input, &BTreeMap::new())?;
    println!(
        "Campaign finished: executed={}, passed={}, expected_errors={}, findings={}, skipped={}",
        result.executed,
        result.passed.len(),
        result.expected_errors.len(),
        result.findings.len(),
        result.skipped_functions.len()
    );

    Ok(())
}
