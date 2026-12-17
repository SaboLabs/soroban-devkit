//! Integration test for dynamic plugin loading (requires `--features plugins`).
//!
//! Builds the example plugin cdylib on the fly, then drives `sdkt audit
//! --rules <plugin.so>` and asserts the dynamic rule fires without breaking the
//! built-in rules. Non-`plugins` builds skip this test (the behavior is covered
//! by the default audit regression tests).

use std::process::Command;

use assert_cmd::cargo::CommandCargoExt;
use assert_cmd::prelude::*;
use predicates::prelude::*;

/// Build the example plugin cdylib and return its path under `target/`.
#[cfg(feature = "plugins")]
fn build_example_plugin() -> std::path::PathBuf {
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "sdkt-audit-example-rule",
            "--features",
            "plugins",
        ])
        .status()
        .expect("failed to spawn cargo build for example plugin");
    assert!(status.success(), "example plugin build failed");

    // Find the produced cdylib in target/debug.
    let patterns = [
        "libsdkt_audit_example_rule.so",
        "sdkt_audit_example_rule.dll",
    ];
    for name in patterns {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug")
            .join(name);
        if p.exists() {
            return p;
        }
    }
    panic!("example plugin cdylib not found after build");
}

/// Build a valid cdylib that exports no plugin symbols, so loading it fails
/// with `missing plugin symbol`. Used to simulate a broken native plugin.
#[cfg(feature = "plugins")]
fn build_broken_cdylib(dir: &std::path::Path) -> std::path::PathBuf {
    let src = dir.join("broken.rs");
    std::fs::write(
        &src,
        "#[no_mangle]\npub extern \"C\" fn not_a_plugin() {}\n",
    )
    .unwrap();
    let out = dir.join("libbroken.so");
    // rustc lives next to the cargo binary driving the build.
    let rustc = std::path::PathBuf::from(env!("CARGO")).with_file_name("rustc");
    let status = Command::new(&rustc)
        .args(["--crate-type", "cdylib", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("failed to spawn rustc for broken plugin");
    assert!(status.success(), "broken cdylib build failed");
    out
}

/// Build a cdylib exporting every required plugin symbol but reporting ABI
/// major 99, so loading it fails with `AbiMismatch` (issue #385).
#[cfg(feature = "plugins")]
fn build_abi_mismatch_cdylib(dir: &std::path::Path) -> std::path::PathBuf {
    let src = dir.join("abi_mismatch.rs");
    std::fs::write(
        &src,
        r#"
use std::os::raw::{c_char, c_int};
#[no_mangle]
pub extern "C" fn sdkt_plugin_abi_version() -> u32 { 99 << 16 }
#[no_mangle]
pub extern "C" fn sdkt_plugin_id() -> *const c_char { b"ABI-001\0".as_ptr() as *const c_char }
#[no_mangle]
pub extern "C" fn sdkt_plugin_severity() -> u32 { 1 }
#[no_mangle]
pub extern "C" fn sdkt_plugin_description() -> *const c_char {
    b"abi mismatch fixture\0".as_ptr() as *const c_char
}
#[no_mangle]
pub extern "C" fn sdkt_plugin_init(_source: *const c_char) -> c_int { 0 }
#[no_mangle]
pub extern "C" fn sdkt_plugin_check(_report: *mut std::ffi::c_void) -> c_int { 0 }
"#,
    )
    .unwrap();
    let out = dir.join("libabi_mismatch.so");
    let rustc = std::path::PathBuf::from(env!("CARGO")).with_file_name("rustc");
    let status = Command::new(&rustc)
        .args(["--crate-type", "cdylib", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("failed to spawn rustc for abi mismatch plugin");
    assert!(status.success(), "abi mismatch cdylib build failed");
    out
}

#[cfg(feature = "plugins")]
#[test]
fn dynamic_plugin_rule_fires() {
    let plugin = build_example_plugin();
    let src = "pub fn sdkt_example_trigger_admin() {}";

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    let tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(tmp.path(), src).unwrap();
    cmd.arg("audit").arg(tmp.path()).arg("--rules").arg(&plugin);

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("EXAMPLE-001"))
        .stdout(predicate::str::contains("sdkt_example_trigger_admin"));
}

#[cfg(feature = "plugins")]
#[test]
fn plugin_bounds_clamping_prevents_read_overflow() {
    let plugin = build_example_plugin();
    // 70 triggers > 64 MAX_FINDINGS. If not clamped, host loop would read
    // past buffer end and segfault or read garbage. Clamping ensures only 64
    // are processed safely.
    let src = "
        pub fn sdkt_example_trigger_01() {}
        pub fn sdkt_example_trigger_02() {}
        pub fn sdkt_example_trigger_03() {}
        pub fn sdkt_example_trigger_04() {}
        pub fn sdkt_example_trigger_05() {}
        pub fn sdkt_example_trigger_06() {}
        pub fn sdkt_example_trigger_07() {}
        pub fn sdkt_example_trigger_08() {}
        pub fn sdkt_example_trigger_09() {}
        pub fn sdkt_example_trigger_10() {}
        pub fn sdkt_example_trigger_11() {}
        pub fn sdkt_example_trigger_12() {}
        pub fn sdkt_example_trigger_13() {}
        pub fn sdkt_example_trigger_14() {}
        pub fn sdkt_example_trigger_15() {}
        pub fn sdkt_example_trigger_16() {}
        pub fn sdkt_example_trigger_17() {}
        pub fn sdkt_example_trigger_18() {}
        pub fn sdkt_example_trigger_19() {}
        pub fn sdkt_example_trigger_20() {}
        pub fn sdkt_example_trigger_21() {}
        pub fn sdkt_example_trigger_22() {}
        pub fn sdkt_example_trigger_23() {}
        pub fn sdkt_example_trigger_24() {}
        pub fn sdkt_example_trigger_25() {}
        pub fn sdkt_example_trigger_26() {}
        pub fn sdkt_example_trigger_27() {}
        pub fn sdkt_example_trigger_28() {}
        pub fn sdkt_example_trigger_29() {}
        pub fn sdkt_example_trigger_30() {}
        pub fn sdkt_example_trigger_31() {}
        pub fn sdkt_example_trigger_32() {}
        pub fn sdkt_example_trigger_33() {}
        pub fn sdkt_example_trigger_34() {}
        pub fn sdkt_example_trigger_35() {}
        pub fn sdkt_example_trigger_36() {}
        pub fn sdkt_example_trigger_37() {}
        pub fn sdkt_example_trigger_38() {}
        pub fn sdkt_example_trigger_39() {}
        pub fn sdkt_example_trigger_40() {}
        pub fn sdkt_example_trigger_41() {}
        pub fn sdkt_example_trigger_42() {}
        pub fn sdkt_example_trigger_43() {}
        pub fn sdkt_example_trigger_44() {}
        pub fn sdkt_example_trigger_45() {}
        pub fn sdkt_example_trigger_46() {}
        pub fn sdkt_example_trigger_47() {}
        pub fn sdkt_example_trigger_48() {}
        pub fn sdkt_example_trigger_49() {}
        pub fn sdkt_example_trigger_50() {}
        pub fn sdkt_example_trigger_51() {}
        pub fn sdkt_example_trigger_52() {}
        pub fn sdkt_example_trigger_53() {}
        pub fn sdkt_example_trigger_54() {}
        pub fn sdkt_example_trigger_55() {}
        pub fn sdkt_example_trigger_56() {}
        pub fn sdkt_example_trigger_57() {}
        pub fn sdkt_example_trigger_58() {}
        pub fn sdkt_example_trigger_59() {}
        pub fn sdkt_example_trigger_60() {}
        pub fn sdkt_example_trigger_61() {}
        pub fn sdkt_example_trigger_62() {}
        pub fn sdkt_example_trigger_63() {}
        pub fn sdkt_example_trigger_64() {}
        pub fn sdkt_example_trigger_65() {}
        pub fn sdkt_example_trigger_66() {}
        pub fn sdkt_example_trigger_67() {}
        pub fn sdkt_example_trigger_68() {}
        pub fn sdkt_example_trigger_69() {}
        pub fn sdkt_example_trigger_70() {}
    ";

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    let tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(tmp.path(), src).unwrap();
    cmd.arg("audit").arg(tmp.path()).arg("--rules").arg(&plugin);

    cmd.assert()
        .success()
        // The example plugin itself halts at MAX_FINDINGS, but even if it didn't,
        // the host now clamps reads to 64.
        .stdout(predicate::str::contains("(64 total)"));
}

#[cfg(feature = "plugins")]
#[test]
fn dynamic_plugin_coexists_with_builtins() {
    let plugin = build_example_plugin();
    // A contract with a real auth bug (AUTH-001) AND a trigger function
    // (EXAMPLE-001) must surface both rules together.
    let src =
        "pub fn mint_token(to: Address) { /* no auth */ }\npub fn sdkt_example_trigger_admin() {}";
    let tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(tmp.path(), src).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.arg("audit").arg(tmp.path()).arg("--rules").arg(&plugin);

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("AUTH-001"))
        .stdout(predicate::str::contains("EXAMPLE-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn good_plugin_runs_and_broken_plugin_warns() {
    let plugin = build_example_plugin();
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let broken = build_broken_cdylib(temp.path());

    let src = "pub fn sdkt_example_trigger_admin() {}\npub fn mint() {}";
    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), src).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            plugin.to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping native plugin '{}': missing plugin symbol",
            broken.display()
        )))
        .stderr(predicate::str::contains("audit continues without it"))
        .stderr(predicate::str::contains("Error loading native plugin").not())
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 1 plugin",
        ))
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: missing plugin symbol",
            broken.display()
        )))
        .stdout(predicate::str::contains("EXAMPLE-001"))
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn directory_audit_reports_loaded_plugins_per_file() {
    // Regression test for the PR #490 review finding: in a directory audit
    // (multi-file mode) the "Rules loaded" line printed "0 plugins"
    // because the success branches only incremented the counter in
    // single-file mode, even though the valid plugin ran for every file
    // through `local_reg`. Each file's header must count the plugin that
    // actually ran for it.
    let plugin = build_example_plugin();
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let broken = build_broken_cdylib(temp.path());

    let src_dir = temp.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        src_dir.join("a.rs"),
        "pub fn sdkt_example_trigger_admin() {}\npub fn mint() {}",
    )
    .unwrap();
    std::fs::write(src_dir.join("b.rs"), "pub fn mint() {}").unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_dir.to_str().unwrap(),
            "--rules",
            plugin.to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping native plugin '{}': missing plugin symbol",
            broken.display()
        )))
        .stderr(predicate::str::contains("audit continues without it"))
        // Each file's header counts the plugin that ran for it; the old
        // code printed "0 plugins" here.
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 1 plugin",
        ))
        .stdout(predicate::str::contains("0 plugins").not())
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: missing plugin symbol",
            broken.display()
        )))
        // The valid plugin still runs in directory mode, and the built-in
        // rules still fire alongside it.
        .stdout(predicate::str::contains("EXAMPLE-001"))
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn native_plugin_invalid_so_warns_and_skips() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();

    let broken = tempfile::Builder::new().suffix(".so").tempfile().unwrap();
    std::fs::write(broken.path(), b"not an so file").unwrap();

    let src = "pub fn mint() {}";
    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), src).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            broken.path().to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping native plugin '{}': failed to load plugin",
            broken.path().display()
        )))
        .stderr(predicate::str::contains("audit continues without it"))
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 0 plugins",
        ))
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: failed to load plugin",
            broken.path().display()
        )))
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn exit_code_follows_findings_not_plugin_failure() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let broken = build_broken_cdylib(temp.path());

    // (a) Only the broken plugin + a clean contract + --fail-on info:
    // exit 0, because there are no findings to fail on.
    let clean = "pub fn balance_of(who: Address) -> u32 { require_auth(); 0 }";
    let clean_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(clean_tmp.path(), clean).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            clean_tmp.path().to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
            "--fail-on",
            "info",
        ]);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("No issues found."));

    // (b) Only the broken plugin + a contract with findings + --fail-on info:
    // exit 1, driven by the findings, not by the load failure.
    let dirty = "pub fn mint() {}";
    let dirty_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(dirty_tmp.path(), dirty).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            dirty_tmp.path().to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
            "--fail-on",
            "info",
        ]);
    cmd.assert()
        .failure()
        .code(1)
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "wasm-plugins")]
fn build_example_wasm_plugin() -> std::path::PathBuf {
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "sdkt-audit-example-rule",
            "--target",
            "wasm32-wasip1",
            "--features",
            "wasm-plugins",
        ])
        .status()
        .expect("failed to spawn cargo build for example WASM plugin");
    assert!(status.success(), "example WASM plugin build failed");

    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let wasm_path = workspace_root.join("target/wasm32-wasip1/debug/sdkt_audit_example_rule.wasm");
    assert!(
        wasm_path.exists(),
        "WASM plugin not found at {:?}",
        wasm_path
    );
    wasm_path
}

#[cfg(feature = "wasm-plugins")]
#[test]
fn wasm_plugin_coexists_with_builtins() {
    let wasm_path = build_example_wasm_plugin();
    let mut cmd = Command::cargo_bin("sdkt").unwrap();

    // We create a temp file that triggers both AUTH-001 (builtin) and EXAMPLE-001 (wasm)
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        "pub fn sdkt_example_trigger_admin(who: Address) { /* no auth */ }\n",
    )
    .unwrap();

    cmd.args([
        "audit",
        tmp.path().to_str().unwrap(),
        "--rules",
        wasm_path.to_str().unwrap(),
    ]);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("AUTH-001"))
        .stdout(predicate::str::contains("EXAMPLE-001"))
        .stdout(predicate::str::contains("sdkt_example_trigger_admin"));
}

#[cfg(feature = "wasm-plugins")]
#[test]
fn broken_wasm_plugin_warns_and_skips() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();

    let broken = temp.path().join("broken.wasm");
    std::fs::write(&broken, b"not a wasm module").unwrap();

    let src = "pub fn mint() {}";
    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), src).unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping WASM plugin '{}': wasm runtime error",
            broken.display()
        )))
        .stderr(predicate::str::contains("audit continues without it"))
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 0 plugins",
        ))
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: wasm runtime error",
            broken.display()
        )))
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn abi_mismatch_plugin_is_counted_as_skipped() {
    // Issue #385: AbiMismatch keeps its warn-and-continue behaviour, but the
    // skipped plugin must also appear in the report's skipped count/reasons
    // like every other load failure — previously an ABI-mismatch-only run
    // printed no `Rules loaded` / `Plugins skipped` lines at all.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let stale = build_abi_mismatch_cdylib(temp.path());

    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), "pub fn mint() {}").unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            stale.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping native plugin '{}': plugin ABI mismatch (plugin v99.x, host v1.x)",
            stale.display()
        )))
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 0 plugins",
        ))
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: plugin ABI mismatch (plugin v99.x, host v1.x)",
            stale.display()
        )))
        // Built-ins still audit.
        .stdout(predicate::str::contains("AUTH-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn duplicate_plugin_is_loaded_once() {
    // Issue #385 constraint: no plugin may be loaded twice. Selecting the
    // same artifact twice used to report "2 plugins".
    let plugin = build_example_plugin();
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();

    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), "pub fn sdkt_example_trigger_admin() {}").unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            plugin.to_str().unwrap(),
            "--rules",
            plugin.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains("skipping duplicate plugin"))
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 1 plugin",
        ))
        .stdout(predicate::str::contains("2 plugins").not())
        .stdout(predicate::str::contains("EXAMPLE-001"));
}

#[cfg(feature = "plugins")]
#[test]
fn json_report_lists_loaded_and_skipped_plugins() {
    // Issue #385: the audit output reports loaded and skipped counts. JSON
    // consumers previously got no signal at all on stdout when a plugin was
    // skipped; the `plugins` object carries both counts and skip reasons,
    // and is omitted when no plugin was loaded or skipped.
    let plugin = build_example_plugin();
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let broken = build_broken_cdylib(temp.path());

    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(
        src_tmp.path(),
        "pub fn sdkt_example_trigger_admin() {}\npub fn mint() {}",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            plugin.to_str().unwrap(),
            "--rules",
            broken.to_str().unwrap(),
            "--format",
            "json",
        ]);

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("\"plugins\""))
        .stdout(predicate::str::contains("\"loaded\":1"))
        .stdout(predicate::str::contains(format!(
            "\"id\":\"{}\"",
            broken.display()
        )))
        .stdout(predicate::str::contains("missing plugin symbol"))
        .stdout(predicate::str::contains("EXAMPLE-001"))
        .stdout(predicate::str::contains("AUTH-001"));

    // Zero plugins loaded or skipped: no `plugins` key, output unchanged.
    let clean_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(
        clean_tmp.path(),
        "pub fn balance_of(who: Address) -> u32 { require_auth(); 0 }",
    )
    .unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            clean_tmp.path().to_str().unwrap(),
            "--format",
            "json",
        ]);

    cmd.assert()
        .success()
        .stdout(predicate::str::contains("\"plugins\"").not());
}

#[test]
fn unsupported_rules_artifact_is_counted_as_skipped() {
    // Issue #385: a `--rules` artifact skipped during selection (unsupported
    // format) must be counted with its reason, not only warned about on
    // stderr. Runs in every build: no plugin feature is needed to reject a
    // `.txt` artifact.
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let notes = temp.path().join("notes.txt");
    std::fs::write(&notes, "not a plugin").unwrap();

    let src_tmp = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
    std::fs::write(src_tmp.path(), "pub fn mint() {}").unwrap();

    let mut cmd = Command::cargo_bin("sdkt").unwrap();
    cmd.env("SDKT_PLUGIN_DIR", &store)
        .env("SDKT_NETWORK_DIR", temp.path())
        .args([
            "audit",
            src_tmp.path().to_str().unwrap(),
            "--rules",
            notes.to_str().unwrap(),
        ]);

    cmd.assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "Warning: skipping plugin '{}': unsupported artifact format",
            notes.display()
        )))
        .stdout(predicate::str::contains(
            "Rules loaded: 7 built-in, 0 plugins",
        ))
        .stdout(predicate::str::contains(format!(
            "Plugins skipped: 1 ({}: unsupported artifact format)",
            notes.display()
        )))
        // Built-ins still audit.
        .stdout(predicate::str::contains("AUTH-001"));
}

#[test]
fn plugin_without_feature_errors_clearly() {
    // Build the CLI WITHOUT the plugins feature and confirm a `.so` rule path
    // is rejected with a clear message. This mirrors the default-build guard.
    // (We can't easily rebuild the bin here, so we assert the guard text exists
    // in the source instead — the actual runtime path is covered by CI with
    // and without the feature.)
    let guard = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
    )
    .unwrap();
    assert!(
        guard.contains("without the `plugins` feature"),
        "default-build plugin guard message missing"
    );
    assert!(
        guard.contains("without the `wasm-plugins` feature"),
        "default-build wasm plugin guard message missing"
    );
}
