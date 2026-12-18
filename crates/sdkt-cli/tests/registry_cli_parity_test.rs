//! Registry ↔ CLI parity.
//!
//! The capability registry (`sdkt_core::registry`) is metadata *about* the
//! CLI. Metadata drifts; this test is the tripwire. It shells out to the real
//! binary and asserts, for every described capability, that the registry's
//! `formats.json` claim matches whether that command actually accepts
//! `--format`.
//!
//! Offline and hermetic: `--help` only, no network, no arguments executed.

use assert_cmd::Command;
use sdkt_core::registry::{capabilities, Safety};

/// `sdkt <cmd..> --help` stdout, or `None` when the command does not exist
/// (unknown subcommand → clap usage error).
fn help_for(command: &[&str]) -> Option<String> {
    let mut cmd = Command::cargo_bin("sdkt").expect("sdkt binary built");
    cmd.args(command).arg("--help");
    let out = cmd.output().expect("run sdkt --help");
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn every_registered_command_path_exists() {
    for c in capabilities() {
        let help = help_for(c.command)
            .unwrap_or_else(|| panic!("{}: `sdkt {}` has no --help", c.id, c.argv()));
        assert!(
            !help.trim().is_empty(),
            "{}: empty help for `sdkt {}`",
            c.id,
            c.argv()
        );
    }
}

/// Every flag the registry lists for a capability must actually be accepted
/// by that command. Registry metadata is consumed as an argument contract, so
/// a stale flag (e.g. `--out` where the CLI only has `--output`, or
/// `--dry-run` on a command without it) misleads anything that trusts it.
///
/// Matching compares the leading flag token only, so `--network` never
/// satisfies a claim for `--network-passphrase`.
#[test]
fn declared_flags_exist_in_the_real_cli() {
    let mut stale = Vec::new();
    for c in capabilities() {
        let Some(help) = help_for(c.command) else {
            stale.push(format!("{}: command path not resolvable", c.id));
            continue;
        };
        // Long flags the CLI documents. A line may list a short form first
        // ("-c, --contract <X>"), so collect every `--` token on the line
        // rather than only the first.
        let declared: std::collections::HashSet<&str> = help
            .lines()
            .flat_map(|l| l.split_whitespace())
            .map(|tok| tok.trim_end_matches(','))
            .filter(|tok| tok.starts_with("--"))
            .collect();

        for arg in c.required_args.iter().chain(c.optional_args) {
            let Some(tok) = arg.split_whitespace().next() else {
                continue; // positional placeholder, e.g. "<name>"
            };
            if tok.starts_with("--") && !declared.contains(tok) {
                stale.push(format!(
                    "{}: registry lists {tok}, but `{} --help` does not accept it",
                    c.id,
                    c.argv()
                ));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "registry advertises flags the CLI rejects ({} entries):\n{}",
        stale.len(),
        stale.join("\n")
    );
}

#[test]
fn json_format_claims_match_the_real_cli() {
    let mut mismatches = Vec::new();
    for c in capabilities() {
        // Skip commands whose help needs a value for the leaf (none here: all
        // registry leaves are real subcommands, so --help resolves).
        let Some(help) = help_for(c.command) else {
            mismatches.push(format!("{}: command path not resolvable", c.id));
            continue;
        };
        let accepts_format = help.contains("--format");
        if c.formats.json && !accepts_format {
            mismatches.push(format!(
                "{}: registry claims JSON, but `sdkt {} --help` has no --format",
                c.id,
                c.argv()
            ));
        }
        if !c.formats.json && accepts_format {
            mismatches.push(format!(
                "{}: registry omits JSON, but `sdkt {} --help` accepts --format",
                c.id,
                c.argv()
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "registry/CLI drift ({} entries):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn pretty_claim_holds_for_every_capability() {
    // Every described command is invocable from a shell with no output flag,
    // so `pretty` is true across the board; guard against a stray entry
    // claiming otherwise.
    for c in capabilities() {
        assert!(
            c.formats.pretty,
            "{}: every CLI command has a default human-readable output",
            c.id
        );
    }
}

#[test]
fn mutating_capabilities_are_confirmation_gated() {
    // Safety invariant, re-checked against the registry as consumed by an
    // agent: nothing that signs, submits, or funds is reachable without an
    // explicit confirmation flag in the metadata.
    let unsafe_entries: Vec<&str> = capabilities()
        .iter()
        .filter(|c| c.safety == Safety::Mutating && !c.requires_confirmation)
        .map(|c| c.id)
        .collect();
    assert!(
        unsafe_entries.is_empty(),
        "mutating capabilities missing requires_confirmation: {unsafe_entries:?}"
    );
}

#[test]
fn cli_rejects_invented_positionals_and_registry_omits_no_required_flags() {
    let mut errors = Vec::new();

    // Verify bidirectional parity for the four capabilities targeted by the argument contract:
    // tx.validate, tx.sign, tx.submit, and tx.build.
    let target_ids = ["tx.validate", "tx.sign", "tx.submit", "tx.build"];

    for id in target_ids {
        let c = sdkt_core::registry::find(id)
            .unwrap_or_else(|| panic!("capability {id} not found in registry"));

        let help =
            help_for(c.command).unwrap_or_else(|| panic!("{}: command path not resolvable", c.id));

        // 1. Required flags direction: every required flag enforced by the CLI
        // in its Usage line must be present in the registry's required_args.
        let usage_line = help
            .lines()
            .find(|l| l.trim_start().starts_with("Usage:"))
            .unwrap_or_default();

        let registry_required_flags: std::collections::HashSet<&str> = c
            .required_args
            .iter()
            .filter_map(|arg| {
                let tok = arg.split_whitespace().next().unwrap_or_default();
                if tok.starts_with("--") {
                    Some(tok)
                } else {
                    None
                }
            })
            .collect();

        for tok in usage_line.split_whitespace() {
            if tok.starts_with("--") && !tok.ends_with(']') {
                let flag =
                    tok.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_');
                if flag.starts_with("--") && !registry_required_flags.contains(flag) {
                    errors.push(format!(
                        "{}: CLI requires flag `{flag}` in usage `{usage_line}`, but registry omits it from required_args",
                        c.id
                    ));
                }
            }
        }

        // 2. Rejected positional direction: every positional that the CLI rejects
        // must not be declared as required positional in the registry.
        let registry_has_positionals = c.required_args.iter().any(|arg| {
            !arg.split_whitespace()
                .next()
                .unwrap_or_default()
                .starts_with("--")
        });

        if registry_has_positionals {
            errors.push(format!(
                "{}: registry declares positional required_args ({:?}), but CLI requires flags instead",
                c.id, c.required_args
            ));
        }

        // Verify that passing an unexpected positional argument is rejected with exit code 2
        // and that stderr explicitly identifies the unexpected positional argument.
        // We supply dummy values for every required flag first so the command does not fail
        // early due to missing required arguments.
        let mut cmd = Command::cargo_bin("sdkt").expect("sdkt binary built");
        cmd.args(c.command);
        for arg in c.required_args {
            let tok = arg.split_whitespace().next().unwrap_or_default();
            if tok.starts_with("--") {
                cmd.arg(tok).arg("dummy_val");
            }
        }
        cmd.arg("__unexpected_positional_test__");

        let out = cmd.output().expect("run sdkt with unexpected positional");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.code() != Some(2) {
            errors.push(format!(
                "{}: CLI unexpectedly accepted positional argument on command that takes no positionals (exit code: {:?})",
                c.id,
                out.status.code()
            ));
        } else if !stderr.contains("unexpected argument '__unexpected_positional_test__'") {
            errors.push(format!(
                "{}: CLI exited with code 2 but stderr did not identify unexpected positional argument: {stderr}",
                c.id
            ));
        }
    }

    assert!(
        errors.is_empty(),
        "registry/CLI parity errors found ({} entries):\n{}",
        errors.len(),
        errors.join("\n")
    );
}

#[test]
fn updated_tx_entries_resolve_against_real_cli() {
    let test_cases = [
        ("tx.validate", vec!["tx", "validate", "--envelope", "AAAA"]),
        (
            "tx.sign",
            vec!["tx", "sign", "--input", "AAA", "--identity", "x"],
        ),
        ("tx.submit", vec!["tx", "submit", "--envelope", "AAA"]),
        (
            "tx.build",
            vec![
                "tx",
                "build",
                "--source",
                "S",
                "--contract",
                "C",
                "--function",
                "f",
            ],
        ),
    ];

    for (id, argv) in test_cases {
        let mut cmd = Command::cargo_bin("sdkt").expect("sdkt binary built");
        cmd.args(&argv);
        let out = cmd
            .output()
            .unwrap_or_else(|e| panic!("{id}: failed to run sdkt: {e}"));
        let code = out.status.code().unwrap_or(-1);
        assert_ne!(
            code,
            2,
            "{id} invocation `{argv:?}` was rejected by CLI with clap usage error (exit code 2). Stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bidirectional parity for the storage/identity entries (#323): the same
/// direction the tx.* check above added, extended to the four capabilities
/// whose required_args had drifted from the CLI — storage.extend invented a
/// positional and demoted `--ledgers` to optional, storage.restore omitted
/// the required `--contract`, identity.fund omitted the required
/// `--network-profile`, and identity.default declared `[name]` optional
/// while the CLI requires `<NAME>`.
///
/// Unlike the tx.* commands, identity.fund and identity.default take a real
/// required positional, so positionals are compared against the Usage line
/// rather than forbidden outright.
#[test]
fn storage_and_identity_registry_omits_no_required_args() {
    let mut errors = Vec::new();
    let target_ids = [
        "storage.extend",
        "storage.restore",
        "identity.fund",
        "identity.default",
    ];

    for id in target_ids {
        let c = sdkt_core::registry::find(id)
            .unwrap_or_else(|| panic!("capability {id} not found in registry"));

        let help =
            help_for(c.command).unwrap_or_else(|| panic!("{}: command path not resolvable", c.id));
        let usage_line = help
            .lines()
            .find(|l| l.trim_start().starts_with("Usage:"))
            .unwrap_or_default();

        // 1. Required flags direction: every required flag in the CLI Usage
        // line must be present in the registry's required_args.
        let registry_required_flags: std::collections::HashSet<&str> = c
            .required_args
            .iter()
            .filter_map(|arg| {
                let tok = arg.split_whitespace().next().unwrap_or_default();
                tok.starts_with("--").then_some(tok)
            })
            .collect();

        for tok in usage_line.split_whitespace() {
            if tok.starts_with("--") && !tok.ends_with(']') {
                let flag =
                    tok.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_');
                if flag.starts_with("--") && !registry_required_flags.contains(flag) {
                    errors.push(format!(
                        "{}: CLI requires flag `{flag}` in usage `{usage_line}`, but registry omits it from required_args",
                        c.id
                    ));
                }
            }
        }

        // 2. Positional direction: required positionals in the Usage line
        // (`<NAME>`) and in the registry must agree. An optional-bracket
        // placeholder (`[name]`) in required_args is drift by definition —
        // required_args must not declare an argument optional. A `<...>`
        // token immediately after a `--flag` is that flag's value
        // placeholder, not a positional.
        let mut usage_positionals: Vec<&str> = Vec::new();
        let mut prev_was_flag = false;
        for tok in usage_line.split_whitespace() {
            if tok.starts_with('<') && tok.ends_with('>') && !prev_was_flag {
                usage_positionals.push(tok);
            }
            prev_was_flag = tok.starts_with("--");
        }
        let registry_positionals: Vec<&str> = c
            .required_args
            .iter()
            .copied()
            .filter(|arg| !arg.starts_with("--"))
            .collect();

        for arg in &registry_positionals {
            if arg.starts_with('[') {
                errors.push(format!(
                    "{}: registry declares optional notation `{arg}` in required_args, but the CLI requires it",
                    c.id
                ));
            }
        }
        if usage_positionals.len() != registry_positionals.len() {
            errors.push(format!(
                "{}: CLI usage `{usage_line}` takes {} required positional(s) {usage_positionals:?}, but registry declares {:?}",
                c.id,
                usage_positionals.len(),
                registry_positionals
            ));
        }

        // 3. An unexpected extra positional must be rejected (exit 2) once
        // every required argument is supplied — this catches an invented
        // positional creeping back into the registry's argv shape.
        let mut cmd = Command::cargo_bin("sdkt").expect("sdkt binary built");
        cmd.args(c.command);
        for arg in c.required_args {
            let tok = arg.split_whitespace().next().unwrap_or_default();
            if tok.starts_with("--") {
                // --ledgers is a u32; a non-numeric dummy would be a clap
                // value error (also exit 2) and mask the positional check.
                cmd.arg(tok).arg(if tok == "--ledgers" {
                    "100"
                } else {
                    "dummy_val"
                });
            } else {
                cmd.arg("dummy_val");
            }
        }
        cmd.arg("__unexpected_positional_test__");

        let out = cmd.output().expect("run sdkt with unexpected positional");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.code() != Some(2) {
            errors.push(format!(
                "{}: CLI unexpectedly accepted an extra positional argument (exit code: {:?})",
                c.id,
                out.status.code()
            ));
        } else if !stderr.contains("unexpected argument '__unexpected_positional_test__'") {
            errors.push(format!(
                "{}: CLI exited with code 2 but stderr did not identify unexpected positional argument: {stderr}",
                c.id
            ));
        }
    }

    assert!(
        errors.is_empty(),
        "registry/CLI parity errors found ({} entries):\n{}",
        errors.len(),
        errors.join("\n")
    );
}

/// The argv shapes the four updated entries imply (#323) must be accepted by
/// the real CLI — i.e. fail later (unknown identity, unreachable RPC), never
/// with a clap usage error. HOME is a scratch dir so identity lookups miss
/// locally, and storage commands point at a closed local port so they fail
/// offline instead of reaching a public RPC.
#[test]
fn updated_storage_and_identity_entries_resolve_against_real_cli() {
    let home = std::env::temp_dir().join(format!("sdkt-registry-parity-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("create scratch HOME");

    let contract = "CAD6KQYQTHJNKPFXNQMYWMDTMMOYBSVJQXHMEQZXPNPWLNVWZDMVMTDG";
    let test_cases: [(&str, Vec<&str>); 4] = [
        (
            "storage.extend",
            vec![
                "storage",
                "extend",
                "--contract",
                contract,
                "--ledgers",
                "100",
                "--rpc-url",
                "http://127.0.0.1:9",
            ],
        ),
        (
            "storage.restore",
            vec![
                "storage",
                "restore",
                "--contract",
                contract,
                "--envelope",
                "AAAA",
                "--dry-run",
                "--rpc-url",
                "http://127.0.0.1:9",
            ],
        ),
        (
            "identity.fund",
            vec![
                "identity",
                "fund",
                "wl-alice",
                "--network-profile",
                "dummy-profile",
            ],
        ),
        ("identity.default", vec!["identity", "default", "wl-alice"]),
    ];

    for (id, argv) in test_cases {
        let mut cmd = Command::cargo_bin("sdkt").expect("sdkt binary built");
        cmd.args(&argv).env("HOME", &home);
        let out = cmd
            .output()
            .unwrap_or_else(|e| panic!("{id}: failed to run sdkt: {e}"));
        let code = out.status.code().unwrap_or(-1);
        assert_ne!(
            code,
            2,
            "{id} invocation `{argv:?}` was rejected by CLI with clap usage error (exit code 2). Stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn registry_exports_a_versioned_manifest() {
    let json = sdkt_core::registry::to_json().expect("serialize registry");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON manifest");
    assert_eq!(v["schema_version"], sdkt_core::registry::SCHEMA_VERSION);
    assert_eq!(v["tool"], "sdkt");
    assert_eq!(
        v["capabilities"].as_array().map(|a| a.len()),
        Some(capabilities().len())
    );
    // The manifest must be self-sufficient: no field an agent needs may be
    // absent, and safety must always travel with the confirmation flag.
    for entry in v["capabilities"].as_array().expect("array") {
        assert!(entry["id"].is_string(), "missing id: {entry}");
        assert!(entry["command"].is_array(), "missing command: {entry}");
        assert!(entry["formats"]["json"].is_boolean(), "{entry}");
        assert!(entry["exit"]["verdict_can_fail"].is_boolean(), "{entry}");
        assert!(entry["safety"].is_string(), "{entry}");
        assert!(entry["requires_confirmation"].is_boolean(), "{entry}");
        assert!(entry["network"].is_string(), "{entry}");
        assert!(entry["evidence"].is_string(), "{entry}");
    }
}

/// Bidirectional parity check (#314): for the `audit` capability, every long
/// flag documented by `sdkt audit --help` must be listed in the registry entry
/// (or explicitly excluded here with a documented reason, such as `--help` /
/// `--version`), and the registry's `formats.sarif` claim must match the CLI's
/// `--format sarif` support while keeping `audit.list_rules` at
/// `sarif: false`.
#[test]
fn audit_entry_and_help_agree_bidirectionally_on_flags_and_formats() {
    let audit = sdkt_core::registry::find("audit").expect("audit entry exists");
    let list_rules =
        sdkt_core::registry::find("audit.list_rules").expect("audit.list_rules entry exists");

    let help = help_for(audit.command).expect("sdkt audit --help succeeds");

    // 1. Collect all long flags documented by `sdkt audit --help`.
    let cli_long_flags: std::collections::HashSet<&str> = help
        .lines()
        .flat_map(|l| l.split_whitespace())
        .map(|tok| tok.trim_end_matches(','))
        .filter(|tok| tok.starts_with("--"))
        .collect();

    // 2. Collect all long flags listed by the registry's `audit` entry.
    let registry_flags: std::collections::HashSet<&str> = audit
        .required_args
        .iter()
        .chain(audit.optional_args)
        .filter_map(|arg| {
            let tok = arg.split_whitespace().next()?;
            tok.starts_with("--").then_some(tok)
        })
        .collect();

    // Every registry flag must exist in `sdkt audit --help`.
    for &reg_flag in &registry_flags {
        assert!(
            cli_long_flags.contains(reg_flag),
            "audit registry lists {reg_flag}, which is absent from `sdkt audit --help`"
        );
    }

    // Every long flag in `sdkt audit --help` must exist in the registry entry,
    // except universal clap built-ins (`--help`, `--version`).
    const BUILTIN_EXCLUSIONS: &[&str] = &[
        "--help",    // clap built-in help flag, not a domain argument
        "--version", // clap built-in version flag, not a domain argument
    ];
    for &cli_flag in &cli_long_flags {
        if BUILTIN_EXCLUSIONS.contains(&cli_flag) {
            continue;
        }
        assert!(
            registry_flags.contains(cli_flag),
            "`sdkt audit --help` documents {cli_flag}, but the `audit` registry entry omits it"
        );
    }

    // 3. Format distinguishability: `audit` supports pretty, json, and sarif;
    // `audit.list_rules` supports pretty and json only (rejects sarif).
    assert!(audit.formats.pretty && audit.formats.json && audit.formats.sarif);
    assert!(list_rules.formats.pretty && list_rules.formats.json && !list_rules.formats.sarif);
}

/// Subcommand names listed in a clap `--help` "Commands:" section, in order.
/// The synthetic `help` subcommand is dropped: it is clap plumbing, not a
/// capability. Parsing the real binary's help (rather than a hardcoded list)
/// is what makes the reverse check below a tripwire: a new subcommand shows
/// up here the moment it is added to the CLI enum.
fn subcommands_listed(help: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut in_commands = false;
    for line in help.lines() {
        if line.trim() == "Commands:" {
            in_commands = true;
            continue;
        }
        if in_commands {
            if line.trim().is_empty() {
                break;
            }
            if let Some(name) = line.split_whitespace().next() {
                if name != "help" {
                    names.push(name);
                }
            }
        }
    }
    names
}

/// Reverse-direction parity (#561): every CLI subcommand in the families this
/// issue covers — the whole `fuzz` family plus top-level `decode`/`encode` —
/// must have a registry entry. The forward checks above only prove registered
/// capabilities exist; without this direction an unregistered command passes
/// CI silently, which is how `fuzz campaign`/`replay` and `decode`/`encode`
/// stayed invisible to registry consumers. Adding a new `fuzz` subcommand
/// without a registry entry fails this test, because the name is read from
/// `sdkt fuzz --help`, not from a list maintained here.
///
/// The one deliberate exclusion is `completions`: it prints shell integration
/// scripts for a human's shell setup, not an agent-plannable capability, so
/// it stays unregistered by design. It is asserted as an exclusion (present
/// in the CLI, absent from the registry) rather than silently skipped, so
/// registering it later is a conscious change to this test.
#[test]
fn fuzz_family_and_top_level_decode_encode_are_all_registered() {
    let registered: std::collections::HashSet<Vec<&str>> =
        capabilities().iter().map(|c| c.command.to_vec()).collect();

    // Fuzz family: every subcommand the binary lists must be registered.
    let fuzz_help = help_for(&["fuzz"]).expect("sdkt fuzz --help succeeds");
    let fuzz_subcommands = subcommands_listed(&fuzz_help);
    assert!(
        !fuzz_subcommands.is_empty(),
        "no subcommands parsed from `sdkt fuzz --help`:\n{fuzz_help}"
    );
    for sub in &fuzz_subcommands {
        assert!(
            registered.contains(&vec!["fuzz", sub]),
            "`sdkt fuzz {sub}` exists in the CLI but has no registry entry; \
             register it in sdkt_core::registry (see \"Adding a capability\")"
        );
    }

    // Top level: decode/encode must exist in the CLI and be registered;
    // completions must exist in the CLI and stay unregistered (see above).
    let top_help = help_for(&[]).expect("sdkt --help succeeds");
    let top_subcommands = subcommands_listed(&top_help);
    for name in ["decode", "encode"] {
        assert!(
            top_subcommands.contains(&name),
            "`sdkt {name}` missing from top-level --help:\n{top_help}"
        );
        assert!(
            registered.contains(&vec![name]),
            "`sdkt {name}` exists in the CLI but has no registry entry"
        );
    }
    assert!(
        top_subcommands.contains(&"completions"),
        "`sdkt completions` missing from top-level --help:\n{top_help}"
    );
    assert!(
        !registered.contains(&vec!["completions"]),
        "completions is shell integration output, not an agent-plannable \
         capability, and stays unregistered by design (#561); if that \
         decision changes, update this test deliberately"
    );

    // The manifest export must carry the newly registered entries, so a
    // registry consumer actually sees them.
    let json = sdkt_core::registry::to_json().expect("serialize registry");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON manifest");
    let ids: Vec<&str> = v["capabilities"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    for id in [
        "fuzz.campaign",
        "fuzz.replay",
        "fuzz.compare",
        "decode",
        "encode",
    ] {
        assert!(ids.contains(&id), "manifest is missing {id}: {ids:?}");
    }
}
