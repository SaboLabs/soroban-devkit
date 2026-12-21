//! Offline example of inspecting and diffing Soroban contract WASM binaries
//! using `sdkt-wasm`.
//!
//! Run with:
//! ```bash
//! cargo run -p sdkt-wasm --example inspect_and_diff
//! ```

use sdkt_wasm::{diff_wasm, parse_contract_spec, parse_metadata, UpgradeVerdict};

const US_OLD: &[u8] = include_bytes!("../../sdkt-cli/tests/fixtures/us_old.wasm");
const US_NEW: &[u8] = include_bytes!("../../sdkt-cli/tests/fixtures/us_new.wasm");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let meta = parse_metadata(US_NEW)?;
    println!(
        "us_new.wasm: {} bytes, sha256={}, custom_sections={:?}",
        meta.size_bytes, meta.hash, meta.custom_sections
    );

    let spec = parse_contract_spec(US_NEW)?;
    let fn_names: Vec<&str> = spec.functions.iter().map(|f| f.name.as_str()).collect();
    println!("Contract spec functions: {:?}", fn_names);

    let diff = diff_wasm(US_OLD, US_NEW)?;
    let verdict = UpgradeVerdict::from_diff(&diff);
    println!(
        "Upgrade us_old -> us_new compatible={} (breaking={}, non_breaking={})",
        verdict.compatible,
        verdict.breaking_changes.len(),
        verdict.non_breaking_changes.len()
    );

    Ok(())
}
