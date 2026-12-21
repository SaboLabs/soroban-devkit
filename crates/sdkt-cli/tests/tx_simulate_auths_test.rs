//! CLI integration tests for `sdkt tx simulate --show-auths`.

use assert_cmd::Command;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use stellar_xdr::{
    AccountId, ContractId, Hash, InvokeContractArgs, Limits, PublicKey, ScAddress, ScSymbol, ScVal,
    SorobanAddressCredentials, SorobanAuthorizationEntry, SorobanAuthorizedFunction,
    SorobanAuthorizedInvocation, SorobanCredentials, Uint256, VecM, WriteXdr,
};

fn sdkt() -> Command {
    Command::cargo_bin("sdkt").unwrap()
}

fn sample_envelope_b64() -> String {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("tx.xdr");
    sdkt()
        .args([
            "tx",
            "build",
            "--source",
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
            "--sequence",
            "1",
            "--contract",
            "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
            "--function",
            "hello",
            "--output",
            out.to_str().unwrap(),
        ])
        .assert()
        .success();
    std::fs::read_to_string(out).unwrap().trim().to_string()
}

fn sample_auth_b64() -> String {
    let entry = SorobanAuthorizationEntry {
        credentials: SorobanCredentials::Address(SorobanAddressCredentials {
            address: ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
                [0; 32],
            )))),
            nonce: 7,
            signature_expiration_ledger: 999,
            signature: ScVal::Void,
        }),
        root_invocation: SorobanAuthorizedInvocation {
            function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                contract_address: ScAddress::Contract(ContractId(Hash([0; 32]))),
                function_name: ScSymbol::try_from("transfer").unwrap(),
                args: VecM::default(),
            }),
            sub_invocations: VecM::default(),
        },
    };
    STANDARD.encode(entry.to_xdr(Limits::none()).unwrap())
}

fn mock_simulate_rpc(auths_json: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let auths_arc = Arc::new(auths_json.to_string());

    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut sock = match conn {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut buf = [0u8; 16384];
            let _ = sock.read(&mut buf);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"transactionData":"AAAAAAAAAAAAAAAAAAAD6AAAAAoAAAAKAAAAAAAAAJY=","minResourceFee":"100","results":[{{"xdr":"AAAAAQ==","auth":{auths_arc}}}],"latestLedger":"42","events":[]}}}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
        }
    });

    format!("http://{addr}")
}

#[test]
fn tx_simulate_show_auths_prints_signer_and_without_flag_is_unchanged() {
    let env_b64 = sample_envelope_b64();
    let auth_b64 = sample_auth_b64();
    let auths_json = serde_json::to_string(&vec![auth_b64]).unwrap();
    let rpc_url = mock_simulate_rpc(&auths_json);

    // Without --show-auths: pretty output has no Authorizations section
    let out_default = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_default = String::from_utf8(out_default).unwrap();
    assert!(
        !stdout_default.contains("Authorizations:"),
        "default output must remain unchanged: {stdout_default}"
    );

    // Without --show-auths (JSON): no `authorizations` key
    let out_default_json = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed_default: serde_json::Value = serde_json::from_slice(&out_default_json).unwrap();
    assert!(parsed_default.get("authorizations").is_none());

    // With --show-auths (pretty): prints signer and function
    let out_auths = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--show-auths",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_auths = String::from_utf8(out_auths).unwrap();
    assert!(stdout_auths.contains("Authorizations:"));
    assert!(stdout_auths.contains("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"));
    assert!(stdout_auths.contains("transfer"));
    assert!(stdout_auths.contains("credential=address"));

    // With --show-auths (JSON): includes `authorizations` array
    let out_auths_json = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_url,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--show-auths",
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed_auths: serde_json::Value = serde_json::from_slice(&out_auths_json).unwrap();
    let auths = parsed_auths["authorizations"].as_array().unwrap();
    assert_eq!(auths.len(), 1);
    assert_eq!(
        auths[0]["address"],
        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"
    );
    assert_eq!(auths[0]["function"], "transfer");
    assert_eq!(auths[0]["credential"], "address");
    assert_eq!(auths[0]["subInvocations"], 0);
}

#[test]
fn tx_simulate_show_auths_empty_prints_none_required_and_invalid_xdr_fails_with_op_index() {
    let env_b64 = sample_envelope_b64();

    let rpc_empty = mock_simulate_rpc("[]");
    let out_empty = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_empty,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--show-auths",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout_empty = String::from_utf8(out_empty).unwrap();
    assert!(stdout_empty.contains("Authorizations: none required"));

    let rpc_bad = mock_simulate_rpc(r#"["not-valid-xdr"]"#);
    let out_bad = sdkt()
        .args([
            "tx",
            "simulate",
            "--envelope",
            &env_b64,
            "--rpc-url",
            &rpc_bad,
            "--network-passphrase",
            "Test SDF Network ; September 2015",
            "--show-auths",
        ])
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    let stderr_bad = String::from_utf8(out_bad).unwrap();
    assert!(
        stderr_bad.contains("operation 0"),
        "expected operation index in error: {stderr_bad}"
    );
}
