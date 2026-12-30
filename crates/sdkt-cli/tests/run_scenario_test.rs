//! Integration tests for `sdkt run <SCENARIO.toml>`.
//!
//! Runs against an in-process mock JSON-RPC server (no live network required).

use assert_cmd::Command;
use base64::Engine as _;
use predicates::prelude::*;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use stellar_xdr::{
    ContractEvent, Limits, ScVal, SorobanTransactionMeta, TransactionMeta, TransactionMetaV3,
    WriteXdr,
};
use tempfile::tempdir;

const VALID_CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

/// LedgerEntry XDR: an account entry for GAAA...WHF, seq_num 41.
const ACCOUNT_ENTRY_XDR: &str =
    "AAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAO5rKAAAAAAAAAAApAAAAAAAAAAAAAAAAAAAAAAEBAQEAAAAAAAAAAAAAAAA=";

/// SorobanTransactionData XDR: empty footprint, 1000 instructions, 150 stroops resource fee.
const SOROBAN_DATA_XDR: &str = "AAAAAAAAAAAAAAAAAAAD6AAAAAoAAAAKAAAAAAAAAJY=";

fn sdkt_isolated(dir: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_IDENTITY_DIR", dir.join("identity"));
    cmd.env("SDKT_NETWORK_DIR", dir.join("network"));
    cmd
}

fn generate_runner_identity(dir: &std::path::Path) {
    // "default" is a reserved sentinel, not a real identity name; the invoke
    // step references this named identity explicitly.
    sdkt_isolated(dir)
        .args(["identity", "generate", "runner"])
        .assert()
        .success();
}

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

fn serde_extract_method(http_req: &str) -> Option<String> {
    let body = http_req.split("\r\n\r\n").nth(1).unwrap_or(http_req);
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    v.get("method")?.as_str().map(|s| s.to_string())
}

fn mock_rpc_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_thread = seen.clone();

    let call_result_xdr = ScVal::U32(7).to_xdr_base64(Limits::none()).unwrap();
    let meta_xdr = result_meta_xdr_with_event();

    thread::spawn(move || {
        for conn in listener.incoming() {
            let mut sock = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut buf = [0u8; 16384];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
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
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"transactionData":"{SOROBAN_DATA_XDR}","minResourceFee":"150","results":[{{"xdr":"{call_result_xdr}","auth":[]}}],"latestLedger":"100","events":[]}}}}"#
                ),
                Some("sendTransaction") => {
                    r#"{"jsonrpc":"2.0","id":1,"result":{"hash":"deadbeefcafe","status":"PENDING","latestLedger":"100"}}"#.to_string()
                }
                Some("getTransaction") => format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"status":"SUCCESS","latestLedger":"101","resultXdr":"{call_result_xdr}","resultMetaXdr":"{meta_xdr}"}}}}"#
                ),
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

#[test]
fn run_two_step_call_feeds_invoke_against_stubbed_rpc() {
    let dir = tempdir().unwrap();
    generate_runner_identity(dir.path());
    let (rpc_url, seen) = mock_rpc_server();

    let scenario_path = dir.path().join("scenario.toml");
    std::fs::write(
        &scenario_path,
        format!(
            r#"
[[steps]]
id = "read_val"
kind = "call"
contract = "{VALID_CONTRACT}"
function = "get_value"

[[steps.assert]]
path = "/result"
equals = 7

[[steps]]
id = "apply_val"
kind = "invoke"
contract = "{VALID_CONTRACT}"
function = "set_value"
identity = "runner"
args = ["u32:${{steps.read_val.result}}"]

[[steps.assert]]
path = "/tx_hash"
exists = true
"#
        ),
    )
    .unwrap();

    let output = sdkt_isolated(dir.path())
        .args([
            "run",
            scenario_path.to_str().unwrap(),
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .code(0)
        .get_output()
        .stdout
        .clone();

    let json: Value = serde_json::from_slice(&output).expect("valid scenario json summary");
    assert_eq!(json["status"], "passed");
    assert_eq!(json["steps"][0]["id"], "read_val");
    assert_eq!(json["steps"][0]["output"]["result"], 7);
    assert_eq!(json["steps"][1]["id"], "apply_val");
    assert_eq!(json["steps"][1]["tx_hash"], "deadbeefcafe");

    let methods = seen.lock().unwrap();
    assert!(methods.contains(&"simulateTransaction".to_string()));
    assert!(methods.contains(&"sendTransaction".to_string()));
    assert!(methods.contains(&"getTransaction".to_string()));
}

#[test]
fn run_failing_assertion_stops_and_exits_one_naming_step() {
    let dir = tempdir().unwrap();
    let (rpc_url, seen) = mock_rpc_server();

    let scenario_path = dir.path().join("fail_assert.toml");
    std::fs::write(
        &scenario_path,
        format!(
            r#"
[[steps]]
id = "check_bal"
kind = "call"
contract = "{VALID_CONTRACT}"
function = "balance"

[[steps.assert]]
path = "/result"
equals = 999

[[steps]]
id = "never_runs"
kind = "invoke"
contract = "{VALID_CONTRACT}"
function = "transfer"
args = ["u32:1"]
"#
        ),
    )
    .unwrap();

    sdkt_isolated(dir.path())
        .args([
            "run",
            scenario_path.to_str().unwrap(),
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
        ])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("check_bal"));

    let methods = seen.lock().unwrap();
    assert!(
        !methods.contains(&"sendTransaction".to_string()),
        "second step must not run after first step assertion fails"
    );
}

#[test]
fn run_dry_run_simulates_without_submitting() {
    let dir = tempdir().unwrap();
    let (rpc_url, seen) = mock_rpc_server();

    let scenario_path = dir.path().join("dry_run.toml");
    std::fs::write(
        &scenario_path,
        format!(
            r#"
[[steps]]
id = "s1"
kind = "call"
contract = "{VALID_CONTRACT}"
function = "get_value"

[[steps]]
id = "s2"
kind = "invoke"
contract = "{VALID_CONTRACT}"
function = "set_value"
args = ["u32:${{steps.s1.result}}"]
"#
        ),
    )
    .unwrap();

    sdkt_isolated(dir.path())
        .args([
            "run",
            scenario_path.to_str().unwrap(),
            "--dry-run",
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .code(0)
        .stdout(predicate::str::contains("dry_run_passed"));

    let methods = seen.lock().unwrap();
    assert!(!methods.contains(&"sendTransaction".to_string()));
}

#[test]
fn run_validation_and_missing_file_errors_exit_two() {
    let dir = tempdir().unwrap();

    sdkt_isolated(dir.path())
        .args(["run", "/nonexistent/no_such_scenario.toml"])
        .assert()
        .failure()
        .code(2);

    let bad_ref = dir.path().join("bad_ref.toml");
    std::fs::write(
        &bad_ref,
        format!(
            r#"
[[steps]]
id = "s1"
kind = "call"
contract = "{VALID_CONTRACT}"
function = "get_value"
args = ["u32:${{steps.unknown_step.result}}"]
"#
        ),
    )
    .unwrap();

    sdkt_isolated(dir.path())
        .args(["run", bad_ref.to_str().unwrap()])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("s1"))
        .stderr(predicate::str::contains("unknown_step"));
}
