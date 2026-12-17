//! Integration tests for `sdkt invoke` — the state-changing end-to-end
//! contract invocation workflow (sequence → simulate → sign → submit → poll).
//!
//! CI-safe: all network interaction is served by an in-process mock JSON-RPC
//! server that routes per-method. No live Testnet, no funded account needed.
//!
//! NOT TESTED here: live Testnet submission (documented in docs/cli.md).

use assert_cmd::Command;
use base64::Engine as _;
use predicates::prelude::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use stellar_xdr::{
    ContractEvent, Limits, SorobanTransactionMeta, TransactionMeta, TransactionMetaV3, WriteXdr,
};
use tempfile::tempdir;

fn sdkt_isolated(dir: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_IDENTITY_DIR", dir.join("identity"));
    cmd.env("SDKT_NETWORK_DIR", dir.join("network"));
    cmd
}

const VALID_CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

/// LedgerEntry XDR: an account entry for GAAA...WHF (all-zero ed25519 key),
/// balance 10 XLM, seq_num 41 (so next sequence = 42).
const ACCOUNT_ENTRY_XDR: &str =
    "AAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAO5rKAAAAAAAAAAApAAAAAAAAAAAAAAAAAAAAAAEBAQEAAAAAAAAAAAAAAAA=";

/// SorobanTransactionData XDR: empty footprint, 1000 instructions, 150 stroops
/// resource fee (so total fee = 100 inclusion + 150 = 250).
const SOROBAN_DATA_XDR: &str = "AAAAAAAAAAAAAAAAAAAD6AAAAAoAAAAKAAAAAAAAAJY=";

fn result_meta_xdr_with_event() -> String {
    let event = ContractEvent::default();
    let meta = TransactionMeta::V3(TransactionMetaV3 {
        soroban_meta: Some(SorobanTransactionMeta {
            events: vec![event].try_into().unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    });
    base64::engine::general_purpose::STANDARD.encode(meta.to_xdr(Limits::none()).unwrap())
}

/// Mock JSON-RPC server that routes by method name.
///
/// - `getLedgerEntries` → account entry (sequence fetch)
/// - `simulateTransaction` → transactionData + minResourceFee 150
/// - `sendTransaction` → PENDING with hash
/// - `getTransaction` → SUCCESS (or FAILED when `tx_failed` is set)
///
/// `requests` records each JSON-RPC method received, in order, joined by '\n'.
fn mock_rpc_server(tx_failed: bool) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    mock_rpc_server_with_send_error(tx_failed, false)
}

fn mock_rpc_server_with_send_error(
    tx_failed: bool,
    send_error: bool,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}", addr);
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_thread = seen.clone();
    let failed = tx_failed;

    thread::spawn(move || {
        for conn in listener.incoming() {
            let mut sock = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut buf = [0u8; 16384];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();

            // Extract the method name from the JSON-RPC request body.
            let method = serde_extract_method(&req);
            seen_thread
                .lock()
                .unwrap()
                .push(method.clone().unwrap_or_default());

            let body = match method.as_deref() {
                Some("getLedgerEntries") => format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"entries":[{{"key":"AAAAAA==","xdr":"{ACCOUNT_ENTRY_XDR}","lastModifiedLedgerSeq":1}}],"latestLedger":100}}}}"#
                ),
                Some("simulateTransaction") => format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"transactionData":"{SOROBAN_DATA_XDR}","minResourceFee":"150","results":[{{"xdr":"AAAAAQ==","auth":[]}}],"latestLedger":"100","events":[]}}}}"#
                ),
                Some("sendTransaction") => {
                    if send_error {
                        r#"{"jsonrpc":"2.0","id":1,"result":{"hash":"deadbeefcafe","status":"ERROR","latestLedger":"100","errorResult":"tx_bad_auth","errorResultXdr":"AAAA","diagnosticEvents":["AAAAevent"]}}"#.to_string()
                    } else {
                        r#"{"jsonrpc":"2.0","id":1,"result":{"hash":"deadbeefcafe","status":"PENDING","latestLedger":"100"}}"#.to_string()
                    }
                }
                Some("getTransaction") => {
                    if failed {
                        r#"{"jsonrpc":"2.0","id":1,"result":{"status":"FAILED","latestLedger":"101","resultXdr":"AAAAf////g=="}}"#.to_string()
                    } else {
                        format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"status":"SUCCESS","latestLedger":"101","resultXdr":"AAAAAg==","resultMetaXdr":"{}"}}}}"#, result_meta_xdr_with_event())
                    }
                }
                _ => r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#.to_string(),
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
        }
    });

    (url, seen)
}

/// Mock JSON-RPC server whose `simulateTransaction` reports a simulation
/// error, used to prove `--build-only` surfaces the same failure as the
/// submit path.
fn mock_rpc_server_with_simulate_error() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}", addr);

    thread::spawn(move || {
        for conn in listener.incoming() {
            let mut sock = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut buf = [0u8; 16384];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();

            let body = match serde_extract_method(&req).as_deref() {
                Some("getLedgerEntries") => format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"entries":[{{"key":"AAAAAA==","xdr":"{ACCOUNT_ENTRY_XDR}","lastModifiedLedgerSeq":1}}],"latestLedger":100}}}}"#
                ),
                Some("simulateTransaction") => r#"{"jsonrpc":"2.0","id":1,"result":{"error":"HostError: Error(WasmVm, InvalidAction)","latestLedger":"100"}}"#.to_string(),
                _ => r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#.to_string(),
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
        }
    });

    url
}

/// Pull `"method":"..."` out of a raw JSON-RPC request without a full parser.
fn serde_extract_method(req: &str) -> Option<String> {
    let idx = req.find("\"method\"")?;
    let rest = &req[idx + 8..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let quote = after.find('"')?;
    let end = after[quote + 1..].find('"')?;
    Some(after[quote + 1..quote + 1 + end].to_string())
}

fn add_mock_profile(dir: &std::path::Path, rpc_url: &str) {
    sdkt_isolated(dir)
        .args([
            "network",
            "add",
            "mocknet",
            "--rpc-url",
            rpc_url,
            "--passphrase",
            "Test SDF Network ; September 2015",
        ])
        .assert()
        .success();
}

fn generate_identity(dir: &std::path::Path, name: &str) {
    sdkt_isolated(dir)
        .args(["identity", "generate", name])
        .assert()
        .success();
}

// ---------- Command registration / help ----------

#[test]
fn invoke_registered_and_shown_in_help() {
    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.arg("--help").assert().success().stdout(
        predicates::str::contains("invoke")
            .and(predicates::str::contains("Invoke a contract function")),
    );
}

#[test]
fn invoke_help_shows_identity_and_args_flags() {
    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.arg("invoke")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("--identity"))
        .stdout(predicates::str::contains("--args"))
        .stdout(predicates::str::contains("--no-wait"));
}

// ---------- Argument parsing ----------

#[test]
fn invoke_missing_function_errors() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args(["invoke", VALID_CONTRACT])
        .assert()
        .failure()
        .stderr(predicates::str::contains("FUNCTION"));
}

#[test]
fn invoke_invalid_arg_type_strict_rejected() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "set_value",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--args",
            "u99:100",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unknown arg type"));
}

#[test]
fn invoke_arg_without_colon_strict_rejected() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "set_value",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--args",
            "not_typed_value",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("TYPE:VALUE"));
}

#[test]
fn invoke_invalid_u32_value_rejected() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "set_value",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:not_a_number",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid u32"));
}

// ---------- Identity / signing path ----------

#[test]
fn invoke_unknown_identity_errors() {
    let dir = tempdir().unwrap();
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "ghost",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("not found"));
}

// ---------- Full lifecycle against the mock ----------

#[test]
fn invoke_success_pretty_output() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:42",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Expected success. stdout={stdout} stderr={stderr}"
    );
    assert!(stdout.contains("Invocation Result:"), "stdout={stdout}");
    assert!(stdout.contains("Status:   SUCCESS"), "stdout={stdout}");
    assert!(stdout.contains("Hash:     deadbeefcafe"), "stdout={stdout}");
    assert!(stdout.contains("Fee:      250 stroops"), "stdout={stdout}");
    assert!(stdout.contains("Events:"), "stdout={stdout}");

    // Full lifecycle: sequence → simulate → send → poll.
    let methods = seen.lock().unwrap().join(",");
    assert!(
        methods.contains("getLedgerEntries")
            && methods.contains("simulateTransaction")
            && methods.contains("sendTransaction")
            && methods.contains("getTransaction"),
        "methods={methods}"
    );
}

#[test]
fn invoke_success_json_output() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--format",
            "json",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("Invalid JSON: {e}\n{stdout}"));
    assert_eq!(parsed["status"], "SUCCESS");
    assert_eq!(parsed["hash"], "deadbeefcafe");
    assert_eq!(parsed["fee"], 250);
    assert_eq!(parsed["function"], "increment");
    assert_eq!(parsed["events"].as_array().unwrap().len(), 1);
    assert!(parsed.get("errorResultXdr").unwrap().is_null());
}

#[test]
fn invoke_no_wait_returns_pending_without_polling() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--no-wait",
            "--format",
            "json",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "no-wait should succeed after submission. stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("Invalid JSON: {e}\n{stdout}"));
    assert_eq!(parsed["status"], "PENDING");
    assert_eq!(parsed["hash"], "deadbeefcafe");

    let methods = seen.lock().unwrap().clone();
    assert!(methods.contains(&"getLedgerEntries".to_string()));
    assert!(methods.contains(&"simulateTransaction".to_string()));
    assert!(methods.contains(&"sendTransaction".to_string()));
    assert!(
        !methods.contains(&"getTransaction".to_string()),
        "methods={methods:?}"
    );
}

#[test]
fn invoke_send_error_json_includes_error_result_xdr() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server_with_send_error(false, true);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--format",
            "json",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "stdout={stdout}");
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("Invalid JSON: {e}\n{stdout}"));
    assert_eq!(parsed["status"], "FAILED");
    assert_eq!(parsed["errorCode"], "tx_bad_auth");
    assert_eq!(parsed["errorResultXdr"], "AAAA");
    assert_eq!(parsed["diagnosticEvents"], serde_json::json!(["AAAAevent"]));
    assert!(!seen.lock().unwrap().contains(&"getTransaction".to_string()));
}

#[test]
fn invoke_transaction_failure_nonzero_exit_and_diagnostics() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(true);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "must exit non-zero. stdout={stdout}"
    );
    assert!(stdout.contains("FAILED"), "stdout={stdout}");
}

// ---------- --build-only (no submission) ----------

#[test]
fn invoke_build_only_prints_envelope_and_never_submits() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:42",
            "--build-only",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Expected success. stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("Transaction Envelope (NOT submitted):"),
        "stdout={stdout}"
    );
    assert!(stdout.contains("Fee:      250 stroops"), "stdout={stdout}");
    assert!(stdout.contains("Sequence: 42"), "stdout={stdout}");

    // The preparation stages ran; submission and polling did not.
    let methods = seen.lock().unwrap().join(",");
    assert!(methods.contains("getLedgerEntries"), "methods={methods}");
    assert!(methods.contains("simulateTransaction"), "methods={methods}");
    assert!(
        !methods.contains("sendTransaction"),
        "must not submit. methods={methods}"
    );
    assert!(
        !methods.contains("getTransaction"),
        "must not poll. methods={methods}"
    );
}

#[test]
fn invoke_build_only_json_includes_envelope_fee_and_sequence() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--build-only",
            "--format",
            "json",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("Invalid JSON: {e}\n{stdout}"));
    assert_eq!(parsed["fee"], 250);
    assert_eq!(parsed["sequence"], 42);
    assert_eq!(parsed["function"], "increment");
    assert_eq!(parsed["submitted"], false);
    let envelope = parsed["envelopeXdr"]
        .as_str()
        .expect("envelopeXdr must be a string");
    assert!(!envelope.is_empty(), "envelopeXdr must not be empty");

    let methods = seen.lock().unwrap().join(",");
    assert!(!methods.contains("sendTransaction"), "methods={methods}");
    assert!(!methods.contains("getTransaction"), "methods={methods}");
}

/// The emitted envelope must be byte-for-byte usable with the offline
/// counterpart command (`sdkt tx validate`), which is what
/// `sdkt tx submit --envelope <xdr>` consumes.
#[test]
fn invoke_build_only_envelope_passes_tx_validate() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--build-only",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "stdout={stdout}");
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let envelope = parsed["envelopeXdr"].as_str().unwrap().to_string();

    sdkt_isolated(dir.path())
        .args(["tx", "validate", "--envelope", &envelope])
        .assert()
        .success()
        .stdout(predicates::str::contains("Status: VALID"));
}

#[test]
fn invoke_build_only_simulation_error_exits_nonzero() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let url = mock_rpc_server_with_simulate_error();
    add_mock_profile(dir.path(), &url);

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
            "--build-only",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success(), "must fail on simulation error");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Error building invoke transaction"),
        "stderr={stderr}"
    );
    assert!(stderr.contains("InvalidAction"), "stderr={stderr}");
}

#[test]
fn invoke_build_only_still_enforces_mainnet_guard() {
    // The guard runs before any RPC work: pointing at mainnet while leaving the
    // default testnet passphrase must be refused on the `--build-only` path too
    // (it would otherwise build an envelope for the wrong network).
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--rpc-url",
            "https://soroban-rpc.stellar.org",
            "--build-only",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success(), "mainnet guard must refuse");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not the mainnet passphrase"),
        "stderr={stderr}"
    );
}

// ---------- Submission failure path ----------

#[test]
fn invoke_rpc_unreachable_errors_cleanly() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    // Port 1 refuses connections — sequence fetch fails before anything signs.
    add_mock_profile(dir.path(), "http://127.0.0.1:1");

    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--identity",
            "alice",
            "--network-profile",
            "mocknet",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Error"), "stderr={stderr}");
}

// ---------- Existing behavior unchanged ----------

#[test]
fn call_still_works_after_shared_parser_refactor() {
    // `call` (read-only) must keep working through the shared typed-arg parser.
    let dir = tempdir().unwrap();
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:7",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Contract:"));
}

#[test]
fn tx_build_still_accepts_passthrough_args() {
    // `tx build` historically passes unknown-type args through as base64 ScVal.
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args([
            "tx",
            "build",
            "--source",
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
            "--sequence",
            "42",
            "--contract",
            VALID_CONTRACT,
            "--function",
            "hello",
            "--arg",
            "AAAAAQ==", // pre-encoded base64 ScVal — no TYPE: prefix
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Transaction Envelope"));
}

// ---------- Default identity resolution ----------

/// Register `name` as the keystore default (creates the `default` symlink that
/// `IdentityStore::get_default` reads), so commands may omit `--identity`.
fn set_default_identity(dir: &std::path::Path, name: &str) {
    sdkt_isolated(dir)
        .args(["identity", "default", name])
        .assert()
        .success();
}

#[test]
fn invoke_without_identity_uses_configured_default() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    set_default_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    // No --identity: the flag's built-in "default" sentinel must resolve to the
    // identity registered with `sdkt identity default`, instead of failing on a
    // literal identity named "default".
    let output = sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:42",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Status:   SUCCESS"), "stdout={stdout}");

    let methods = seen.lock().unwrap().join(",");
    assert!(methods.contains("sendTransaction"), "methods={methods}");
}

#[test]
fn invoke_without_default_identity_suggests_identity_default() {
    let dir = tempdir().unwrap();
    // An identity exists, but it is not the default, so the sentinel cannot
    // resolve and the error must tell the user how to set one.
    generate_identity(dir.path(), "alice");
    let (url, _seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    sdkt_isolated(dir.path())
        .args([
            "invoke",
            VALID_CONTRACT,
            "increment",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("sdkt identity default"));
}

// ---------- --args-file (#509) ----------

fn invoke_build_only_envelope(dir: &std::path::Path, extra: &[&str]) -> String {
    let mut args = vec![
        "invoke",
        VALID_CONTRACT,
        "set_values",
        "--identity",
        "alice",
        "--network-profile",
        "mocknet",
        "--build-only",
        "--format",
        "json",
    ];
    args.extend_from_slice(extra);
    let output = sdkt_isolated(dir).args(&args).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    parsed["envelopeXdr"].as_str().unwrap().to_string()
}

#[test]
fn invoke_args_file_matches_equivalent_argv_and_ordering() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    // Ordering: --args, then --args-json, then --args-file contents.
    let argv_envelope = invoke_build_only_envelope(
        dir.path(),
        &[
            "--args",
            "u32:1",
            "--args-json",
            "[true, 2, [3, 4], \"hello\"]",
        ],
    );

    let args_path = dir.path().join("args.json");
    std::fs::write(&args_path, r#"["u32:2", [3, 4], "hello"]"#).unwrap();
    let file_envelope = invoke_build_only_envelope(
        dir.path(),
        &[
            "--args",
            "u32:1",
            "--args-json",
            "[true]",
            "--args-file",
            args_path.to_str().unwrap(),
        ],
    );
    assert_eq!(
        argv_envelope, file_envelope,
        "file invoke must encode identical args"
    );

    // Multiple files concatenate in flag order.
    let first = dir.path().join("first.json");
    let second = dir.path().join("second.json");
    std::fs::write(&first, r#"["u32:2", [3, 4]]"#).unwrap();
    std::fs::write(&second, r#"["hello"]"#).unwrap();
    let multi_envelope = invoke_build_only_envelope(
        dir.path(),
        &[
            "--args",
            "u32:1",
            "--args-json",
            "[true]",
            "--args-file",
            first.to_str().unwrap(),
            "--args-file",
            second.to_str().unwrap(),
        ],
    );
    assert_eq!(
        argv_envelope, multi_envelope,
        "multiple files must concatenate in order"
    );

    let methods = seen.lock().unwrap().join(",");
    assert!(
        !methods.contains("sendTransaction"),
        "build-only must not submit: {methods}"
    );
}

#[test]
fn invoke_args_file_failure_modes_name_the_file_and_submit_nothing() {
    let dir = tempdir().unwrap();
    generate_identity(dir.path(), "alice");
    let (url, seen) = mock_rpc_server(false);
    add_mock_profile(dir.path(), &url);

    let cases: Vec<(String, Option<&str>)> = vec![
        ("missing-args.json".to_string(), None),
        ("invalid.json".to_string(), Some("{not json")),
        ("not-array.json".to_string(), Some(r#"{"u32": 1}"#)),
        (
            "bad-typed.json".to_string(),
            Some(r#"["u32:not_a_number"]"#),
        ),
        ("bad-composite.json".to_string(), Some("[1.5]")),
    ];
    for (name, content) in cases {
        let path = dir.path().join(&name);
        if let Some(content) = content {
            std::fs::write(&path, content).unwrap();
        }
        let output = sdkt_isolated(dir.path())
            .args([
                "invoke",
                VALID_CONTRACT,
                "set_values",
                "--identity",
                "alice",
                "--network-profile",
                "mocknet",
                "--args-file",
                path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{name} must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&name),
            "error must name the file {name}: {stderr}"
        );
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "a malformed args file must fail before any RPC request"
    );
}

#[test]
fn invoke_help_documents_args_file() {
    let dir = tempdir().unwrap();
    let output = sdkt_isolated(dir.path())
        .args(["invoke", "--help"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--args-file"), "help: {stdout}");
    assert!(
        stdout.contains("JSON array"),
        "help must document the file format: {stdout}"
    );
}
