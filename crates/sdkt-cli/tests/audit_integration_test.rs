use assert_cmd::Command;
use predicates::prelude::*;
use std::io::Write;
use tempfile::TempDir;

fn sdkt() -> Command {
    Command::cargo_bin("sdkt").unwrap()
}

/// Write `content` to `<dir>/contract.rs` and return the path.
fn write_fixture(dir: &TempDir, name: &str, content: &str) -> std::path::PathBuf {
    let p = dir.path().join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(content.as_bytes()).unwrap();
    p
}

#[test]
fn audit_help_documents_gap_c() {
    sdkt()
        .args(["audit", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Static security analysis"))
        .stdout(predicates::str::contains("RULE_ID"));
}

#[test]
fn audit_missing_file_errors() {
    sdkt()
        .args(["audit", "/no/such/contract.rs"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Failed to read source"));
}

#[test]
fn audit_invalid_rust_source_errors() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad_syntax.rs", "fn { not rust code ");
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Failed to parse Rust source"));
}

#[test]
fn audit_flags_privileged_without_auth() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "bad.rs",
        "pub fn mint_token(to: Address) { /* no auth */ }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-001"))
        .stdout(predicates::str::contains("critical"));
}

#[test]
fn audit_clean_source_reports_no_issues() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "ok.rs",
        "pub fn balance_of(who: Address) -> u32 { require_auth(); 0 }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

#[test]
fn audit_disable_rule_suppresses_finding() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", "pub fn mint_token(to: Address) { }\n");
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--disable", "AUTH-001"])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

#[test]
fn audit_json_output_is_valid_report() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", "pub fn initialize(admin: Address) { }\n");
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"rule_id\":\"AUTH-003\""))
        .stdout(predicates::str::contains("\"findings\""));
}

#[test]
fn audit_abi_correlates_initialize_with_contract_exports() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "helper.rs", "pub fn initialize(admin: Address) { }\n");
    let wasm = format!("{}/tests/fixtures/us_new.wasm", env!("CARGO_MANIFEST_DIR"));

    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-003"));

    sdkt()
        .args(["audit", path.to_str().unwrap(), "--abi", &wasm])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "Spec-correlated analysis: enabled",
        ))
        .stdout(predicates::str::contains("AUTH-003").not());
}

#[test]
fn audit_json_reports_whether_analysis_is_spec_correlated() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "helper.rs", "pub fn initialize(admin: Address) { }\n");
    let wasm = format!("{}/tests/fixtures/us_new.wasm", env!("CARGO_MANIFEST_DIR"));

    let source_only = sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .output()
        .expect("run source-only audit JSON");
    assert!(source_only.status.success());
    let source_report: serde_json::Value = serde_json::from_slice(&source_only.stdout).unwrap();
    assert_eq!(source_report["spec_correlated"], false);
    assert!(source_report.get("findings").is_some());
    assert!(source_report.get("summary").is_some());

    let spec_aware = sdkt()
        .args([
            "audit",
            path.to_str().unwrap(),
            "--abi",
            &wasm,
            "--format",
            "json",
        ])
        .output()
        .expect("run spec-aware audit JSON");
    assert!(spec_aware.status.success());
    let spec_report: serde_json::Value = serde_json::from_slice(&spec_aware.stdout).unwrap();
    assert_eq!(spec_report["spec_correlated"], true);
    assert!(spec_report.get("findings").is_some());
    assert!(spec_report.get("summary").is_some());
}

#[test]
fn audit_abi_rejects_unparseable_wasm_clearly() {
    let dir = TempDir::new().unwrap();
    let source = write_fixture(&dir, "source.rs", "pub fn initialize() {}\n");
    let wasm = write_fixture(&dir, "bad.wasm", "not a wasm module");
    sdkt()
        .args([
            "audit",
            source.to_str().unwrap(),
            "--abi",
            wasm.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("Failed to parse ABI WASM"));
}

#[test]
fn audit_abi_sources_are_mutually_exclusive_before_file_reads() {
    sdkt()
        .args([
            "audit",
            "/no/such/source.rs",
            "--abi",
            "/no/such/file.wasm",
            "--abi-contract",
            "C0000000000000000000000000000000000000000000000000000000",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "specify only one of --abi or --abi-contract",
        ));
}

#[test]
fn audit_division_before_multiplication_reports_json_and_can_be_disabled() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "arithmetic.rs",
        "pub fn quote(amount: i128, bps: i128) -> i128 { amount / 10_000 * bps }\n",
    );
    let output = sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .output()
        .expect("run audit JSON");
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["rule_id"] == "MATH-001")
        .expect("MATH-001 finding should be emitted");
    assert_eq!(finding["severity"], "warning");
    assert_eq!(finding["location"], "quote");

    sdkt()
        .args(["audit", path.to_str().unwrap(), "--disable", "MATH-001"])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

#[test]
fn audit_rules_flag_accepted_and_default_unchanged() {
    // `--rules` is additive: providing a valid (existing) path must not change
    // the built-in audit output. temp_dir() always exists on the runner.
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "ok.rs",
        "pub fn balance_of(who: Address) -> u32 { require_auth(); 0 }\n",
    );
    sdkt()
        .args([
            "audit",
            path.to_str().unwrap(),
            "--rules",
            std::env::temp_dir().to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

#[test]
fn audit_rules_missing_path_errors() {
    sdkt()
        .args([
            "audit",
            "/no/such/contract.rs",
            "--rules",
            "/no/such/rule/dir",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("does not exist"));
}

#[test]
fn audit_flags_transfer_without_auth() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "transfer_no_auth.rs",
        "pub fn transfer(from: Address, to: Address, amount: i128) { }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-004"))
        .stdout(predicates::str::contains("critical"));
}

#[test]
fn audit_transfer_with_auth_not_flagged() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "transfer_auth.rs",
        "pub fn transfer(from: Address, to: Address, amount: i128) { require_auth(); }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-004").not());
}

#[test]
fn audit_disable_auth004_suppresses_finding() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "transfer_no_auth.rs",
        "pub fn transfer(from: Address, to: Address, amount: i128) { }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--disable", "AUTH-004"])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

#[cfg(feature = "plugins")]
#[test]
fn audit_example_plugin_rule_fires_with_plugins_feature() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "trigger.rs",
        "pub fn sdkt_example_trigger(admin: Address) { require_auth(); }\n",
    );
    let out = Command::new(env!("CARGO_BIN_EXE_sdkt"))
        .args([
            "audit",
            path.to_str().unwrap(),
            "--rules",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("run sdkt-cli");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("EXAMPLE-001"),
        "example plugin rule should fire"
    );
}

#[test]
fn audit_directory_walks_nested_rust_files() {
    let dir = TempDir::new().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();

    write_fixture(&dir, "bad.rs", "pub fn mint_token(to: Address) { }\n");

    std::fs::write(
        nested.join("transfer.rs"),
        "pub fn transfer(from: Address, to: Address, amount: i128) { }\n",
    )
    .unwrap();

    sdkt()
        .args(["audit", dir.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("bad.rs"))
        .stdout(predicates::str::contains("transfer.rs"))
        .stdout(predicates::str::contains("Aggregate Severity"));
}

#[test]
fn audit_directory_json_contains_per_file_reports_and_summary() {
    let dir = TempDir::new().unwrap();

    write_fixture(&dir, "a.rs", "pub fn mint_token(to: Address) { }\n");
    write_fixture(
        &dir,
        "b.rs",
        "pub fn transfer(from: Address, to: Address, amount: i128) { }\n",
    );

    sdkt()
        .args(["audit", dir.path().to_str().unwrap(), "--format", "json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"files\""))
        .stdout(predicates::str::contains("\"summary\""))
        .stdout(predicates::str::contains("\"file\""))
        .stdout(predicates::str::contains("a.rs"))
        .stdout(predicates::str::contains("b.rs"));
}

#[test]
fn audit_multiple_explicit_files_json_contains_both_files_and_summary() {
    let dir = TempDir::new().unwrap();
    let a = write_fixture(&dir, "a.rs", "pub fn mint_token(to: Address) { }\n");
    let b = write_fixture(
        &dir,
        "b.rs",
        "pub fn transfer(from: Address, to: Address, amount: i128) { }\n",
    );

    let out = sdkt()
        .args([
            "audit",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let v: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON output");
    let files = v["files"].as_array().expect("files array");
    let summary = &v["summary"];

    let a_file = files
        .iter()
        .find(|entry| {
            entry["file"]
                .as_str()
                .and_then(|path| std::path::Path::new(path).file_name())
                .and_then(|name| name.to_str())
                == Some("a.rs")
        })
        .expect("a.rs entry in JSON output");
    let b_file = files
        .iter()
        .find(|entry| {
            entry["file"]
                .as_str()
                .and_then(|path| std::path::Path::new(path).file_name())
                .and_then(|name| name.to_str())
                == Some("b.rs")
        })
        .expect("b.rs entry in JSON output");

    assert!(
        a_file["report"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["rule_id"] == "AUTH-001"),
        "a.rs should contain AUTH-001"
    );
    assert!(
        b_file["report"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["rule_id"] == "AUTH-004"),
        "b.rs should contain AUTH-004"
    );

    let per_file_total: usize = files
        .iter()
        .map(|entry| entry["report"]["summary"]["total"].as_u64().unwrap() as usize)
        .sum();
    let aggregate_total = summary["total"].as_u64().unwrap() as usize;

    assert_eq!(
        per_file_total, aggregate_total,
        "summary totals should reconcile"
    );
}

#[test]
fn audit_directory_continues_after_unparseable_file() {
    let dir = TempDir::new().unwrap();

    write_fixture(&dir, "bad_syntax.rs", "fn { not rust code ");
    write_fixture(&dir, "valid.rs", "pub fn mint_token(to: Address) { }\n");

    sdkt()
        .args(["audit", dir.path().to_str().unwrap(), "--format", "json"])
        .assert()
        .failure()
        .stdout(predicates::str::contains("bad_syntax.rs"))
        .stdout(predicates::str::contains("valid.rs"))
        .stdout(predicates::str::contains("AUDIT-PARSE"));
}

#[test]
fn audit_list_rules_pretty_matches_registry() {
    let all = sdkt_audit::all_rules();
    let expected_header = format!("Available audit rules ({}):", all.len());
    let mut assert = sdkt().args(["audit", "--list-rules"]).assert().success();
    assert = assert.stdout(predicates::str::contains(&expected_header));
    for rule in &all {
        assert = assert.stdout(predicates::str::contains(rule.id()));
        assert = assert.stdout(predicates::str::contains(rule.severity().to_string()));
        assert = assert.stdout(predicates::str::contains(rule.description()));
    }
}

#[test]
fn audit_list_rules_json_shape_and_content() {
    let all = sdkt_audit::all_rules();
    let out = sdkt()
        .args(["audit", "--list-rules", "--format", "json"])
        .output()
        .expect("run sdkt audit --list-rules --format json");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");

    let v: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let arr = v.as_array().expect("JSON array");
    assert_eq!(arr.len(), all.len());

    for (elem, rule) in arr.iter().zip(all.iter()) {
        let obj = elem.as_object().expect("element is an object");
        assert_eq!(obj.len(), 3);
        assert_eq!(obj["id"].as_str().unwrap(), rule.id());
        assert_eq!(
            obj["severity"].as_str().unwrap(),
            rule.severity().to_string()
        );
        assert_eq!(obj["description"].as_str().unwrap(), rule.description());
    }

    let rule_infos: Vec<sdkt_audit::RuleInfo> =
        serde_json::from_str(&stdout).expect("deserializable into RuleInfo");
    assert_eq!(rule_infos.len(), all.len());
    for (info, rule) in rule_infos.iter().zip(all.iter()) {
        assert_eq!(info.id, rule.id());
        assert_eq!(info.severity, rule.severity());
        assert_eq!(info.description, rule.description());
    }
}

#[test]
fn audit_list_rules_deterministic_across_runs() {
    let out1 = sdkt()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run 1");
    let out2 = sdkt()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run 2");
    let out3 = sdkt()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run 3");
    assert_eq!(out1.stdout, out2.stdout);
    assert_eq!(out2.stdout, out3.stdout);

    let json1 = sdkt()
        .args(["audit", "--list-rules", "--format", "json"])
        .output()
        .expect("json run 1");
    let json2 = sdkt()
        .args(["audit", "--list-rules", "--format", "json"])
        .output()
        .expect("json run 2");
    assert_eq!(json1.stdout, json2.stdout);
}

#[test]
fn audit_list_rules_disable_flag_unaffected() {
    let base_out = sdkt()
        .args(["audit", "--list-rules"])
        .output()
        .expect("run base");
    let disable_out = sdkt()
        .args(["audit", "--list-rules", "--disable", "AUTH-001"])
        .output()
        .expect("run with disable");
    assert_eq!(base_out.stdout, disable_out.stdout);

    let base_json = sdkt()
        .args(["audit", "--list-rules", "--format", "json"])
        .output()
        .expect("run base json");
    let disable_json = sdkt()
        .args([
            "audit",
            "--list-rules",
            "--disable",
            "AUTH-001",
            "--format",
            "json",
        ])
        .output()
        .expect("run disable json");
    assert_eq!(base_json.stdout, disable_json.stdout);
}

#[test]
fn audit_list_rules_without_path_succeeds() {
    sdkt()
        .args(["audit", "--list-rules"])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-001"));
}

#[test]
fn audit_list_rules_ignores_dummy_path() {
    sdkt()
        .args(["audit", "--list-rules", "/path/that/does/not/exist.rs"])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-001"));
}

#[test]
fn audit_missing_path_fails_when_list_rules_not_specified() {
    sdkt()
        .args(["audit"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicates::str::contains("PATH"));
}

// ── Issue #311: severity follows behavior, not the name alone ──────────────

/// A read-only accessor whose name matches a privileged substring must not be
/// reported at `critical` (pre-change it was; that is the false positive).
#[test]
fn audit_read_only_accessor_is_not_critical() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "getter.rs",
        "pub fn admin_balance(env: Env) -> i128 { env.storage().instance().get(&K).unwrap() }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"rule_id\":\"AUTH-001\""))
        .stdout(predicates::str::contains("\"severity\":\"info\""))
        .stdout(predicates::str::contains("\"critical\":0"));
}

/// An unguarded privileged setter on a contract entrypoint must be reported at
/// `critical` (pre-change it was invisible; that is the false negative).
#[test]
fn audit_unguarded_privileged_setter_is_critical() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "setter.rs",
        "#[contractimpl]\nimpl Admin {\n    pub fn set_owner(env: Env, new_owner: Address) { env.storage().instance().set(&K, &new_owner); }\n}\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"rule_id\":\"AUTH-001\""))
        .stdout(predicates::str::contains("\"severity\":\"critical\""));
}

/// A guarded privileged setter stays clean.
#[test]
fn audit_guarded_privileged_setter_is_clean() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "guarded.rs",
        "#[contractimpl]\nimpl Admin {\n    pub fn set_owner(env: Env, who: Address, new_owner: Address) { who.require_auth(); env.storage().instance().set(&K, &new_owner); }\n}\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

/// A privileged-named internal helper (not a `#[contractimpl]` method) is not
/// reachable by external callers, so it must not be reported at `critical`.
#[test]
fn audit_internal_helper_is_not_critical() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "helper.rs",
        "fn burn_shares(env: &Env, from: &Address, amount: i128) { env.storage().instance().set(&K, &amount); }\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"rule_id\":\"AUTH-001\""))
        .stdout(predicates::str::contains("\"severity\":\"info\""))
        .stdout(predicates::str::contains("\"critical\":0"));
}

/// SARIF output agrees with the pretty output for the demoted case: the
/// read-only accessor lands at `note` level, not `error`.
#[test]
fn audit_read_only_accessor_sarif_is_note_not_error() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "getter.rs",
        "#[contractimpl]\nimpl Admin {\n    pub fn admin_balance(env: Env) -> i128 { 0 }\n}\n",
    );
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "sarif"])
        .assert()
        .success()
        .stdout(predicates::str::contains("\"level\":\"note\""))
        .stdout(predicates::str::contains("AUTH-001"));
}
// ── Issue #298: opt-in severity gate (--fail-on) ─────────────────────────

const UNGUARDED_MINTER: &str = "#[contractimpl]\nimpl Token {\n    pub fn mint(env: Env, to: Address) { env.storage().instance().set(&K, &to); }\n}\n";
const WARNING_ONLY: &str = "#[contractimpl]\nimpl Token {\n    pub fn do_swap(env: Env, a: i128, b: i128) -> i128 { let x = a / b; x * 2 }\n}\n";
const INFO_ONLY: &str =
    "#[contractimpl]\nimpl Admin {\n    pub fn admin_balance(env: Env) -> i128 { 0 }\n}\n";
const CLEAN: &str = "#[contractimpl]\nimpl Token {\n    pub fn balance_of(env: Env, who: Address) -> i128 { who.require_auth(); 0 }\n}\n";

/// Without --fail-on, findings exit 0: the default behavior is unchanged.
#[test]
fn audit_fail_on_absent_exits_zero_on_findings() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success();
}

/// --fail-on critical fails when a critical finding exists.
#[test]
fn audit_fail_on_critical_fails_on_critical() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "critical"])
        .assert()
        .failure()
        .code(1);
}

/// --fail-on critical passes when only lower-severity findings exist.
#[test]
fn audit_fail_on_critical_passes_on_warnings_only() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "warn.rs", WARNING_ONLY);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "critical"])
        .assert()
        .success();
}

/// --fail-on warning fails when a warning-level finding exists.
#[test]
fn audit_fail_on_warning_fails_on_warning() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "warn.rs", WARNING_ONLY);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "warning"])
        .assert()
        .failure()
        .code(1);
}

/// --fail-on info fails on any finding, including demoted accessors.
#[test]
fn audit_fail_on_info_fails_on_any_finding() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "getter.rs", INFO_ONLY);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "info"])
        .assert()
        .failure()
        .code(1);
}

/// --fail-on passes on a clean report.
#[test]
fn audit_fail_on_passes_on_clean_report() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "ok.rs", CLEAN);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "info"])
        .assert()
        .success();
}

/// An invalid --fail-on level is a usage error (exit 2) validated before any
/// analysis runs, so no report is printed.
#[test]
fn audit_fail_on_invalid_level_is_usage_error() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "ok.rs", "pub fn f() {}\n");
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "bogus"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicates::str::contains("invalid --fail-on value"));
}

/// The level is matched case-insensitively.
#[test]
fn audit_fail_on_level_is_case_insensitive() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "CRITICAL"])
        .assert()
        .failure()
        .code(1);
}

/// With --fail-on, the full pretty report is still emitted before the non-zero
/// exit, so CI logs keep their evidence.
#[test]
fn audit_fail_on_emits_pretty_report_before_failing() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args(["audit", path.to_str().unwrap(), "--fail-on", "critical"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicates::str::contains("AUTH-001"))
        .stdout(predicates::str::contains("critical"));
}

/// Same for JSON: a complete document on stdout before exit 1.
#[test]
fn audit_fail_on_emits_json_report_before_failing() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args([
            "audit",
            path.to_str().unwrap(),
            "--fail-on",
            "critical",
            "--format",
            "json",
        ])
        .assert()
        .failure()
        .code(1)
        .stdout(predicates::str::contains("\"rule_id\":\"AUTH-001\""))
        .stdout(predicates::str::contains("\"summary\""));
}

/// Same for SARIF: a complete document on stdout before exit 1.
#[test]
fn audit_fail_on_emits_sarif_report_before_failing() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args([
            "audit",
            path.to_str().unwrap(),
            "--fail-on",
            "critical",
            "--format",
            "sarif",
        ])
        .assert()
        .failure()
        .code(1)
        .stdout(predicates::str::contains("\"version\":\"2.1.0\""))
        .stdout(predicates::str::contains("AUTH-001"));
}

/// Directory inputs use the aggregate summary for the same mapping.
#[test]
fn audit_fail_on_directory_uses_aggregate_summary() {
    let dir = TempDir::new().unwrap();
    write_fixture(&dir, "bad.rs", UNGUARDED_MINTER);
    sdkt()
        .args([
            "audit",
            dir.path().to_str().unwrap(),
            "--fail-on",
            "critical",
        ])
        .assert()
        .code(1)
        .stdout(predicates::str::contains("AUTH-001"));
    // A warnings-only directory passes a critical gate.
    let clean_dir = TempDir::new().unwrap();
    write_fixture(&clean_dir, "warn.rs", WARNING_ONLY);
    sdkt()
        .args([
            "audit",
            clean_dir.path().to_str().unwrap(),
            "--fail-on",
            "critical",
        ])
        .assert()
        .success();
}

// Issue #309: functions inside `mod` blocks must be scanned exactly like
// top-level functions, with findings located by their qualified path.

const MOD_ONLY: &str =
    "pub mod inner {\n    pub fn initialize(admin: u32) {}\n    pub fn mint_token(to: u32) {}\n}\n";
const TOP_LEVEL_SAME_FNS: &str =
    "pub fn initialize(admin: u32) {}\npub fn mint_token(to: u32) {}\n";
const MOD_IN_MOD: &str =
    "pub mod outer {\n    pub mod deep {\n        pub fn initialize(admin: u32) {}\n    }\n}\n";
const MOD_WITH_IMPL: &str = "pub mod inner {\n    pub struct Vault;\n    #[contractimpl]\n    impl Vault {\n        pub fn mint_token(&self, to: u32) {}\n    }\n}\n";
const EXTERNAL_MOD_AND_USE: &str =
    "mod other;\npub use other::mint_token;\npub fn balance_of(who: u32) -> u32 { 0 }\n";

/// Run `sdkt audit <path> --format json` and return stdout.
fn audit_json_stdout(path: &std::path::Path) -> String {
    let output = sdkt()
        .args(["audit", path.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "audit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn count_rule(json: &str, rule_id: &str) -> usize {
    json.matches(&format!("\"rule_id\":\"{rule_id}\"")).count()
}

#[test]
fn audit_mod_functions_report_same_findings_as_top_level() {
    let dir = TempDir::new().unwrap();
    let mod_path = write_fixture(&dir, "mod_only.rs", MOD_ONLY);
    let top_path = write_fixture(&dir, "top.rs", TOP_LEVEL_SAME_FNS);

    let mod_json = audit_json_stdout(&mod_path);
    let top_json = audit_json_stdout(&top_path);

    // Identical findings modulo the qualified location prefix: the same two
    // privileged functions yield AUTH-001 x2 and AUTH-003 x1 either way.
    for rule_id in ["AUTH-001", "AUTH-003"] {
        assert_eq!(
            count_rule(&mod_json, rule_id),
            count_rule(&top_json, rule_id),
            "rule {rule_id} count differs between mod and top-level shape"
        );
    }
    assert_eq!(count_rule(&mod_json, "AUTH-001"), 2);
    assert_eq!(count_rule(&mod_json, "AUTH-003"), 1);

    // Findings name the module they came from.
    assert!(mod_json.contains("\"location\":\"inner::initialize\""));
    assert!(mod_json.contains("\"location\":\"inner::mint_token\""));
    assert!(top_json.contains("\"location\":\"initialize\""));
    assert!(top_json.contains("\"location\":\"mint_token\""));
}

#[test]
fn audit_mod_in_mod_scanned_with_qualified_location() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "deep.rs", MOD_IN_MOD);
    let json = audit_json_stdout(&path);
    assert_eq!(count_rule(&json, "AUTH-003"), 1);
    assert!(json.contains("\"location\":\"outer::deep::initialize\""));
}

#[test]
fn audit_mod_containing_impl_block_scanned() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "vault.rs", MOD_WITH_IMPL);
    let json = audit_json_stdout(&path);
    assert_eq!(count_rule(&json, "AUTH-001"), 1);
    assert!(json.contains("\"location\":\"inner::Vault::mint_token\""));
}

#[test]
fn audit_mod_transfer_triggers_auth004_with_qualified_location() {
    // Locks the AUTH-004 name handling in rules.rs: a transfer-style
    // function inside a module must be treated exactly like a top-level
    // `transfer` (same rule, same severity), located by qualified path.
    let dir = TempDir::new().unwrap();
    let path = write_fixture(
        &dir,
        "transfer.rs",
        "pub mod inner {\n    pub fn transfer(from: u32, to: u32) {}\n}\n",
    );
    let json = audit_json_stdout(&path);
    assert_eq!(count_rule(&json, "AUTH-004"), 1);
    assert!(json.contains("\"location\":\"inner::transfer\""));
}

#[test]
fn audit_external_mod_declaration_and_use_not_followed() {
    let dir = TempDir::new().unwrap();
    let path = write_fixture(&dir, "external.rs", EXTERNAL_MOD_AND_USE);
    sdkt()
        .args(["audit", path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicates::str::contains("No issues found."));
}

// ── Baseline reports and new-findings-only gating ──────────────────────────

#[test]
fn audit_save_baseline_persists_documented_format() {
    let dir = TempDir::new().unwrap();
    let contract = write_fixture(&dir, "token.rs", UNGUARDED_MINTER);
    let baseline = dir.path().join("audit-baseline.json");

    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--save-baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Report saved"));

    assert!(baseline.exists(), "baseline file should be created");
    let raw = std::fs::read_to_string(&baseline).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).expect("valid baseline JSON");
    assert!(v["sdkt_version"].is_string());
    assert!(v["rules"].is_array());
    assert!(!v["rules"].as_array().unwrap().is_empty());
    assert_eq!(v["findings"].as_array().unwrap().len(), 1);
    assert_eq!(v["findings"][0]["rule_id"], "AUTH-001");
    assert_eq!(v["summary"]["total"], 1);
}

#[test]
fn audit_baseline_identical_and_subset_exit_zero_new_violation_exits_nonzero() {
    let dir = TempDir::new().unwrap();
    let contract = write_fixture(
        &dir,
        "token.rs",
        "#[contractimpl]\nimpl Token {\n    pub fn mint(env: Env, to: Address) { env.storage().instance().set(&K, &to); }\n    pub fn quote(env: Env, a: i128, b: i128) -> i128 { a / 10_000 * b }\n}\n",
    );
    let baseline = dir.path().join("audit-baseline.json");

    // 1. Save baseline with 2 known findings (AUTH-001 + MATH-001).
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--save-baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success();

    // 2. Identical findings against baseline -> exit 0 (ratchet case).
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Baseline: 2 known findings"))
        .stdout(predicates::str::contains("New findings: 0"))
        .stdout(predicates::str::contains("Resolved: 0"));

    // 3. Resolve one violation (subset of baseline) -> exit 0 and reports Resolved: 1.
    std::fs::write(
        &contract,
        "#[contractimpl]\nimpl Token {\n    pub fn mint(env: Env, to: Address) { env.storage().instance().set(&K, &to); }\n}\n",
    )
    .unwrap();
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("Baseline: 2 known findings"))
        .stdout(predicates::str::contains("New findings: 0"))
        .stdout(predicates::str::contains("Resolved: 1"));

    // 4. Introduce a new violation (AUTH-003 on initialize_admin) -> exit non-zero and names it.
    std::fs::write(
        &contract,
        "#[contractimpl]\nimpl Token {\n    pub fn mint(env: Env, to: Address) { env.storage().instance().set(&K, &to); }\n    pub fn initialize_admin(env: Env, admin: Address) { env.storage().instance().set(&K, &admin); }\n}\n",
    )
    .unwrap();
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .code(1)
        .stdout(predicates::str::contains("Baseline: 2 known findings"))
        .stdout(predicates::str::contains("New findings:"))
        .stdout(predicates::str::contains("AUTH-003"))
        .stdout(predicates::str::contains("initialize_admin"));
}

#[test]
fn audit_baseline_json_output_reports_new_and_resolved() {
    let dir = TempDir::new().unwrap();
    let contract = write_fixture(&dir, "token.rs", UNGUARDED_MINTER);
    let baseline = dir.path().join("audit-baseline.json");

    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--save-baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success();

    // Introduce a new finding and resolve the old one
    std::fs::write(
        &contract,
        "#[contractimpl]\nimpl Token {\n    pub fn initialize_admin(env: Env, admin: Address) { env.storage().instance().set(&K, &admin); }\n}\n",
    )
    .unwrap();

    let out = sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .failure()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let v: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON");
    assert_eq!(v["baseline_total"], 1);
    let new_findings = v["new_findings"].as_array().expect("new_findings array");
    assert!(new_findings.iter().any(|f| f["rule_id"] == "AUTH-003"));
    let resolved = v["resolved_findings"]
        .as_array()
        .expect("resolved_findings array");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["rule_id"], "AUTH-001");
}

#[test]
fn audit_stale_ruleset_or_version_baseline_triggers_warning() {
    let dir = TempDir::new().unwrap();
    let contract = write_fixture(&dir, "token.rs", UNGUARDED_MINTER);
    let baseline = dir.path().join("audit-baseline.json");

    // Save baseline with all rules enabled
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--save-baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success();

    // Running against the baseline with a different active rule set (--disable MOVE-001)
    // must trigger a stale rule-set warning while still exiting 0 when no new findings exist.
    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--disable",
            "MOVE-001",
        ])
        .assert()
        .success()
        .stderr(predicates::str::contains("Warning:"))
        .stderr(predicates::str::contains("stale baseline"))
        .stderr(predicates::str::contains("rule set changed"));

    // Modify the saved baseline's sdkt_version to simulate a stale version
    let raw = std::fs::read_to_string(&baseline).unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    doc["sdkt_version"] = serde_json::Value::String("0.0.1-old".to_string());
    std::fs::write(&baseline, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    sdkt()
        .args([
            "audit",
            contract.to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stderr(predicates::str::contains("Warning:"))
        .stderr(predicates::str::contains("stale baseline"))
        .stderr(predicates::str::contains("0.0.1-old"));
}

#[test]
fn audit_baseline_multi_file_and_duplicate_counting() {
    let dir = TempDir::new().unwrap();
    let _file_a = write_fixture(&dir, "a.rs", UNGUARDED_MINTER);
    let baseline = dir.path().join("audit-baseline.json");

    // 1. Save baseline for directory containing a.rs (multi-file mode by directory input)
    sdkt()
        .args([
            "audit",
            dir.path().to_str().unwrap(),
            "--save-baseline",
            baseline.to_str().unwrap(),
        ])
        .assert()
        .success();

    // 2. Add b.rs with identical finding into the same directory
    let _file_b = write_fixture(&dir, "b.rs", UNGUARDED_MINTER);

    // 3. Audit directory with --baseline:
    // a.rs is unchanged, b.rs is a new finding (even though rule_id, message, location are identical!)
    let out = sdkt()
        .args([
            "audit",
            dir.path().to_str().unwrap(),
            "--baseline",
            baseline.to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .failure()
        .code(1)
        .get_output()
        .stdout
        .clone();

    let v: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON");
    assert_eq!(v["baseline_total"], 1);
    let new_findings = v["new_findings"].as_array().expect("new_findings");
    assert_eq!(new_findings.len(), 1);
    let new_file = new_findings[0]["file"].as_str().expect("file present");
    assert!(
        new_file.contains("b.rs"),
        "new finding should come from b.rs, got: {new_file}"
    );

    let unchanged = v["unchanged_findings"]
        .as_array()
        .expect("unchanged_findings");
    assert_eq!(unchanged.len(), 1);
    let unchanged_file = unchanged[0]["file"].as_str().expect("file present");
    assert!(
        unchanged_file.contains("a.rs"),
        "unchanged finding should come from a.rs, got: {unchanged_file}"
    );
}

// ── Issue #528: `sdkt audit --explain <RULE_ID>` ────────────────────────────

#[test]
fn audit_explain_math001_prints_full_section() {
    let out = sdkt()
        .args(["audit", "--explain", "MATH-001"])
        .output()
        .expect("run sdkt audit --explain MATH-001");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    for needle in [
        "MATH-001",
        "warning",
        "Division before multiplication may truncate numeric precision",
        "Flags:",
        "Example (vulnerable):",
        "amount / 10_000 * fee_bps",
        "Example (fixed):",
        "amount * fee_bps / 10_000",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in:\n{stdout}");
    }
    // The vulnerable example is shown before the fixed one.
    assert!(
        stdout.find("amount / 10_000 * fee_bps").unwrap()
            < stdout.find("amount * fee_bps / 10_000").unwrap()
    );
}

#[test]
fn audit_explain_accepts_a_path_and_ignores_it() {
    sdkt()
        .args(["audit", "contract.rs", "--explain", "AUTH-001"])
        .assert()
        .success()
        .stdout(predicates::str::contains("AUTH-001"))
        .stdout(predicates::str::contains("Example (fixed):"))
        .stdout(predicates::str::contains("admin.require_auth()"));
}

#[test]
fn audit_explain_json_is_one_object_with_documented_fields() {
    let out = sdkt()
        .args(["audit", "--explain", "AUTH-001", "--format", "json"])
        .output()
        .expect("run sdkt audit --explain AUTH-001 --format json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    let obj = v.as_object().expect("JSON object, not array");
    assert_eq!(obj["id"].as_str().unwrap(), "AUTH-001");
    assert_eq!(obj["severity"].as_str().unwrap(), "critical");
    assert_eq!(
        obj["description"].as_str().unwrap(),
        "Privileged/admin function must call require_auth()"
    );
    for field in ["flags", "example_vulnerable", "example_fixed"] {
        let text = obj[field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} is a string"));
        assert!(!text.trim().is_empty(), "{field} must be non-empty");
        assert_ne!(text, "not documented", "{field} must be documented");
    }
    assert_ne!(obj["example_vulnerable"], obj["example_fixed"]);
    assert!(obj["example_fixed"]
        .as_str()
        .unwrap()
        .contains("require_auth()"));
    assert!(!obj["example_vulnerable"]
        .as_str()
        .unwrap()
        .contains("require_auth()"));
}

#[test]
fn audit_explain_unknown_rule_exits_nonzero_and_lists_valid_ids() {
    let out = sdkt()
        .args(["audit", "--explain", "NOPE-000"])
        .output()
        .expect("run sdkt audit --explain NOPE-000");
    assert!(!out.status.success(), "unknown rule id must exit non-zero");
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    assert!(stderr.contains("NOPE-000"), "names the id: {stderr}");
    for rule in sdkt_audit::all_rules() {
        assert!(
            stderr.contains(rule.id()),
            "lists valid id {}: {stderr}",
            rule.id()
        );
    }
}

#[test]
fn audit_explain_with_sarif_format_is_rejected() {
    sdkt()
        .args(["audit", "--explain", "MATH-001", "--format", "sarif"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("--format sarif"))
        .stderr(predicates::str::contains("--explain"));
}
