use assert_cmd::Command;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use tempfile::tempdir;

fn sdkt() -> Command {
    Command::cargo_bin("sdkt").unwrap()
}

const CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

#[test]
fn abi_diff_labels_keys_without_changing_counts() {
    use stellar_xdr::{
        Limits, ScSpecEntry, ScSpecTypeDef, ScSpecUdtUnionCaseTupleV0, ScSpecUdtUnionCaseV0,
        ScSpecUdtUnionV0, ScVal, WriteXdr,
    };

    let dir = tempdir().unwrap();
    let wasm_path = dir.path().join("abi.wasm");
    let union = ScSpecEntry::UdtUnionV0(ScSpecUdtUnionV0 {
        doc: "".try_into().unwrap(),
        lib: "test".try_into().unwrap(),
        name: "DataKey".try_into().unwrap(),
        cases: vec![ScSpecUdtUnionCaseV0::TupleV0(ScSpecUdtUnionCaseTupleV0 {
            doc: "".try_into().unwrap(),
            name: "Balance".try_into().unwrap(),
            type_: vec![ScSpecTypeDef::U32].try_into().unwrap(),
        })]
        .try_into()
        .unwrap(),
    });
    let mut section = vec!["contractspecv0".len() as u8];
    section.extend_from_slice(b"contractspecv0");
    section.extend_from_slice(&union.to_xdr(Limits::none()).unwrap());
    let mut wasm = vec![0, 97, 115, 109, 1, 0, 0, 0, 0];
    wasm.push(section.len() as u8);
    wasm.extend_from_slice(&section);
    fs::write(&wasm_path, wasm).unwrap();

    let arg = sdkt_xdr::scval_to_base64(&ScVal::U32(7)).unwrap();
    let key = sdkt_xdr::build_map_key("Balance", &[arg]).unwrap();
    let raw = sdkt_xdr::encode_ledger_key(&sdkt_xdr::LedgerKeyParams::ContractDataEntry {
        contract: CONTRACT.to_string(),
        key,
        durability: stellar_xdr::ContractDataDurability::Persistent,
    })
    .unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");
    create_snapshot_file(&old_path, CONTRACT, &[(&raw, 50_000)]);
    create_snapshot_file(&new_path, CONTRACT, &[(&raw, 3_000)]);

    let run = |with_abi: bool| {
        let mut cmd = sdkt();
        cmd.args(["storage", "diff", "--old"])
            .arg(&old_path)
            .arg("--new")
            .arg(&new_path)
            .args(["--format", "json"]);
        if with_abi {
            cmd.arg("--abi").arg(&wasm_path);
        }
        let output = cmd.assert().success().get_output().stdout.clone();
        serde_json::from_slice::<serde_json::Value>(&output).unwrap()
    };
    let plain = run(false);
    let labeled = run(true);
    assert_eq!(plain["entries"][0]["key"], labeled["entries"][0]["key"]);
    assert_eq!(
        plain["entries"].as_array().unwrap().len(),
        labeled["entries"].as_array().unwrap().len()
    );
    assert!(plain["entries"][0].get("label").is_none());
    assert_eq!(labeled["entries"][0]["label"], "DataKey::Balance(u32)");

    let mut pretty = sdkt();
    pretty
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--abi")
        .arg(&wasm_path);
    let output = pretty.assert().success().get_output().stdout.clone();
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("label=DataKey::Balance(u32)"));
}

fn create_snapshot_file(path: &Path, contract_id: &str, entries: &[(&str, u32)]) {
    let entry_objs: Vec<serde_json::Value> = entries
        .iter()
        .map(|(k, ttl)| {
            serde_json::json!({
                "key": k,
                "class": "persistent",
                "current_ttl": ttl,
                "days_remaining": ttl / 17280,
                "extension_cost_stroops": 0,
            })
        })
        .collect();

    let report = serde_json::json!({
        "contract_id": contract_id,
        "total_entries": entries.len(),
        "instance_entries": 0,
        "persistent_entries": entries.len(),
        "temporary_entries": 0,
        "other_entries": 0,
        "entries": entry_objs,
    });

    fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
}

fn create_snapshot_file_with_context(
    path: &Path,
    contract_id: &str,
    entries: &[(&str, u32)],
    latest_ledger: Option<u32>,
    network: Option<&str>,
) {
    let entry_objs: Vec<serde_json::Value> = entries
        .iter()
        .map(|(k, ttl)| {
            serde_json::json!({
                "key": k,
                "class": "persistent",
                "current_ttl": ttl,
                "days_remaining": ttl / 17280,
                "extension_cost_stroops": 0,
            })
        })
        .collect();

    let mut report = serde_json::json!({
        "contract_id": contract_id,
        "total_entries": entries.len(),
        "instance_entries": 0,
        "persistent_entries": entries.len(),
        "temporary_entries": 0,
        "other_entries": 0,
        "entries": entry_objs,
    });

    if let Some(ledger) = latest_ledger {
        report["latest_ledger"] = serde_json::json!(ledger);
    }
    if let Some(net) = network {
        report["network"] = serde_json::json!(net);
    }

    fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
}

#[test]
fn extend_plan_cli_never_contacts_rpc_and_carries_network_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");

    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    create_snapshot_file(&old_path, CONTRACT, &[("keyA==", 50_000)]);
    create_snapshot_file(&new_path, CONTRACT, &[("keyA==", 3_000)]);

    let mut cmd = sdkt();
    cmd.arg("storage")
        .arg("storage-diff")
        .arg("--old")
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--extend-plan")
        .arg("--rpc-url")
        .arg(&mock_url);

    let assert = cmd.assert().success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();

    assert!(stdout.contains("Extension Plan"));
    assert!(stdout.contains("Ready-to-run:"));
    assert!(stdout.contains(&format!("--rpc-url '{}'", mock_url)));
    assert!(stdout.contains(&format!("--contract '{}'", CONTRACT)));
    assert!(stdout.contains("--key 'keyA=='"));

    // Verify mock server received zero connections.
    let accept_res = listener.accept();
    assert!(
        accept_res.is_err(),
        "Expected no RPC connections, but server received a connection!"
    );
}

#[test]
fn storage_diff_cli_shell_quoting_regression_test() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    let pwn_file = "/tmp/sdkt_pwn_test_file";
    let _ = fs::remove_file(pwn_file);

    let injection_key = format!("BKEYB==; touch {pwn_file} space $(id)");

    create_snapshot_file(&old_path, CONTRACT, &[(&injection_key, 50_000)]);
    create_snapshot_file(&new_path, CONTRACT, &[(&injection_key, 3_000)]);

    let mut cmd = sdkt();
    cmd.arg("storage")
        .arg("storage-diff")
        .arg("--old")
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--extend-plan");

    let assert = cmd.assert().success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();

    // Expiring-soon (not removed): the key is extendable, so the
    // ready-to-run extend command must still carry it, shell-quoted.
    // (A removed-only plan prints no extend command at all — issue #377.)
    assert!(stdout.contains("Ready-to-run:"));
    assert!(stdout.contains(&format!("--key '{}'", injection_key)));

    // Verify that the command injection was NOT executed.
    assert!(
        !Path::new(pwn_file).exists(),
        "Injection file was created! Quoting failed."
    );
}

#[test]
fn storage_diff_cli_rejects_empty_entries_when_total_entries_positive() {
    let dir = tempdir().unwrap();
    let legacy_old_path = dir.path().join("legacy_old.json");
    let new_path = dir.path().join("new.json");

    // Legacy report with total_entries > 0 but missing `entries` array.
    let legacy_json = serde_json::json!({
        "contract_id": CONTRACT,
        "total_entries": 3,
        "instance_entries": 1,
        "persistent_entries": 2,
        "temporary_entries": 0,
        "other_entries": 0,
    });
    fs::write(
        &legacy_old_path,
        serde_json::to_string(&legacy_json).unwrap(),
    )
    .unwrap();

    create_snapshot_file(&new_path, CONTRACT, &[("keyA==", 10_000)]);

    let mut cmd = sdkt();
    cmd.arg("storage")
        .arg("storage-diff")
        .arg("--old")
        .arg(&legacy_old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--extend-plan");

    let assert = cmd.assert().failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(stderr.contains(&format!(
        "Failed to load --old snapshot '{}'",
        legacy_old_path.display()
    )));
    assert!(stderr.contains("total_entries (3) > 0"));
    assert!(stderr.contains("entries array is empty"));
}

#[test]
fn storage_diff_cli_alias_diff_works() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    create_snapshot_file(&old_path, CONTRACT, &[("keyA==", 50_000)]);
    create_snapshot_file(&new_path, CONTRACT, &[("keyA==", 3_000)]);

    let mut cmd = sdkt();
    cmd.arg("storage")
        .arg("diff")
        .arg("--old")
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--extend-plan");

    let assert = cmd.assert().success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();

    assert!(stdout.contains("Extension Plan"));
}

#[test]
fn storage_diff_cli_ledger_delta_normalized_in_json_and_absolute_threshold_preserved() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    // keyA: 50,000 -> 40,000 with delta 10,000 (new_ttl >= 17,280 -> unchanged)
    // keyB: 18,000 -> 719 with delta 10,000 (new_ttl < 17,280 -> expiring_soon)
    create_snapshot_file_with_context(
        &old_path,
        CONTRACT,
        &[("keyA==", 50_000), ("keyB==", 18_000)],
        Some(1_000_000),
        Some("testnet"),
    );
    create_snapshot_file_with_context(
        &new_path,
        CONTRACT,
        &[("keyA==", 40_000), ("keyB==", 719)],
        Some(1_010_000),
        Some("testnet"),
    );

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .args(["--format", "json"]);

    let output = cmd.assert().success().get_output().stdout.clone();
    let val: serde_json::Value = serde_json::from_slice(&output).unwrap();

    assert_eq!(val["old_ledger"], 1_000_000);
    assert_eq!(val["new_ledger"], 1_010_000);
    assert_eq!(val["ledger_delta"], 10_000);
    assert_eq!(val["network"], "testnet");

    let entries = val["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    let entry_a = entries.iter().find(|e| e["key"] == "keyA==").unwrap();
    assert_eq!(entry_a["status"], "unchanged");
    assert_eq!(entry_a["old_ttl"], 50_000);
    assert_eq!(entry_a["new_ttl"], 40_000);
    assert_eq!(entry_a["normalized_old_ttl"], 40_000);

    let entry_b = entries.iter().find(|e| e["key"] == "keyB==").unwrap();
    // Absolute threshold preserved: 719 < 17,280 must remain expiring_soon.
    assert_eq!(entry_b["status"], "expiring_soon");
    assert_eq!(entry_b["old_ttl"], 18_000);
    assert_eq!(entry_b["new_ttl"], 719);
    assert_eq!(entry_b["normalized_old_ttl"], 8_000);
}

#[test]
fn storage_diff_cli_network_mismatch_refused() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("testnet.json");
    let new_path = dir.path().join("mainnet.json");

    create_snapshot_file_with_context(
        &old_path,
        CONTRACT,
        &[("keyA==", 50_000)],
        Some(1_000_000),
        Some("testnet"),
    );
    create_snapshot_file_with_context(
        &new_path,
        CONTRACT,
        &[("keyA==", 50_000)],
        Some(1_000_000),
        Some("mainnet"),
    );

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let assert = cmd.assert().failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(stderr.contains("Snapshot network mismatch: old 'testnet' vs new 'mainnet'"));
}

#[test]
fn storage_diff_cli_legacy_snapshot_still_diffs_and_states_unknown() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("legacy_old.json");
    let new_path = dir.path().join("legacy_new.json");

    // Plain snapshot without latest_ledger and network.
    create_snapshot_file(&old_path, CONTRACT, &[("keyA==", 50_000)]);
    create_snapshot_file(&new_path, CONTRACT, &[("keyA==", 49_000)]);

    // Check pretty output
    let mut pretty_cmd = sdkt();
    pretty_cmd
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let pretty_out = pretty_cmd.assert().success().get_output().stdout.clone();
    let pretty_str = String::from_utf8(pretty_out).unwrap();
    assert!(pretty_str.contains("Capture context: unknown"));

    // Check JSON output
    let mut json_cmd = sdkt();
    json_cmd
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .args(["--format", "json"]);

    let json_out = json_cmd.assert().success().get_output().stdout.clone();
    let val: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(val["capture_context"], "unknown");
    assert!(val.get("ledger_delta").is_none() || val["ledger_delta"].is_null());
}

#[test]
fn storage_diff_cli_pretty_output_displays_ledger_delta_and_network() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    create_snapshot_file_with_context(
        &old_path,
        CONTRACT,
        &[("keyA==", 50_000), ("keyB==", 50_000)],
        Some(1_000_000),
        Some("testnet"),
    );
    create_snapshot_file_with_context(
        &new_path,
        CONTRACT,
        &[("keyA==", 32_719), ("keyB==", 5_000)],
        Some(1_017_281),
        Some("testnet"),
    );

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let output = cmd.assert().success().get_output().stdout.clone();
    let stdout = String::from_utf8(output).unwrap();

    assert!(stdout.contains(
        "Capture context: old ledger 1000000, new ledger 1017281 (ledger delta: +17281)"
    ));
    assert!(stdout.contains("Network:         testnet"));
    assert!(
        stdout.contains("Removed:       0 | Expiring Soon: 1 | Value Changed: 0 | Unchanged: 1")
    );
    assert!(stdout.contains("[expiring] key=keyB=="));
    assert!(stdout.contains("normalized_old_ttl=32719"));
    // Unlabeled unchanged entry is also printed
    assert!(stdout.contains("Unchanged entries (1):"));
    assert!(stdout.contains("[unchanged] key=keyA=="));
}

#[test]
fn storage_diff_cli_reports_new_entries_by_ttl() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let added_path = dir.path().join("added.json");
    let expiring_path = dir.path().join("expiring.json");

    create_snapshot_file(&old_path, CONTRACT, &[]);
    create_snapshot_file(
        &added_path,
        CONTRACT,
        &[("newKey==", sdkt_storage::EXPIRING_SOON_LEDGERS)],
    );
    create_snapshot_file(&expiring_path, CONTRACT, &[("newKey==", 1_000)]);

    let mut added_pretty = sdkt();
    added_pretty
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&added_path);
    let added_stdout =
        String::from_utf8(added_pretty.assert().success().get_output().stdout.clone()).unwrap();
    assert!(added_stdout.contains("Added entries (1):"));
    assert!(added_stdout.contains("[added] key=newKey=="));
    assert!(added_stdout.contains(&format!("(ttl={})", sdkt_storage::EXPIRING_SOON_LEDGERS)));

    let mut added_json = sdkt();
    added_json
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&added_path)
        .args(["--extend-plan", "--format", "json"]);
    let added_output = added_json.assert().success().get_output().stdout.clone();
    let added_value: serde_json::Value = serde_json::from_slice(&added_output).unwrap();
    assert_eq!(added_value["diff"]["entries"][0]["status"], "added");
    assert!(added_value["diff"]["entries"][0]["old_ttl"].is_null());
    assert_eq!(
        added_value["diff"]["entries"][0]["new_ttl"],
        sdkt_storage::EXPIRING_SOON_LEDGERS
    );
    assert_eq!(added_value["extend_plan"]["keys"], serde_json::json!([]));

    let mut expiring_pretty = sdkt();
    expiring_pretty
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&expiring_path);
    let expiring_stdout = String::from_utf8(
        expiring_pretty
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(expiring_stdout.contains("Expiring soon (1):"));
    assert!(expiring_stdout.contains("[expiring] key=newKey=="));
    assert!(!expiring_stdout.contains("Added entries"));

    let mut expiring_json = sdkt();
    expiring_json
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&expiring_path)
        .args(["--extend-plan", "--format", "json"]);
    let expiring_output = expiring_json.assert().success().get_output().stdout.clone();
    let expiring_value: serde_json::Value = serde_json::from_slice(&expiring_output).unwrap();
    assert_eq!(
        expiring_value["diff"]["entries"][0]["status"],
        "expiring_soon"
    );
    assert_eq!(
        expiring_value["extend_plan"]["keys"],
        serde_json::json!(["newKey=="])
    );
}

#[test]
fn storage_diff_cli_partial_context_missing_network_states_unknown() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    create_snapshot_file_with_context(
        &old_path,
        CONTRACT,
        &[("keyA==", 18_000)],
        Some(1_000_000),
        Some("testnet"),
    );
    create_snapshot_file_with_context(
        &new_path,
        CONTRACT,
        &[("keyA==", 17_000)],
        Some(1_001_000),
        None,
    );

    // Pretty output must consistently state unknown capture context
    let mut pretty_cmd = sdkt();
    pretty_cmd
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let pretty_out = pretty_cmd.assert().success().get_output().stdout.clone();
    let pretty_str = String::from_utf8(pretty_out).unwrap();
    assert!(pretty_str.contains("Capture context: unknown"));

    let mut json_cmd = sdkt();
    json_cmd
        .args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .args(["--format", "json"]);

    let json_out = json_cmd.assert().success().get_output().stdout.clone();
    let val: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(val["capture_context"], "unknown");
    assert_eq!(val["ledger_delta"], 1_000);
}

#[test]
fn storage_diff_cli_pretty_output_prints_unlabeled_unchanged_entries() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");

    // Both entries have no labels and both remain unchanged (> 17,280)
    create_snapshot_file(
        &old_path,
        CONTRACT,
        &[("unlabeledKey1==", 50_000), ("unlabeledKey2==", 60_000)],
    );
    create_snapshot_file(
        &new_path,
        CONTRACT,
        &[("unlabeledKey1==", 49_000), ("unlabeledKey2==", 59_000)],
    );

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let output = cmd.assert().success().get_output().stdout.clone();
    let stdout = String::from_utf8(output).unwrap();

    assert!(stdout.contains("Unchanged entries (2):"));
    assert!(stdout.contains("[unchanged] key=unlabeledKey1=="));
    assert!(stdout.contains("[unchanged] key=unlabeledKey2=="));
}

// ---------------------------------------------------------------------------
// Issue #377: removed entries must never appear in a ready-to-run extend
// command — they need `sdkt storage restore`, not `sdkt storage extend`.
// ---------------------------------------------------------------------------

fn extend_plan_stdout(old: &[(&str, u32)], new: &[(&str, u32)], json: bool) -> String {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new.json");
    create_snapshot_file(&old_path, CONTRACT, old);
    create_snapshot_file(&new_path, CONTRACT, new);

    let mut cmd = sdkt();
    cmd.arg("storage")
        .arg("storage-diff")
        .arg("--old")
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path)
        .arg("--extend-plan");
    if json {
        cmd.arg("--format").arg("json");
    }
    let assert = cmd.assert().success();
    String::from_utf8(assert.get_output().stdout.clone()).unwrap()
}

fn extend_line(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find(|l| l.contains("sdkt storage extend"))
        .map(str::to_string)
}

#[test]
fn extend_plan_removed_only_prints_restore_not_extend() {
    let stdout = extend_plan_stdout(&[("removedKey==", 50_000)], &[], false);

    assert!(
        !stdout.contains("Ready-to-run:"),
        "removed-only plan must not print a ready-to-run extend command:\n{stdout}"
    );
    assert!(extend_line(&stdout).is_none());
    assert!(stdout.contains("sdkt storage restore"));
    assert!(stdout.contains("removedKey=="));
    assert!(stdout.contains("envelope"));

    // JSON: the per-class split is additive; legacy `keys` keeps its meaning.
    let json_out = extend_plan_stdout(&[("removedKey==", 50_000)], &[], true);
    let v: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    let plan = &v["extend_plan"];
    assert_eq!(plan["keys"], serde_json::json!(["removedKey=="]));
    assert_eq!(plan["extendable_keys"], serde_json::json!([]));
    assert_eq!(plan["removed_keys"], serde_json::json!(["removedKey=="]));
}

#[test]
fn extend_plan_mixed_separates_extendable_and_removed() {
    let stdout = extend_plan_stdout(
        &[("expiringKey==", 50_000), ("removedKey==", 50_000)],
        &[("expiringKey==", 3_000)],
        false,
    );

    // The extend command covers only the expiring key.
    let line = extend_line(&stdout).expect("mixed plan must print an extend command");
    assert!(line.contains("expiringKey=="), "extend line: {line}");
    assert!(
        !line.contains("removedKey=="),
        "extend line must not cover the removed key: {line}"
    );
    // The removed key is routed to restore instead.
    assert!(stdout.contains("sdkt storage restore"));
    assert!(stdout.contains("removedKey=="));

    let json_out = extend_plan_stdout(
        &[("expiringKey==", 50_000), ("removedKey==", 50_000)],
        &[("expiringKey==", 3_000)],
        true,
    );
    let v: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    let plan = &v["extend_plan"];
    assert_eq!(
        plan["extendable_keys"],
        serde_json::json!(["expiringKey=="])
    );
    assert_eq!(plan["removed_keys"], serde_json::json!(["removedKey=="]));
}

#[test]
fn extend_plan_expiring_only_is_unchanged() {
    let stdout = extend_plan_stdout(
        &[("expiringKey==", 50_000)],
        &[("expiringKey==", 3_000)],
        false,
    );

    let line = extend_line(&stdout).expect("expiring-only plan must print an extend command");
    assert!(
        line.contains(&format!(
            "sdkt storage extend --contract '{CONTRACT}' --ledgers 521400 --key 'expiringKey=='"
        )),
        "extend line: {line}"
    );
    assert!(!stdout.contains("sdkt storage restore"));
    assert!(!stdout.contains("Removed keys"));
}

#[test]
fn storage_diff_cli_rejects_duplicate_key_in_old_snapshot() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old_dup.json");
    let new_path = dir.path().join("new.json");

    create_snapshot_file(
        &old_path,
        CONTRACT,
        &[("keyDup==", 50_000), ("keyDup==", 3_000)],
    );
    create_snapshot_file(&new_path, CONTRACT, &[("keyDup==", 50_000)]);

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let assert = cmd.assert().failure();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(
        stdout.is_empty(),
        "duplicate key rejection must not emit a diff to stdout: {stdout}"
    );
    assert!(
        stderr.contains(&format!(
            "Failed to load --old snapshot '{}'",
            old_path.display()
        )),
        "stderr should name the --old snapshot file: {stderr}"
    );
    assert!(
        stderr.contains("Duplicate ledger key 'keyDup=='"),
        "stderr should name the duplicated ledger key: {stderr}"
    );
}

#[test]
fn storage_diff_cli_rejects_duplicate_key_in_new_snapshot() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.json");
    let new_path = dir.path().join("new_dup.json");

    create_snapshot_file(&old_path, CONTRACT, &[("keyDup==", 50_000)]);
    create_snapshot_file(
        &new_path,
        CONTRACT,
        &[("keyDup==", 50_000), ("keyDup==", 3_000)],
    );

    let mut cmd = sdkt();
    cmd.args(["storage", "diff", "--old"])
        .arg(&old_path)
        .arg("--new")
        .arg(&new_path);

    let assert = cmd.assert().failure();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();

    assert!(
        stdout.is_empty(),
        "duplicate key rejection must not emit a diff to stdout: {stdout}"
    );
    assert!(
        stderr.contains(&format!(
            "Failed to load --new snapshot '{}'",
            new_path.display()
        )),
        "stderr should name the --new snapshot file: {stderr}"
    );
    assert!(
        stderr.contains("Duplicate ledger key 'keyDup=='"),
        "stderr should name the duplicated ledger key: {stderr}"
    );
}
