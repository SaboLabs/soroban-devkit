use assert_cmd::Command;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

fn sdkt_isolated(dir: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_IDENTITY_DIR", dir.join("identity"));
    cmd.env("SDKT_NETWORK_DIR", dir.join("network"));
    cmd
}

fn mock_http_server(status: &str, body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}", addr);
    let response_body = body.to_string();
    let status_line = status.to_string();

    thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf);
            let header = format!(
                "{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status_line,
                response_body.len(),
                response_body
            );
            let _ = sock.write_all(header.as_bytes());
        }
    });

    thread::sleep(Duration::from_millis(50));
    url
}

const VALID_CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";
const VALID_ADDRESS: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

// JSON-RPC 2.0 responses with escaped quotes for use in Rust strings
const MOCK_SIM_OK: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"results\":[{\"xdr\":\"AAAAAQ==\",\"auth\":[]}],\"latestLedger\":\"12345\",\"events\":[]}}";
const MOCK_SIM_ERR: &str =
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"error\":\"ContractError(1)\",\"latestLedger\":\"12345\",\"events\":[]}}";
const MOCK_500: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":\"internal\"}";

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

#[test]
fn call_help_exposes_command() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args(["call", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Invoke a contract"))
        .stdout(predicates::str::contains("--network-profile"))
        .stdout(predicates::str::contains("--args"))
        .stdout(predicates::str::contains("--format"));
}

#[test]
fn call_help_mentions_typed_args() {
    let dir = tempdir().unwrap();
    let output = sdkt_isolated(dir.path())
        .args(["call", "--help"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("TYPE:VALUE") || stdout.contains("u32") || stdout.contains("address"),
        "Help should mention typed arg format, got: {}",
        stdout
    );
}

#[test]
fn call_missing_function_errors() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args(["call", VALID_CONTRACT])
        .assert()
        .failure()
        .stderr(predicates::str::contains("FUNCTION"));
}

#[test]
fn call_invalid_arg_format_no_colon() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--args",
            "invalid_no_colon",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("TYPE:VALUE"));
}

#[test]
fn call_invalid_arg_type() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args(["call", VALID_CONTRACT, "balance", "--args", "u99:100"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unknown arg type"));
}

#[test]
fn call_invalid_u32_value() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "set_value",
            "--args",
            "u32:not_a_number",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid u32"));
}

#[test]
fn call_invalid_bool_value() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args(["call", VALID_CONTRACT, "toggle", "--args", "bool:yes"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid bool"));
}

#[test]
fn call_invalid_address_value() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "transfer",
            "--args",
            "address:INVALID_KEY",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("invalid Stellar address"));
}

#[test]
fn call_success_pretty_output() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Contract:"))
        .stdout(predicates::str::contains("Function:"))
        .stdout(predicates::str::contains("Result:"));
}

#[test]
fn call_success_json_output() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    let output = sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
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
        "Failed: stdout={} stderr={}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );

    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("Invalid JSON: {}\nOutput: {}", e, stdout));

    assert!(parsed.get("contract").is_some(), "Missing contract");
    assert!(parsed.get("function").is_some(), "Missing function");
    assert!(parsed.get("result").is_some(), "Missing result");
    assert!(parsed.get("events").is_some(), "Missing events");
}

#[test]
fn call_with_typed_args_u32() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "set_value",
            "--network-profile",
            "mocknet",
            "--args",
            "u32:42",
        ])
        .assert()
        .success();
}

#[test]
fn call_with_typed_args_address() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    let arg = format!("address:{VALID_ADDRESS}");
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "transfer",
            "--network-profile",
            "mocknet",
            "--args",
            &arg,
        ])
        .assert()
        .success();
}

#[test]
fn call_with_typed_args_string() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "set_name",
            "--network-profile",
            "mocknet",
            "--args",
            "string:hello_world",
        ])
        .assert()
        .success();
}

#[test]
fn call_with_typed_args_bool() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "toggle",
            "--network-profile",
            "mocknet",
            "--args",
            "bool:true",
        ])
        .assert()
        .success();
}

#[test]
fn call_with_no_args() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "get_total",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success();
}

#[test]
fn call_simulation_error() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_ERR);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "fails",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("simulation error"));
}

#[test]
fn call_rpc_server_error() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 500 Internal Server Error\r\n", MOCK_500);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("RPC simulation failed"));
}

#[test]
fn call_missing_profile() {
    let dir = tempdir().unwrap();
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "ghost-profile",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("not found"));
}

#[test]
fn call_does_not_require_identity_store() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success();
}

#[test]
fn call_does_not_modify_identity_store() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success();

    let identity_dir = dir.path().join("identity");
    if identity_dir.exists() {
        let entries: Vec<_> = std::fs::read_dir(&identity_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            entries.is_empty(),
            "call should not modify identity store: {:?}",
            entries
        );
    }
}

// =============================================================================
// ABI-aware contract call tests (Phase 24)
// =============================================================================

/// Path to a real contractspecv0 WASM fixture with functions that return u32.
static WASM_WITH_RETURN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/us_new.wasm");

/// Path to a real contractspecv0 WASM fixture with functions that have no return.
static WASM_NO_RETURN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/us_old.wasm");

/// ScVal U32(42) in base64 XDR — result from a simulated call.
const MOCK_SCVAL_U32_42: &str = "AAAAAwAAACo=";

/// Build a mock simulation response with a valid ScVal XDR result.
fn mock_call_response_with_result(scval_b64: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"results\":[{{\"xdr\":\"{scval_b64}\",\"auth\":[]}}],\"latestLedger\":\"12345\",\"events\":[]}}}}"
    )
}

/// Mock server that returns a simulation result with the given ScVal XDR.
fn mock_call_server_with_result(scval_b64: &str) -> String {
    mock_http_server(
        "HTTP/1.1 200 OK\r\n",
        &mock_call_response_with_result(scval_b64),
    )
}

#[test]
fn call_with_abi_decodes_scalar_result() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_call_server_with_result(MOCK_SCVAL_U32_42);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "hello",
            "--network-profile",
            "mocknet",
            "--abi",
            WASM_WITH_RETURN,
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("u32(42)"));
}

#[test]
fn call_with_abi_json_output() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_call_server_with_result(MOCK_SCVAL_U32_42);
    add_mock_profile(dir.path(), &rpc_url);

    let output = sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "hello",
            "--network-profile",
            "mocknet",
            "--abi",
            WASM_WITH_RETURN,
            "--format",
            "json",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "Failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("Invalid JSON: {}\nOutput: {}", e, stdout));

    assert!(parsed.get("result").is_some(), "Missing result");
    assert!(parsed.get("decoded").is_some(), "Missing decoded field");
    assert_eq!(parsed["decoded"]["label"], "u32(42)");
}

#[test]
fn call_without_abi_preserves_raw_result() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("AAAAAQ=="));
}

#[test]
fn call_with_abi_function_not_found_warns() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_call_server_with_result(MOCK_SCVAL_U32_42);
    add_mock_profile(dir.path(), &rpc_url);

    let output = sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "nonexistent_function",
            "--network-profile",
            "mocknet",
            "--abi",
            WASM_WITH_RETURN,
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "Call should succeed even when function not in ABI"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not found") || stderr.contains("warning"),
        "Expected warning about function not found, got: {}",
        stderr
    );
}

#[test]
fn call_with_abi_invalid_wasm_fails() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_call_server_with_result(MOCK_SCVAL_U32_42);
    add_mock_profile(dir.path(), &rpc_url);

    let invalid_wasm = dir.path().join("invalid.wasm");
    std::fs::write(&invalid_wasm, b"not a wasm file").unwrap();

    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "hello",
            "--network-profile",
            "mocknet",
            "--abi",
            invalid_wasm.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Failed to parse ABI"));
}

#[test]
fn call_with_abi_void_return() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    // us_old.wasm functions have empty outputs (void)
    sdkt_isolated(dir.path())
        .args([
            "call",
            VALID_CONTRACT,
            "transfer",
            "--network-profile",
            "mocknet",
            "--abi",
            WASM_NO_RETURN,
            "--args",
            "address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
        ])
        .assert()
        .success();
}

#[test]
fn call_resolves_deployment_alias_pretty_and_json() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    // Record `token` -> VALID_CONTRACT under `mocknet` in .sdkt-deployments.json
    let deployments = serde_json::json!({
        "profiles": {
            "mocknet": {
                "token": {
                    "contract_id": VALID_CONTRACT,
                    "wasm_hash": "00".repeat(32),
                    "network": "mocknet",
                    "timestamp": 1
                }
            }
        }
    });
    std::fs::write(
        dir.path().join(".sdkt-deployments.json"),
        serde_json::to_string_pretty(&deployments).unwrap(),
    )
    .unwrap();

    // Pretty mode shows both resolved ID and `(alias @token)`.
    sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args(["call", "@token", "balance", "--network-profile", "mocknet"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "Contract:  {VALID_CONTRACT} (alias @token)"
        )));

    // JSON mode carries resolved ID in `contract` and `alias` field.
    let rpc_url2 = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url2);
    let out = sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args([
            "call",
            "@token",
            "balance",
            "--network-profile",
            "mocknet",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["contract"], VALID_CONTRACT);
    assert_eq!(json["alias"], "token");
}

#[test]
fn call_unknown_alias_fails_before_rpc_naming_alias_and_profile() {
    let dir = tempdir().unwrap();
    // Use an unreachable port — if an RPC call were attempted it would fail with a connection error,
    // not the alias error.
    add_mock_profile(dir.path(), "http://127.0.0.1:1");

    sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args([
            "call",
            "@missing-alias",
            "balance",
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("@missing-alias"))
        .stderr(predicates::str::contains("mocknet"));
}

#[test]
fn call_batch_resolves_deployment_alias_and_rejects_unknown_before_rpc() {
    let dir = tempdir().unwrap();
    let rpc_url = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url);

    let deployments = serde_json::json!({
        "profiles": {
            "mocknet": {
                "token": {
                    "contract_id": VALID_CONTRACT,
                    "wasm_hash": "00".repeat(32),
                    "network": "mocknet",
                    "timestamp": 1
                }
            }
        }
    });
    std::fs::write(
        dir.path().join(".sdkt-deployments.json"),
        serde_json::to_string_pretty(&deployments).unwrap(),
    )
    .unwrap();

    let batch_path = dir.path().join("calls.json");
    std::fs::write(
        &batch_path,
        serde_json::to_string(&serde_json::json!([
            { "function": "balance" }
        ]))
        .unwrap(),
    )
    .unwrap();

    // Pretty mode prints resolved ID + `(alias @token)`.
    sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args([
            "call",
            "@token",
            "--batch",
            batch_path.to_str().unwrap(),
            "--network-profile",
            "mocknet",
            "--format",
            "pretty",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "Contract:  {VALID_CONTRACT} (alias @token)"
        )));

    // Default JSON mode for an alias batch includes `contract`, `alias`, and nested `results`.
    let rpc_url_json = mock_http_server("HTTP/1.1 200 OK\r\n", MOCK_SIM_OK);
    add_mock_profile(dir.path(), &rpc_url_json);
    let json_out = sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args([
            "call",
            "@token",
            "--batch",
            batch_path.to_str().unwrap(),
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(json["contract"], VALID_CONTRACT);
    assert_eq!(json["alias"], "token");
    assert_eq!(json["results"]["balance"], "AAAAAQ==");

    // Unknown alias in batch mode fails before any RPC call.
    add_mock_profile(dir.path(), "http://127.0.0.1:1");
    sdkt_isolated(dir.path())
        .current_dir(dir.path())
        .args([
            "call",
            "@missing-batch",
            "--batch",
            batch_path.to_str().unwrap(),
            "--network-profile",
            "mocknet",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("@missing-batch"))
        .stderr(predicates::str::contains("mocknet"));
}

// ---------- --args-file (#509) ----------

/// Mock server that records the raw request it received.
fn mock_http_server_capturing(
    body: &str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}", addr);
    let response_body = body.to_string();
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let seen_thread = seen.clone();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let mut sock = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut buf = [0u8; 16384];
            let n = sock.read(&mut buf).unwrap_or(0);
            seen_thread
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).to_string());
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = sock.write_all(header.as_bytes());
        }
    });
    thread::sleep(Duration::from_millis(50));
    (url, seen)
}

fn extract_transaction(req: &str) -> String {
    let idx = req.find("\"transaction\"").expect("transaction field");
    let rest = &req[idx + 13..];
    let start = rest.find('"').unwrap() + 1;
    let end = rest[start..].find('"').unwrap();
    rest[start..start + end].to_string()
}

fn run_call_capturing(dir: &std::path::Path, extra: &[&str]) -> String {
    let (rpc_url, seen) = mock_http_server_capturing(MOCK_SIM_OK);
    add_mock_profile(dir, &rpc_url);
    let mut args = vec![
        "call",
        VALID_CONTRACT,
        "set_values",
        "--network-profile",
        "mocknet",
    ];
    args.extend_from_slice(extra);
    sdkt_isolated(dir).args(&args).assert().success();
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1, "exactly one simulation request");
    extract_transaction(&requests[0])
}

#[test]
fn call_args_file_matches_equivalent_argv_and_ordering() {
    // Ordering: --args, then --args-json, then --args-file contents.
    let dir_argv = tempdir().unwrap();
    let argv_tx = run_call_capturing(
        dir_argv.path(),
        &[
            "--args",
            "u32:1",
            "--args-json",
            "[true, 2, [3, 4], \"hello\"]",
        ],
    );

    let dir_file = tempdir().unwrap();
    let args_path = dir_file.path().join("args.json");
    std::fs::write(&args_path, r#"["u32:2", [3, 4], "hello"]"#).unwrap();
    let file_tx = run_call_capturing(
        dir_file.path(),
        &[
            "--args",
            "u32:1",
            "--args-json",
            "[true]",
            "--args-file",
            args_path.to_str().unwrap(),
        ],
    );
    assert_eq!(argv_tx, file_tx, "file call must encode identical args");

    // Multiple files concatenate in flag order.
    let dir_multi = tempdir().unwrap();
    let first = dir_multi.path().join("first.json");
    let second = dir_multi.path().join("second.json");
    std::fs::write(&first, r#"["u32:2", [3, 4]]"#).unwrap();
    std::fs::write(&second, r#"["hello"]"#).unwrap();
    let multi_tx = run_call_capturing(
        dir_multi.path(),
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
        argv_tx, multi_tx,
        "multiple files must concatenate in order"
    );
}

#[test]
fn call_args_file_failure_modes_name_the_file() {
    let dir = tempdir().unwrap();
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
                "call",
                VALID_CONTRACT,
                "set_values",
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
}

#[test]
fn call_help_documents_args_file() {
    let dir = tempdir().unwrap();
    let output = sdkt_isolated(dir.path())
        .args(["call", "--help"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--args-file"), "help: {stdout}");
    assert!(
        stdout.contains("JSON array"),
        "help must document the file format: {stdout}"
    );
}
