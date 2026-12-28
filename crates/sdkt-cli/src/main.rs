use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use sdkt_core::fee::{FeeConfig, FeeEstimator, LedgerFeeSample, NetworkKind};
use sdkt_core::fetch::DependencyFetcher;
use sdkt_core::{ContractConfig, DevKitConfig, OutputFormat};
use sdkt_rpc::inspect::StorageSummary;
use sdkt_rpc::wasm::get_wasm_bytecode;
use sdkt_rpc::{
    estimate_dynamic_fee_with_stats, extend_footprint, first_topic_filter,
    get_account_transactions, get_contract_events_page, get_contract_events_paginated,
    get_next_sequence, get_ttl_info_for_keys, get_wasm_metadata, inspect_account, inspect_contract,
    inspect_transaction, read_contract_state, restore_footprint, simulate_transaction,
    AccountTransactionsOptions, GetEventsPagination, PaginationOptions, SorobanRpcClient,
    StorageKeyInfo, TtlInfoSummary,
};
use sdkt_storage::WasmCache;
use sdkt_storage::{
    NetworkStore, StorageAnalyzer, DEFAULT_SUGGESTED_LEDGERS, EXPIRING_SOON_LEDGERS,
};
use sdkt_wasm::spec::parse_contract_spec;
use sdkt_xdr::abi_decode::decode_event_topics;
use sdkt_xdr::decode_with_config;
use sdkt_xdr::{
    build_invoke_transaction, sign_transaction, Ed25519Signer, InvokeTransactionParams, Network,
    PublicKeySigner, Signer, SigningError, SigningOptions,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::time::Duration;

use commands::network::{
    network_is_explicit, resolve_network_config, resolve_rpc_client, resolve_rpc_client_mutating,
    resolve_target_network, NetworkAction,
};

mod commands;

/// Version string used by `sdkt --version` / `sdkt --long-version` ().
///
/// Default (`provenance` feature off): returns just the semantic version, so
/// the build stays reproducible and identical to pre- releases.
///
/// When compiled with `--features provenance`, appends an optional
/// `commit@date` provenance suffix supplied at build time via the
/// `SDKT_GIT_COMMIT` / `SDKT_BUILD_DATE` environment variables. If those are
/// absent the provenance line is simply omitted — there is never any implicit
/// `git` invocation that would make the binary non-reproducible.
///
/// Returns `&'static str` because clap's `long_version` requires a static
/// string; the provenance branch leases a boxed string (one-time, at command
/// construction) which is intentional and harmless for a CLI binary.
fn sdkt_version_string() -> &'static str {
    let base = env!("CARGO_PKG_VERSION");
    #[cfg(feature = "provenance")]
    {
        let commit = option_env!("SDKT_GIT_COMMIT");
        let date = option_env!("SDKT_BUILD_DATE");
        match (commit, date) {
            (Some(c), Some(d)) => {
                Box::leak(format!("{} (commit {} built {})", base, c, d).into_boxed_str())
            }
            (Some(c), None) => Box::leak(format!("{} (commit {})", base, c).into_boxed_str()),
            (None, Some(d)) => Box::leak(format!("{} (built {})", base, d).into_boxed_str()),
            (None, None) => base,
        }
    }
    #[cfg(not(feature = "provenance"))]
    {
        base
    }
}

#[cfg(test)]
mod storage_label_tests {
    use super::*;

    #[test]
    fn projects_matching_union_key_and_falls_back_for_unknown_key() {
        let spec: sdkt_wasm::ContractSpec = serde_json::from_value(serde_json::json!({
            "env_meta": null, "functions": [], "events": [],
            "custom_types": [{
                "name": "DataKey", "kind": "union", "doc": "", "type_args": [],
                "bytes_n": null,
                "members": [{"name": "Balance", "doc": "", "types": [{
                    "name": "u32", "kind": "primitive", "doc": "", "members": [],
                    "type_args": [], "bytes_n": null
                }], "value": null}]
            }]
        }))
        .unwrap();
        let contract = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";
        let key = resolve_storage_read_key(
            contract,
            None,
            Some("Balance"),
            &["u32:7".to_string()],
            false,
            "persistent",
        )
        .unwrap();
        assert_eq!(storage_key_label(&key, &spec), "DataKey::Balance(u32)");
        let unknown =
            resolve_storage_read_key(contract, None, Some("Unknown"), &[], false, "persistent")
                .unwrap();
        assert_eq!(storage_key_label(&unknown, &spec), unknown);
    }

    #[test]
    fn shorten_value_passes_through_short_values_unchanged() {
        assert_eq!(shorten_value("short"), "short");
        assert_eq!(shorten_value("exactly-24"), "exactly-24");
    }

    #[test]
    fn shorten_value_distinguishes_values_sharing_head_tail_and_length() {
        // Same 16-char head, same 8-char tail, same length: fingerprint
        // must differ.
        let a = format!(
            "{}{}{}{}",
            "a".repeat(16),
            "AAAA",
            "Z".repeat(8),
            "0".repeat(24)
        );
        let b = format!(
            "{}{}{}{}",
            "a".repeat(16),
            "ZZZZ",
            "Z".repeat(8),
            "0".repeat(24)
        );
        // sanity: the structural parts really do coincide
        assert_eq!(&a[0..16], &b[0..16]);
        assert_eq!(&a[a.len() - 8..], &b[b.len() - 8..]);
        assert_eq!(a.len(), b.len());
        assert_ne!(
            shorten_value(&a),
            shorten_value(&b),
            "fingerprint must distinguish structurally-alike values"
        );
        assert!(
            shorten_value(&a).contains('#'),
            "long value must carry the SHA-256 fingerprint"
        );
    }
}

/// Reusable network-resolution flags shared by every command that talks to a
/// Soroban/Stellar RPC endpoint.
///
/// Flattened into those commands via `#[command(flatten)]` so the resolution
/// semantics stay identical everywhere (no copy/paste).
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct NetworkArgs {
    /// Use a saved network profile (see `sdkt network add`) for the RPC URL and
    /// network passphrase. Overrides .sdkt.toml defaults.
    #[arg(long, value_name = "NAME", global = true)]
    network_profile: Option<String>,
    /// Explicit RPC endpoint URL. Overrides any profile and .sdkt.toml value.
    #[arg(long, value_name = "URL", global = true)]
    rpc_url: Option<String>,
    /// Explicit network passphrase. Overrides any profile and .sdkt.toml value.
    #[arg(long, value_name = "PASSPHRASE", global = true)]
    network_passphrase: Option<String>,
}
/// Adapter that makes a closed consumer (EPIPE / `BrokenPipe`) look like a
/// successful write.
///
/// `clap_complete::generate` writes the script to the provided `Write` and
/// (in this version) unwraps write errors internally. When the consumer closes
/// the pipe early — e.g. `sdkt completions bash | head` — the underlying write
/// fails with `BrokenPipe`, which would otherwise panic. By mapping that one
/// error to `Ok`, downstream writers never see it and `sdkt` exits cleanly.
/// Every other I/O error is passed through unchanged, preserving the existing
/// failure behavior for real write problems.
struct BrokenPipeOk<W: Write>(W);

impl<W: Write> Write for BrokenPipeOk<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.write(buf) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(buf.len()),
            other => other,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.0.flush() {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        }
    }
}

/// Soroban DevKit — unified toolkit for Stellar/Soroban development.
#[derive(Parser)]
#[command(name = "sdkt")]
#[command(about = "Soroban DevKit — unified toolkit for Stellar/Soroban development")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(long_version = sdkt_version_string())]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Decode base64-encoded XDR to JSON
    Decode {
        /// Base64 XDR string to decode. Optional when --file is provided.
        #[arg(value_name = "XDR")]
        payload: Option<String>,
        #[arg(short, long, value_name = "TYPE")]
        r#type: Option<String>,
        #[arg(short, long, value_name = "FORMAT", default_value = "pretty")]
        format: String,
        /// Read the XDR payload from a file instead of the positional argument.
        #[arg(short = 'i', long, value_name = "FILE")]
        file: Option<String>,
        /// Path to contract WASM for ABI-aware decoding
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via path) for
        /// decoding. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Encode typed values (TYPE:VALUE) to base64 XDR (reverse of decode)
    Encode {
        /// One typed value: u32, i32, u64, i64, timepoint, duration, u128, i128, bool, string, symbol, bytes, or address.
        /// Examples: u128:1000000 timepoint:1758000000 duration:86400 bytes:deadbeef
        ///
        /// Or json:<JSON> to encode ONE composite value (json:[1,2,3] is a single Vec):
        /// array -> Vec, object -> Map with String keys, null -> Void, bool -> Bool,
        /// string -> String, integer -> smallest of u32/u64 (or i32/i64 if negative).
        /// Floats are rejected. Example: json:'[{"alice":"100"},{"bob":"250"}]'

        #[arg(value_name = "TYPE:VALUE", num_args = 1..)]
        values: Vec<String>,
    },
    /// Inspect storage TTL for a contract
    Storage {
        #[command(subcommand)]
        action: StorageAction,
        /// Path to contract WASM for ABI-aware storage decoding
        #[arg(long, value_name = "WASM", global = true)]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via path) for
        /// storage decoding. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID", global = true)]
        abi_contract: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Inspect a contract's ABI and storage
    Inspect {
        /// Stellar contract ID (C... StrKey format)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Render the complete contract interface instead of the name-only ABI view.
        #[arg(long, default_value_t = false)]
        interface: bool,
        /// Path to contract WASM for ABI-aware storage inspection
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract fetched from RPC.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Verify a deployed contract matches a local WASM binary ()
    Verify {
        /// Stellar contract ID (C...)
        #[arg(short, long, value_name = "CONTRACT_ID")]
        contract: String,
        /// Path to a local WASM file to compare against the on-chain code
        #[arg(long, value_name = "WASM")]
        wasm: Option<String>,
        /// Network to fetch the on-chain contract from (testnet | mainnet | futurenet)
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Output format
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Emit an upgrade-safety verdict comparing the live deployed contract
        /// (fetched on-chain) against the local `--wasm` candidate. Requires `--wasm`.
        #[arg(long, default_value_t = false)]
        upgrade_safety: bool,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Unified read-only contract posture report ()
    Health {
        /// Stellar contract ID (C...)
        #[arg(short, long, value_name = "CONTRACT_ID")]
        contract: String,
        /// Optional local WASM to verify against the on-chain hash
        #[arg(long, value_name = "WASM")]
        wasm: Option<String>,
        /// Network label for the report (testnet | mainnet | futurenet)
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Output format
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Inspect a Soroban transaction
    Tx {
        #[command(subcommand)]
        action: TxAction,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Event explorer
    Events {
        /// Stellar contract ID (C... StrKey format)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Start ledger sequence number for event search range
        #[arg(long)]
        start_ledger: Option<u32>,
        /// End ledger sequence number for event search range
        #[arg(long)]
        end_ledger: Option<u32>,
        /// Path to contract WASM for ABI-aware decoding
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via path) for
        /// decoding. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        /// Only return events whose first topic (the event name) is this
        /// symbol. Case-sensitive; filtered server-side by the RPC.
        #[arg(long, value_name = "SYMBOL")]
        topic: Option<String>,
        /// Maximum events per page, sent as getEvents `pagination.limit`.
        /// The RPC applies its own default cap when omitted.
        #[arg(long, value_name = "N")]
        limit: Option<u32>,
        /// Resume from a pagination cursor returned by a previous
        /// `sdkt events` run, sent as getEvents `pagination.cursor`.
        /// Cannot be combined with `--start-ledger`: a cursor-only
        /// request resumes from the token. `--end-ledger` is still
        /// allowed as a client-side bound — it is enforced locally
        /// and never sent on the wire with a cursor.
        #[arg(long, value_name = "CURSOR")]
        cursor: Option<String>,
        /// Follow the getEvents cursor until the pages are exhausted.
        /// Bounded: at most N pages (default 10 when no value is given);
        /// `--all-pages 25` raises the cap. Without this flag only one
        /// page is fetched and a page-boundary notice is printed instead.
        #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "10")]
        all_pages: Option<usize>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Inspect an account's balances and signers, or list its transactions
    #[command(args_conflicts_with_subcommands = true)]
    Account {
        /// Stellar account address (G... StrKey format). Used when no
        /// subcommand is given; omit it when using a subcommand.
        #[arg(value_name = "ADDRESS")]
        address: Option<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(subcommand)]
        action: Option<AccountAction>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Estimate transaction fee from recent ledger base fees
    Fee {
        #[command(subcommand)]
        action: FeeAction,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Manage WASM metadata and caching
    Wasm {
        #[command(subcommand)]
        action: WasmAction,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Offline diff of two contract WASMs (ABI/function/event/type changes).
    /// Each side is a local file (`--old-wasm` / `--new-wasm`) or a deployed
    /// contract (`--old-contract` / `--new-contract`, fetched over RPC).
    Diff {
        /// Path to the OLD (baseline) WASM file. Conflicts with --old-contract.
        #[arg(long, value_name = "WASM", conflicts_with = "old_contract")]
        old_wasm: Option<String>,
        /// Path to the NEW (candidate) WASM file. Conflicts with --new-contract.
        #[arg(long, value_name = "WASM", conflicts_with = "new_contract")]
        new_wasm: Option<String>,
        /// Deployed contract ID (C...) to use as the OLD (baseline) side;
        /// its on-chain WASM is fetched over RPC. Conflicts with --old-wasm.
        /// Requires a network (--network / --rpc-url / --network-profile).
        #[arg(long, value_name = "CONTRACT_ID")]
        old_contract: Option<String>,
        /// Deployed contract ID (C...) to use as the NEW (candidate) side;
        /// its on-chain WASM is fetched over RPC. Conflicts with --new-wasm.
        /// Requires a network (--network / --rpc-url / --network-profile).
        #[arg(long, value_name = "CONTRACT_ID")]
        new_contract: Option<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Emit an upgrade-safety verdict (breaking vs non-breaking changes)
        #[arg(long, default_value_t = false)]
        upgrade_safety: bool,
        /// Fail when the candidate grows more than N percent over the old
        /// artifact (e.g. `--max-growth-pct 10`). Operator-supplied policy:
        /// SDKT never assumes a network limit. Violation exits non-zero.
        #[arg(long, value_name = "N")]
        max_growth_pct: Option<f64>,
        /// Fail when the candidate artifact exceeds N bytes (e.g.
        /// `--max-size-bytes 131072`). Operator-supplied policy; not a
        /// hardcoded network limit. Violation exits non-zero.
        #[arg(long, value_name = "N")]
        max_size_bytes: Option<u64>,
        /// Network to fetch deployed contracts from (testnet | mainnet |
        /// futurenet). Required when --old-contract or --new-contract is
        /// given; conflicts with --rpc-url / --network-profile /
        /// --network-passphrase.
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Static security analysis of a Soroban contract source file (Gap C)
    Audit {
        /// Rust source file(s) or directory path(s) to analyze
        #[arg(required_unless_present_any = ["list_rules", "explain"], num_args = 1..)]
        paths: Vec<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// List available audit rules and exit
        #[arg(long, default_value_t = false)]
        list_rules: bool,
        /// Explain one built-in audit rule by id (e.g. --explain MATH-001):
        /// severity, description, the pattern it flags, and vulnerable /
        /// fixed examples. No source path required; paths may still be
        /// given and are ignored. Supports --format json.
        #[arg(long, value_name = "RULE_ID", conflicts_with = "list_rules")]
        explain: Option<String>,
        /// Disable a rule by id (repeatable), e.g. --disable MOVE-001
        #[arg(long, value_name = "RULE_ID", action = clap::ArgAction::Append)]
        disable: Vec<String>,
        /// Compiled plugin artifact (.so/.dylib/.dll/.wasm) or installed plugin ID.
        /// Repeatable; source directories are not loadable plugin artifacts.
        #[arg(long, value_name = "PATH", action = clap::ArgAction::Append)]
        rules: Vec<String>,
        /// Skip loading installed plugins automatically from the plugin store
        #[arg(long, default_value_t = false)]
        no_plugins: bool,
        /// Path to a contract WASM for spec-correlated analysis.
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Contract ID whose deployed WASM should provide the ABI.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        /// Opt-in CI gate: exit non-zero when findings at or above this
        /// severity exist. Values: critical | warning | info (case-insensitive).
        /// Without this flag sdkt audit always exits 0 on findings.
        #[arg(long, value_name = "SEVERITY")]
        fail_on: Option<String>,
        /// Persist the current audit report (plus version and active rule set)
        /// as a baseline JSON file at PATH.
        #[arg(long, value_name = "PATH")]
        save_baseline: Option<String>,
        /// Load a saved baseline JSON file from PATH, compare current findings
        /// against it, and exit non-zero when new findings are introduced.
        #[arg(long, value_name = "PATH")]
        baseline: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Token-focused contract inspection (SEP-41)
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Manage Soroban identities (keys)
    Identity {
        #[command(subcommand)]
        action: IdentityAction,
    },
    /// Manage named network profiles (RPC endpoint + passphrase)
    Network {
        #[command(subcommand)]
        action: NetworkAction,
    },
    /// Read-only deployment verification: is the deployed contract the
    /// artifact I built?
    ///
    /// Compares a local WASM's offline SHA-256 against the deployed
    /// contract's executable, obtained by a raw ledger probe (no inspection
    /// shortcuts, no bytecode download). Verdicts: MATCH, DRIFT, UNKNOWN,
    /// NOT_FOUND. Never signs, submits, or deploys.
    DeploymentVerify {
        /// Stellar contract ID (C...)
        #[arg(short, long, value_name = "CONTRACT_ID")]
        contract: String,
        /// Path to a local WASM file to compare against the on-chain code
        #[arg(long, value_name = "WASM")]
        wasm: Option<String>,
        /// Network to verify against (testnet | mainnet | futurenet)
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Output format
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Initialize a new Soroban contract project
    Init {
        /// Project name (directory)
        name: String,
        /// Generate only essential files
        #[arg(long, default_value_t = false)]
        minimal: bool,
        /// Overwrite existing directory
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Template to generate (hello or token)
        #[arg(long, value_parser = ["hello", "token"], default_value = "hello")]
        template: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Deploy a contract (Upload WASM + Instantiate)
    Deploy {
        /// Path to the WASM binary to upload and deploy. Mutually exclusive with
        /// `--wasm-hash`.
        #[arg(short, long)]
        wasm: Option<String>,
        /// Create-only: deploy from already-uploaded code identified by its
        /// 64-char hex WASM hash, skipping the upload step (resume a deploy whose
        /// upload succeeded but create failed). Mutually exclusive with `--wasm`.
        #[arg(long, value_name = "HASH")]
        wasm_hash: Option<String>,
        /// Deployment salt (40 hex chars = 20 bytes). Auto-generated if omitted.
        #[arg(short, long)]
        salt: Option<String>,
        /// Display the deterministic contract address before submitting.
        #[arg(long, default_value_t = false)]
        show_address: bool,
        /// Predict the address and WASM hash without submitting transactions.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Identity name to sign deployment transactions
        #[arg(short, long, default_value = "default")]
        identity: String,
        /// Constructor arguments: `type:value` (e.g. `u32:100`, `string:hello`,
        /// `bool:true`, `bytes:0a0b`, `address:G...`). Base64-encoded ScVal strings
        /// are also accepted as-is. Can be repeated.
        #[arg(long)]
        arg: Vec<String>,
        /// Abort deployment if the upgrade is not backwards-compatible.
        /// Requires --old-wasm (the currently deployed WASM) to be supplied.
        #[arg(long, default_value_t = false)]
        deny_breaking: bool,
        /// Run release assurance before identity lookup and upload. Verification and
        /// Contract Health are skipped because the contract is not deployed yet.
        #[arg(long, requires = "wasm")]
        release_assurance: bool,
        /// Audit source file or directory for release preflight (repeatable).
        #[arg(long, value_name = "PATH", requires = "release_assurance")]
        preflight_audit: Vec<String>,
        /// Fuzz evidence JSON for release preflight (repeatable).
        #[arg(long, value_name = "FILE", requires = "release_assurance")]
        preflight_fuzz_evidence: Vec<String>,
        /// Path to the currently deployed (baseline) WASM, used by upgrade checks.
        #[arg(long, value_name = "WASM")]
        old_wasm: Option<String>,
        /// Timeout in seconds while waiting for the upload and create transactions to settle
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Polling interval in seconds while waiting for settlement
        #[arg(long, default_value_t = 1)]
        interval: u64,
        /// Skip the post-deploy on-chain WASM hash verification (issue #89).
        /// By default a successful deploy verifies the deployed contract's
        /// on-chain WASM hash against the artifact bytes already in memory
        /// (one read-only `getLedgerEntries` round-trip — the same call
        /// `sdkt verify` already makes). With this flag the deploy behaves
        /// exactly as before, with no extra RPC call.
        #[arg(long, default_value_t = false)]
        no_verify: bool,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Compile Rust contracts into WASM artifacts
    Build {
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Build only the named contract(s) plus their workspace dependencies
        /// (repeatable)
        #[arg(long = "package", value_name = "ALIAS")]
        packages: Vec<String>,
    },
    /// Invoke a contract function (read-only, no signing/submission)
    Call {
        /// Stellar contract ID (C...)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        /// Function name (required unless --batch is given)
        #[arg(value_name = "FUNCTION", required_unless_present = "batch")]
        function: Option<String>,
        /// Typed arguments (e.g. u32:100, address:G..., string:hello, bool:true)
        #[arg(short, long, value_name = "TYPE:VALUE")]
        args: Vec<String>,
        /// Composite arguments as a JSON array; appended after --args values.
        #[arg(long, value_name = "JSON")]
        args_json: Vec<String>,
        /// Read call arguments from a JSON file (repeatable). The file must
        /// contain a JSON array; each element is one argument: a string of
        /// the form TYPE:VALUE (e.g. "u32:100") is parsed like one --args
        /// value, and any other JSON value (number, bool, string, array,
        /// object, null) is parsed like one --args-json element. File
        /// arguments are appended after --args and --args-json, in flag
        /// order (multiple files concatenate). An unreadable file, invalid
        /// JSON, or a bad element fails before anything is submitted.
        #[arg(long = "args-file", value_name = "PATH")]
        args_file: Vec<String>,
        /// Read a JSON array of read-only calls from FILE and execute them
        /// sequentially through the single-call simulation path, printing one
        /// JSON object keyed by function name (or each entry's `key`). Each
        /// entry is `{ "function": "<NAME>", "args": ["u32:100", ...],
        /// "args_json": ["[...]"], "key": "<OPTIONAL RESULT KEY>" }`.
        /// Mutually exclusive with the positional FUNCTION and with --args /
        /// --args-json. The first failing call stops the batch with a
        /// non-zero exit; nothing is printed for a failed batch.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with = "function",
            conflicts_with = "args",
            conflicts_with = "args_json",
            conflicts_with = "args_file"
        )]
        batch: Option<String>,
        /// Output format (pretty or json). Defaults to json in batch mode.
        #[arg(short, long)]
        format: Option<String>,
        /// Path to contract WASM for ABI-aware result decoding
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via RPC) for
        /// decoding the result. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Invoke a contract function with a signed, submitted transaction
    /// (state-changing end-to-end: sequence → simulate → sign → submit → poll)
    Invoke {
        /// Stellar contract ID (C...)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        /// Function name
        #[arg(value_name = "FUNCTION")]
        function: String,
        /// Typed arguments (e.g. u32:100, address:G..., string:hello, bool:true)
        #[arg(short, long, value_name = "TYPE:VALUE")]
        args: Vec<String>,
        /// Composite arguments as a JSON array; appended after --args values.
        #[arg(long, value_name = "JSON")]
        args_json: Vec<String>,
        /// Read call arguments from a JSON file (repeatable). The file must
        /// contain a JSON array; each element is one argument: a string of
        /// the form TYPE:VALUE (e.g. "u32:100") is parsed like one --args
        /// value, and any other JSON value (number, bool, string, array,
        /// object, null) is parsed like one --args-json element. File
        /// arguments are appended after --args and --args-json, in flag
        /// order (multiple files concatenate). An unreadable file, invalid
        /// JSON, or a bad element fails before anything is submitted.
        #[arg(long = "args-file", value_name = "PATH")]
        args_file: Vec<String>,
        /// Identity name whose account signs and pays for the invocation
        #[arg(short = 'I', long, default_value = "default")]
        identity: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Return after submission with the transaction hash instead of polling for settlement
        #[arg(long)]
        no_wait: bool,
        /// Timeout in seconds while waiting for settlement (only without --no-wait)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Polling interval in seconds while waiting for settlement (only without --no-wait)
        #[arg(long, default_value_t = 1)]
        interval: u64,
        /// Build and sign the invocation envelope, print it, and stop without submitting (#73)
        #[arg(long)]
        build_only: bool,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Run a scripted multi-step invocation scenario from a TOML file
    Run {
        /// Path to the TOML scenario file
        #[arg(value_name = "SCENARIO.toml")]
        scenario: PathBuf,
        /// Validate the scenario and simulate every step without submitting transactions
        #[arg(long)]
        dry_run: bool,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Timeout in seconds while waiting for invoke settlement (only without no_wait)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Polling interval in seconds while waiting for invoke settlement (only without no_wait)
        #[arg(long, default_value_t = 1)]
        interval: u64,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Generate or inspect the project lock file (`sdkt.lock`)
    Lock {
        #[command(subcommand)]
        action: LockCommand,
    },
    /// Validate or inspect project configuration (`.sdkt.toml`)
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    /// Validate, bundle, unpack, and inspect local package manifests
    Package {
        #[command(subcommand)]
        action: PackageCommand,
    },
    /// Manage multi-contract projects
    Project {
        #[command(subcommand)]
        action: ProjectCommand,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Manage local audit plugins (install/remove/list/show/update) —
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Read-only release-assurance: artifact → security → upgrade safety →
    /// deployed verification → contract health, aggregated into one release
    /// status. Never signs, submits, extends TTL, or mutates any state.
    ReleaseAssurance {
        /// Candidate WASM artifact to assess (hash, spec, upgrade diff, audit)
        #[arg(long, value_name = "WASM")]
        wasm: String,
        /// Previous (baseline) WASM for the offline upgrade-safety diff
        #[arg(long, value_name = "WASM")]
        previous_wasm: Option<String>,
        /// Rust source file(s) or directory for the static security audit
        /// (same engine and semantics as `sdkt audit`)
        #[arg(long, value_name = "PATH", num_args = 1..)]
        audit: Vec<String>,
        /// Disable an audit rule by id (repeatable), e.g. --disable AUTH-001
        #[arg(long, value_name = "RULE_ID", action = clap::ArgAction::Append)]
        disable: Vec<String>,
        /// Deployed contract ID (C...) for on-chain verification + health.
        /// On-chain checks are skipped entirely when omitted.
        #[arg(short, long, value_name = "CONTRACT_ID")]
        contract: Option<String>,
        /// Deployed network (testnet | mainnet | futurenet) for the on-chain
        /// checks. Only required together with --contract.
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Attach the JSON evidence file written by a completed `sdkt fuzz
        /// campaign --artifact-dir` run (release-assurance records the
        /// evidence; it never runs a fuzz campaign itself). Only
        /// Classification::Finding entries count as security evidence.
        #[arg(long, value_name = "EVIDENCE_JSON")]
        fuzz_evidence: Option<String>,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Fail (artifact section -> release FAIL, exit 1) when the candidate
        /// artifact exceeds N bytes (e.g. `--max-size-bytes 131072`).
        /// Operator-supplied policy; SDKT never hardcodes a network limit.
        /// Violates when size > N; a size of exactly N passes.
        #[arg(long, value_name = "N")]
        max_size_bytes: Option<u64>,
        /// Fail (artifact section -> release FAIL, exit 1) when the candidate
        /// grew more than N percent over `--previous-wasm`. Requires
        /// `--previous-wasm`; a request without it is an error, never a silent
        /// skip. Violates when growth > N; exactly N passes. Growth is undefined
        /// against a zero-byte baseline and is reported as such.
        #[arg(long, value_name = "N")]
        max_growth_pct: Option<f64>,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Generate shell completion scripts for your shell
    Completions {
        /// Shell to generate completions for (bash, zsh, fish, powershell, elvish)
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Run diagnostic checks on the sdkt environment and project
    Doctor {
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Shorthand for --format json (machine-readable output)
        #[arg(long, conflicts_with = "format")]
        json: bool,
    },
    /// Soroban-aware deterministic fuzzing for release assurance (offline,
    /// read-only: executes contracts in an isolated in-memory host; never
    /// signs, submits, or touches the network). Findings are rule-driven:
    /// only explicitly declared expectations can produce them, and a finding
    /// is evidence, not a vulnerability claim.
    #[command(subcommand)]
    Fuzz(FuzzAction),
    /// Generate typed clients and other artifacts from contract interfaces
    #[command(subcommand)]
    Generate(GenerateAction),
}

#[derive(Subcommand)]
enum TokenAction {
    /// Inspect a deployed contract as a SEP-41 token: method presence from
    /// its spec plus the four metadata values (read-only simulation).
    ///
    /// Presence comes from the contract spec only — never from a simulation
    /// result. `balance`, `allowance`, and the state-changing methods are
    /// never simulated. A value whose simulation fails is reported as
    /// `unavailable` and never changes the presence verdict or `is_token`.
    /// Exit 2 when the contract's WASM cannot be fetched or its spec
    /// cannot be parsed (never reported as "not a token").
    Info {
        /// Stellar contract ID (C... StrKey format)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(flatten)]
        net: NetworkArgs,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum FuzzAction {
    /// Run a deterministic fuzz campaign against a compiled contract
    Campaign {
        /// Path to the compiled contract WASM file (optional when --config supplies campaign.wasm)
        #[arg(value_name = "WASM")]
        wasm: Option<String>,
        /// Path to a TOML campaign definition file. Precedence: explicit CLI flags
        /// override config values; config values override built-in defaults.
        #[arg(long, value_name = "FILE")]
        config: Option<String>,
        /// Deterministic seed (u64; default: 0)
        #[arg(long, value_name = "N")]
        seed: Option<u64>,
        /// Number of cases to execute (default: 100)
        #[arg(long, value_name = "N")]
        cases: Option<usize>,
        /// Restrict the campaign to one exported function
        #[arg(long, value_name = "NAME")]
        function: Option<String>,
        /// Directory for finding artifacts (default: ./sdkt-fuzz-artifacts)
        #[arg(long, value_name = "DIR")]
        artifact_dir: Option<String>,
        /// Authorization mode for every case: no-auth | correct-auth |
        /// wrong-auth (default: no-auth; see the sdkt-fuzz docs for exact semantics)
        #[arg(long, value_name = "MODE")]
        auth: Option<String>,
        /// Declare that a function must succeed: --expect-success NAME
        /// (repeatable). Violations become RETURN_MISMATCH or
        /// UNEXPECTED_ERROR findings.
        #[arg(long, value_name = "FN", action = clap::ArgAction::Append)]
        expect_success: Vec<String>,
        /// Declare that a function must fail: --expect-error FN:TYPE:CODE
        /// (repeatable), e.g. --expect-error bump:Auth:6
        #[arg(long, value_name = "FN:TYPE:CODE", action = clap::ArgAction::Append)]
        expect_error: Vec<String>,
        /// Number of invocations in each generated multi-step sequence (>= 2;
        /// requires --sequence-every)
        #[arg(long, value_name = "N")]
        sequence_length: Option<usize>,
        /// Execute every N-th case as a multi-step sequence (>= 1; requires
        /// --sequence-length)
        #[arg(long, value_name = "N")]
        sequence_every: Option<usize>,
        /// Map budget-class host errors to RESOURCE_LIMIT findings instead
        /// of UNEXPECTED_ERROR. Opt-in; default off — resource exhaustion
        /// is an outcome, not a verdict. Run-level: applies to every
        /// expectation declared for this run.
        #[arg(long)]
        resource_limit_is_finding: bool,
        /// Cap the per-case host budget at CPU:MEM instruction ceilings
        /// (deterministic, not network-faithful) so the budget-exhaustion
        /// path can be exercised at a known limit, e.g. --budget-capped 1:1
        #[arg(long, value_name = "CPU:MEM")]
        budget_capped: Option<String>,
        /// Replay every written artifact to verify determinism
        #[arg(long)]
        replay: bool,
        /// Plan the campaign and print the case plan (case id, function,
        /// mutation operators, auth mode) without executing anything or
        /// writing artifacts
        #[arg(long, conflicts_with = "replay")]
        dry_run: bool,
        /// Output format (pretty | json | jsonl)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Replay a finding artifact against its WASM and verify it reproduces
    Replay {
        /// Path to the finding artifact (JSON)
        #[arg(value_name = "ARTIFACT")]
        artifact: String,
        /// Path to the campaign WASM the artifact was produced from
        #[arg(long, value_name = "WASM")]
        wasm: String,
        /// Output format (pretty | json | jsonl)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Compare two campaign evidence files and report new, fixed, and
    /// persisting findings (read-only; exits 1 when new findings exist)
    Compare {
        /// Path to the baseline campaign evidence JSON
        #[arg(long, value_name = "FILE")]
        baseline: String,
        /// Path to the new campaign evidence JSON
        #[arg(long, value_name = "FILE")]
        new: String,
        /// Output format (pretty | json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum GenerateAction {
    /// Generate a typed Rust client from a compiled contract's ContractSpec
    Client {
        /// Path to the compiled contract WASM file
        #[arg(
            value_name = "WASM",
            required_unless_present = "contract",
            conflicts_with = "contract"
        )]
        wasm: Option<String>,
        /// Fetch the deployed contract's WASM from the network by contract ID (C...)
        #[arg(long, value_name = "CONTRACT_ID", conflicts_with = "wasm")]
        contract: Option<String>,
        /// Network to query when --contract is used (testnet | mainnet | futurenet)
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Output file path (prints to stdout if omitted)
        #[arg(short, long, value_name = "PATH")]
        output: Option<String>,
        /// Skip functions with unsupported types instead of aborting
        #[arg(long)]
        skip_unsupported: bool,
        #[command(flatten)]
        net: NetworkArgs,
    },
}

#[derive(Subcommand)]
enum IdentityAction {
    /// Generate a new ED25519 identity
    Generate {
        name: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    Import {
        name: String,
        /// Secret key, or `-` to read it from stdin (keeps the secret out of
        /// the process argv / `ps` output — the path CI smoke jobs need).
        ///
        /// DEPRECATED (issue #64): passing the secret as a positional argv
        /// value exposes it to shell history, `ps` output, and CI logs.
        /// Prefer `sdkt identity import <name> -` and pipe the secret on
        /// stdin. The argv path still works but prints a deprecation
        /// warning on stderr.
        secret: String,
    },
    /// List all saved identities
    List {
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Show a single identity by name
    Show {
        /// Identity name
        #[arg(value_name = "NAME")]
        name: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    Delete {
        /// Identity name
        #[arg(value_name = "NAME")]
        name: String,
    },
    Default {
        /// Identity name
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Fund an identity via the Stellar Testnet Friendbot.
    Fund {
        name: String,
        /// Network profile name (must have a Friendbot URL configured).
        #[arg(long)]
        network_profile: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum PluginAction {
    /// Scaffold a new sdkt-audit plugin rule crate
    Init {
        /// Plugin rule project name (directory). The rule id is derived from
        /// this name (e.g. my-rule → MY-RULE-001).
        name: String,
        /// Overwrite existing directory
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// List installed plugins
    List {
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Show metadata for an installed plugin
    Show {
        /// Plugin ID
        #[arg(value_name = "ID")]
        id: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Install a plugin from a local artifact + sibling plugin.toml, or from a
    /// `.sdktplugin` bundle (verified before anything is installed)
    Install {
        /// Path to the local plugin artifact (.so/.dylib/.dll/.wasm) or `.sdktplugin` bundle
        source: String,
        /// Override the plugin id from metadata (rarely needed)
        #[arg(long)]
        id: Option<String>,
        /// Overwrite an existing install of the same id
        #[arg(long)]
        force: bool,
        /// Require the bundle to be signed by this Ed25519 public key file (32 bytes, raw);
        /// unsigned bundles are refused
        #[arg(long)]
        public_key: Option<String>,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Remove an installed plugin by id (idempotent)
    Remove {
        /// Plugin ID
        #[arg(value_name = "ID")]
        id: String,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Update an installed plugin from a new local artifact, or from a
    /// `.sdktplugin` bundle (verified before anything is updated)
    Update {
        id: String,
        /// Path to the new local artifact or `.sdktplugin` bundle
        source: String,
        /// Require the bundle to be signed by this Ed25519 public key file (32 bytes, raw);
        /// unsigned bundles are refused. Only applies to `.sdktplugin` bundles.
        #[arg(long)]
        public_key: Option<String>,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Pack a plugin directory into a `.sdktplugin` bundle
    Pack {
        /// Path to the plugin directory (must contain plugin.toml + artifact)
        source: String,
        /// Output bundle path (defaults to <id>-<version>.sdktplugin in current dir)
        #[arg(long)]
        output: Option<String>,
        /// Optional Ed25519 secret key file for signing (32 bytes, raw)
        #[arg(long)]
        secret_key: Option<String>,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Verify a `.sdktplugin` bundle's integrity and signature
    VerifyBundle {
        /// Path to the `.sdktplugin` bundle
        bundle: String,
        /// Optional Ed25519 public key file for signature verification (32 bytes, raw)
        #[arg(long)]
        public_key: Option<String>,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Run end-to-end diagnostics and self-check on an installed plugin, directory, or bundle
    Doctor {
        /// Target plugin id, directory, or .sdktplugin bundle
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        target: Option<String>,
        /// Run doctor across all installed plugins in the store
        #[arg(long)]
        all: bool,
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum WasmAction {
    /// Inspect a local WASM contract file offline
    Inspect {
        /// Path to the WASM file to inspect
        file: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Inspect WASM metadata for a deployed contract
    Metadata {
        #[arg(short, long)]
        contract: String,
        /// Network to fetch the on-chain contract from (testnet | mainnet | futurenet)
        #[arg(
            short,
            long,
            value_name = "NETWORK",
            conflicts_with = "rpc_url",
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Force bypass the cache and fetch fresh from RPC
        #[arg(long, default_value_t = false)]
        refresh: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(flatten)]
        net: NetworkArgs,
    },
    /// Manage the local WASM cache
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Show stats about the cache (size, item count)
    Info {
        #[arg(short, long, default_value = "testnet")]
        network: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// List every entry in the cache for the network
    List {
        #[arg(short, long, default_value = "testnet")]
        network: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Remove a specific hash from the cache
    Remove {
        /// 64-character hex SHA256 hash of the WASM artifact
        #[arg(value_name = "HASH")]
        hash: String,
        #[arg(short, long, default_value = "testnet")]
        network: String,
    },
    /// Clear all items in the cache for the network
    Clear {
        #[arg(short, long, default_value = "testnet")]
        network: String,
    },
}

#[derive(Subcommand)]
enum FeeAction {
    Estimate {
        /// Network: testnet, mainnet, standalone
        #[arg(short, long, default_value = "testnet")]
        network: String,
        /// Comma-separated recent base fees in stroops (e.g. "100,120,110"). Optional if --rpc is used.
        #[arg(short, long, value_name = "FEES")]
        base_fees: Option<String>,
        /// Fetch fee statistics directly from Soroban RPC instead of manual base fees
        #[arg(long, default_value_t = false)]
        rpc: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum TxAction {
    Inspect {
        hash: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Validate a transaction envelope offline (pre-flight checks)
    Validate {
        /// Base64 XDR transaction envelope or path to a file containing it
        #[arg(short, long)]
        envelope: String,
        /// Verify each supplied signer's signature cryptographically (offline, no RPC)
        #[arg(long)]
        verify_signatures: bool,
        /// Ed25519 public key (G...) whose signature must verify; repeatable, required with --verify-signatures
        #[arg(long, value_name = "G...")]
        signer: Vec<String>,
        /// Network: testnet | mainnet | futurenet | custom:<passphrase> (mutually exclusive with --network-profile and --network-passphrase; defaults to testnet)
        #[arg(
            short,
            long,
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Show a transaction envelope in human-readable form (offline)
    ///
    /// Renders source, sequence, fee, memo, each operation (contract calls
    /// with decoded arguments), the Soroban footprint and attached signatures,
    /// so an envelope can be reviewed before `tx sign` or `tx submit`.
    Decode {
        /// Base64 XDR transaction envelope or path to a file containing it
        envelope: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Wrap a V1 transaction envelope with a fee-bump envelope (offline)
    Wrap {
        /// Base64 XDR transaction envelope or path to a file containing it
        #[arg(short, long)]
        envelope: String,
        /// Identity name or G... account that will pay the outer fee
        #[arg(long, value_name = "ACCOUNT")]
        fee_source: String,
        /// Total fee in stroops paid by the fee source
        #[arg(long, value_name = "STROOPS")]
        fee: i64,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Simulate a transaction envelope without submitting it
    Simulate {
        /// Base64 XDR transaction envelope or path to a file containing it
        #[arg(short, long)]
        envelope: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Path to contract WASM for ABI-aware result decoding
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via path) for
        /// result decoding. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        /// Decode and display required authorization entries from the simulation
        #[arg(long)]
        show_auths: bool,
    },
    /// Submit a transaction envelope to the network, optionally waiting
    Submit {
        /// Base64 XDR transaction envelope or path to a file containing it
        #[arg(short, long)]
        envelope: String,
        /// Wait and poll until the transaction settles
        #[arg(short, long)]
        wait: bool,
        /// Timeout in seconds while waiting
        #[arg(short = 't', long, default_value = "60")]
        timeout: u64,
        /// Polling interval in seconds while waiting
        #[arg(short, long, default_value = "2")]
        interval: u64,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Look up a transaction by hash and report its settlement status
    ///
    /// Read-only: a single `getTransaction` lookup, or polling until
    /// settlement with `--wait`. Never signs, submits, or re-submits.
    Status {
        /// Transaction hash (64 hexadecimal characters)
        hash: String,
        /// Wait and poll until the transaction settles
        #[arg(short, long)]
        wait: bool,
        /// Timeout in seconds while waiting
        #[arg(short = 't', long, default_value = "60")]
        timeout: u64,
        /// Polling interval in seconds while waiting
        #[arg(short, long, default_value = "2")]
        interval: u64,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Path to contract WASM for ABI-aware result decoding
        #[arg(long, value_name = "WASM")]
        abi: Option<String>,
        /// Use the ABI of a deployed contract (fetched on-chain via path) for
        /// result decoding. Mutually exclusive with `--abi`.
        #[arg(long, value_name = "CONTRACT_ID")]
        abi_contract: Option<String>,
        /// Decode and display required authorization entries from the simulation
        #[arg(long)]
        show_auths: bool,
    },
    /// Build a Soroban transaction envelope XDR
    ///
    /// Offline by default: the fee is the base inclusion fee only. Pass the
    /// usual network flags (`--network-profile` / `--rpc-url`) to simulate the
    /// invocation and adopt the resource fee and footprint the network reports.
    /// An explicit `--fee` always wins over both.
    Build {
        #[arg(long)]
        source: String,
        /// Account sequence number to build against. When omitted, it is
        /// resolved automatically from the network for `--source` (requires the
        /// network/RPC flags to be resolvable, same as other RPC commands).
        #[arg(long)]
        sequence: Option<i64>,
        /// Total fee in stroops. Overrides the network-derived fee when the
        /// network flags are also given. Defaults to 100 (inclusion only).
        #[arg(long)]
        fee: Option<u32>,
        #[arg(long)]
        contract: String,
        #[arg(long)]
        function: String,
        /// Optional arguments: `type:value` (e.g. `u32:100`, `string:hello`,
        /// `bool:true`, `bytes:0a0b`). Base64-encoded ScVal strings are also
        /// accepted as-is (passthrough).
        #[arg(long)]
        arg: Vec<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Optional file path to write the output envelope XDR
        #[arg(short, long)]
        output: Option<String>,
        /// Attach a text memo (up to 28 bytes) to the built transaction.
        /// Mutually exclusive with `--memo-id`.
        #[arg(long, value_name = "TEXT")]
        memo_text: Option<String>,
        /// Attach a numeric ID memo to the built transaction.
        /// Mutually exclusive with `--memo-text`.
        #[arg(long, value_name = "ID")]
        memo_id: Option<u64>,
    },
    /// Sign a transaction envelope using a local identity ( / PR2)
    Sign {
        /// Input: base64 XDR envelope, or a path to a file containing it
        #[arg(short, long, value_name = "INPUT")]
        input: String,
        /// Output file to write the signed base64 envelope. Prints to stdout if omitted.
        #[arg(short, long, value_name = "OUTPUT")]
        output: Option<String>,
        /// Identity name to sign with. Defaults to "default".
        #[arg(short = 'I', long, default_value = "default")]
        identity: String,
        /// Network: testnet | mainnet | futurenet | custom:<passphrase> (mutually exclusive with --network-profile and --network-passphrase; defaults to testnet)
        #[arg(
            short,
            long,
            conflicts_with = "network_profile",
            conflicts_with = "network_passphrase"
        )]
        network: Option<String>,
        /// Output format
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum AccountAction {
    /// List an account's transactions from Soroban RPC `getTransactions`
    Transactions {
        /// Stellar account address (G... StrKey format)
        #[arg(value_name = "ADDRESS")]
        address: String,
        /// First ledger to scan from (inclusive). Default: latest ledger
        /// minus 100, clamped to a minimum of 1.
        #[arg(long, value_name = "N")]
        start_ledger: Option<u32>,
        /// RPC page size: transactions fetched per page (1-200, default 50)
        #[arg(
            long,
            value_name = "N",
            default_value_t = 50,
            value_parser = clap::value_parser!(u32).range(1..=200)
        )]
        limit: u32,
        /// Resume from a previous run's cursor; cannot combine with
        /// `--start-ledger`
        #[arg(long, value_name = "CURSOR")]
        cursor: Option<String>,
        /// Stop after N matching transactions (default 20)
        #[arg(long, value_name = "N", default_value_t = 20)]
        max_matches: usize,
        /// Stop after N pages fetched (default 10)
        #[arg(long, value_name = "N", default_value_t = 10)]
        max_pages: usize,
        #[arg(short, long, default_value = "pretty")]
        format: String,
        #[command(flatten)]
        net: NetworkArgs,
    },
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Register an existing contract in `.sdkt.toml` under
    /// `[contracts.<alias>]`. The entry is validated before anything is
    /// written: the alias must be new, `--path` must be a directory
    /// containing a `Cargo.toml`, every `--depends-on` must name an alias
    /// already in `[contracts]`, and every `--ctor-arg` must parse as
    /// `TYPE:VALUE`. Never overwrites an existing alias and never drops
    /// any other section of `.sdkt.toml`.
    Add {
        /// Alias for the contract in `[contracts.<alias>]`.
        alias: String,
        /// Path to the contract source directory.
        #[arg(long)]
        path: String,
        /// Alias of a contract that must deploy before this one (repeatable).
        #[arg(long)]
        depends_on: Vec<String>,
        /// Constructor argument in TYPE:VALUE format, as in `sdkt deploy
        /// --arg` (repeatable).
        #[arg(long)]
        ctor_arg: Vec<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Show deployments recorded for the selected network profile.
    Status {
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Verify every recorded deployment still matches its recorded code on-chain.
        #[arg(long)]
        verify: bool,
    },
    /// Check health for every deployment recorded on the selected network
    Health {
        /// Severity threshold that triggers failure: at_risk | critical (default: critical)
        #[arg(long, default_value = "critical", value_name = "LEVEL")]
        fail_on: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Deploy all contracts defined in the workspace. Every deployed contract
    /// is persisted to `.sdkt-deployments.json` (per network profile) so a
    /// failure mid-graph never loses the contracts that already landed.
    Deploy {
        /// Deployment salt (40 hex chars = 20 bytes). Auto-generated if omitted.
        #[arg(short, long)]
        salt: Option<String>,
        /// Skip aliases whose recorded contract ID still exists on-chain
        /// (verified via getLedgerEntries against the `.sdkt-deployments.json`
        /// record for this network profile). Resume an interrupted deploy
        /// without re-deploying (and re-paying for) what already succeeded.
        #[arg(long)]
        skip_deployed: bool,
        /// Preview the deployment without submitting anything: resolve the
        /// deploy order, predict each contract's address and WASM hash
        /// offline, and print the plan. Never signs, never touches private
        /// key material, and never writes a deployment record.
        #[arg(long)]
        dry_run: bool,
        /// Identity name to sign and pay for each contract deployment. Defaults to "default".
        #[arg(short = 'I', long, default_value = "default")]
        identity: String,
        /// Timeout in seconds while waiting for each contract deployment to settle (default 60)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Poll interval in seconds between status checks (default 1)
        #[arg(long, default_value_t = 1)]
        interval: u64,
        /// Skip the post-deploy on-chain WASM hash verification for every
        /// contract (issue #89). See `sdkt deploy --no-verify`.
        #[arg(long, default_value_t = false)]
        no_verify: bool,
        /// Preflight every deploying contract through release-assurance (Artifact,
        /// Security, and Upgrade Safety when a prior deployment record exists;
        /// Fuzz Evidence, Verification, and Contract Health are skipped) before
        /// any WASM upload begins. Aborts the entire deploy if any contract
        /// fails or errors.
        #[arg(long, default_value_t = false)]
        release_assurance: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum LockCommand {
    /// Generate `sdkt.lock` from the current build artifacts (next to
    /// `.sdkt.toml`). Requires `sdkt build` to have run first.
    Generate {
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Verify the lock file against the current on-disk artifacts.
    /// Advisory: reports drift but never fails the build.
    Verify {
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Print the contents of `sdkt.lock` if present.
    Show {
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate `.sdkt.toml` schema and semantics offline (no network calls)
    Validate {
        /// Output format (pretty or json)
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

#[derive(Subcommand)]
enum PackageCommand {
    /// Validate the local package manifest (metadata + dependency graph).
    /// Offline: never performs network or registry operations.
    Validate {
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Fetch declared dependencies into the local cache.
    /// Git deps are cloned/checked out; local `path` deps are passed through.
    /// Never builds automatically. Use `--force` to update existing checkouts.
    Fetch {
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Re-fetch / update existing checkouts instead of reusing them.
        #[arg(long)]
        force: bool,
    },
    /// Synchronize dependencies with what is available upstream and refresh the
    /// lock. `rev` deps stay pinned; `tag`/`branch` deps update when the remote
    /// commit changed. Use `--check` to report only, `--dry-run` to preview
    /// changes without touching the cache or lock.
    Update {
        #[arg(short, long, default_value = "pretty")]
        format: String,
        /// Only report available updates; do not fetch or rewrite the lock.
        #[arg(long)]
        check: bool,
        /// Compute and preview changes; do not modify the cache or lock.
        #[arg(long)]
        dry_run: bool,
    },
    /// Bundle the resolved project into a portable offline artifact: the
    /// manifest, the lockfile, and the cached git dependency checkouts. The
    /// artifact can be unpacked on another machine with `sdkt package unpack`
    /// and rebuilt without network.
    Pack {
        /// Output directory for the artifact (default: `./dist`).
        #[arg(short, long, default_value = "dist")]
        out: String,
        /// Artifact format: `tar.zst` (compressed tarball) or `dir` (directory tree).
        #[arg(long, default_value = "tar.zst")]
        format: String,
    },
    /// Reconstruct a packed bundle into a buildable tree (the other half of the
    /// `pack` round-trip). Offline: the artifact is self-contained. `--verify`
    /// checks the reconstructed tree against the bundle's `package.json`
    /// descriptor (lock sha256 + per-git-dependency integrity) and exits
    /// non-zero on any mismatch.
    Unpack {
        /// Packed artifact: a `.tar.zst` / `.tgz` bundle or a `--format dir`
        /// bundle directory.
        #[arg(value_name = "ARTIFACT")]
        artifact: String,
        /// Destination directory for the reconstructed tree (created if absent).
        #[arg(short, long, default_value = "unpacked")]
        dest: String,
        /// Verify the reconstructed tree against the bundle descriptor.
        #[arg(long)]
        verify: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Verify an unpacked bundle against its descriptor: the bundled `sdkt.lock`
    /// sha256 and every per-git-dependency integrity must match, and each
    /// checkout must have no modified tracked files. Read-only.
    VerifyBundle {
        /// Unpacked bundle directory (contains `sdkt.lock` + `package.json`).
        #[arg(value_name = "DIR")]
        dir: String,
        /// Descriptor to verify against (default: `<DIR>/package.json`).
        #[arg(long, value_name = "PACKAGE_JSON")]
        descriptor: Option<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Validate publish readiness (read-only): manifest valid, lock consistent,
    /// all cached commits present, integrity hashes match. Default is
    /// `--dry-run`; nothing is published. `--broadcast` is opt-in and only acts
    /// when a registry source is configured (none in , so it stays offline).
    Publish {
        /// Perform a read-only readiness check (default: true). No publish.
        #[arg(long, default_value_t = true)]
        dry_run: bool,
        /// Actually publish. Opt-in only; requires a configured registry source.
        #[arg(long)]
        broadcast: bool,
    },
}

#[derive(Subcommand)]
enum StorageAction {
    Check {
        /// Stellar contract ID (C... StrKey format)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        /// Repeatable: extra ledger keys (base64 XDR or hex XDR) to include in
        /// the check. The contract instance key is always included.
        /// Without these the check touches only the instance entry, so the
        /// `[storage] max_entries` batch size has nothing to chunk.
        #[arg(long, value_name = "BASE64_XDR", alias = "key")]
        key_xdr: Vec<String>,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Estimate storage rent cost for a WASM contract offline based on its ContractSpec.
    ///
    /// Computes an offline baseline storage cost breakdown per storage class
    /// (Instance, Persistent, Temporary) and total cost in stroops and XLM, using the
    /// rent approximation (100 stroops/ledger/entry).
    ///
    /// Note: This is an offline baseline derived from the contract's declared ABI.
    /// Dynamic runtime entries (e.g. user balances created during contract execution)
    /// cannot be predicted offline. For live on-chain storage inspection, use
    /// `sdkt storage analyze`.
    Estimate {
        /// Path to the compiled contract WASM file
        #[arg(value_name = "WASM")]
        wasm: String,
        /// Number of ledgers to estimate extension cost for (default: 17280, ~1 day at 5s/ledger).
        #[arg(short, long, default_value = "17280")]
        ledgers: u32,
        /// Output format (pretty or json).
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Analyze a contract's storage layout (Instance/Persistent/Temporary
    /// categorization, TTL summary, and per-entry detail).
    #[command(alias = "snapshot")]
    Analyze {
        /// Stellar contract ID (C... StrKey format)
        #[arg(value_name = "CONTRACT_ID")]
        contract_id: String,
        /// Repeatable: extra ledger keys (base64 XDR or hex XDR) to include in
        /// the analysis. The contract instance key is always included.
        #[arg(long, value_name = "BASE64_XDR", alias = "key")]
        key_xdr: Vec<String>,
        /// Leading symbol of a typed data key — the map/enum-variant name.
        /// Combined with `--key-arg` this builds `ScVec[symbol, args...]`,
        /// e.g. `--map-key balances --key-arg address:G...`.
        #[arg(long, value_name = "SYMBOL")]
        map_key: Option<String>,
        /// Repeatable typed key component (`TYPE:VALUE`, e.g. `address:G...`,
        /// `u32:100`) appended after `--map-key`. Requires `--map-key`.
        #[arg(long, value_name = "TYPE:VALUE")]
        key_arg: Vec<String>,
        /// Include the contract's instance-storage entry (always included by default).
        #[arg(long)]
        instance: bool,
        /// Durability of a typed data key: `persistent` (default) or `temporary`.
        #[arg(
            long,
            value_name = "persistent|temporary",
            default_value = "persistent"
        )]
        durability: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Extend the TTL of a contract's footprint via `ExtendFootprintTtl`.
    Extend {
        /// Contract whose storage footprint should have TTL extended.
        #[arg(long)]
        contract: String,
        /// Minimum TTL in ledgers: entries will live at least this many ledgers past the current ledger.
        #[arg(short, long)]
        ledgers: u32,
        /// Repeatable: extra ledger keys (base64 XDR or hex XDR) to include in
        /// the footprint. The contract instance key is always included.
        #[arg(long, value_name = "KEY")]
        key: Vec<String>,
        /// Identity name to sign the extend transaction. Defaults to "default".
        #[arg(short = 'I', long, default_value = "default")]
        identity: String,
        /// Timeout in seconds while waiting for the extend transaction to settle (default 60)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Poll interval in seconds between status checks (default 1)
        #[arg(long, default_value_t = 1)]
        interval: u64,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Restore archived contract storage via `RestoreFootprint`.
    ///
    /// Simulates the invocation that hit archived state, adopts the
    /// `restorePreamble` footprint and minimum resource fee, then signs and
    /// submits a `RestoreFootprint` transaction.
    Restore {
        /// Contract whose archived storage should be restored.
        #[arg(long)]
        contract: String,
        /// Transaction envelope (base64 XDR) of the invocation that failed due to archived state.
        #[arg(long)]
        envelope: String,
        /// Identity name to sign the restore transaction. Defaults to "default".
        #[arg(short = 'I', long, default_value = "default")]
        identity: String,
        /// Dry-run: show what would be restored without submitting.
        #[arg(long)]
        dry_run: bool,
        /// Timeout in seconds while waiting for the restore transaction to settle (default 60)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Poll interval in seconds between status checks (default 1)
        #[arg(long, default_value_t = 1)]
        interval: u64,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Read a contract's storage entry.
    ///
    /// The entry can be identified either by a complete raw `LedgerKey`
    /// (`--key-xdr`, base64 or hex) or by a typed key specification built from
    /// the contract's own types (`--map-key`/`--key-arg`, or `--instance`).
    Read {
        /// Contract ID whose storage entry should be read (C... StrKey).
        #[arg(long)]
        contract: String,
        /// Complete base64/hex-encoded `LedgerKey` (escape hatch for advanced
        /// use). Mutually exclusive with the typed key options.
        #[arg(long, value_name = "BASE64_XDR")]
        key_xdr: Option<String>,
        /// Leading symbol of a typed data key — the map/enum-variant name.
        /// Combined with `--key-arg` this builds `ScVec[symbol, args...]`,
        /// e.g. `--map-key balances --key-arg address:G...`.
        #[arg(long, value_name = "SYMBOL")]
        map_key: Option<String>,
        /// Repeatable typed key component (`TYPE:VALUE`, e.g. `address:G...`,
        /// `u32:100`) appended after `--map-key`. Requires `--map-key`.
        #[arg(long, value_name = "TYPE:VALUE")]
        key_arg: Vec<String>,
        /// Read the contract's instance-storage entry (always persistent).
        #[arg(long)]
        instance: bool,
        /// Durability of a typed data key: `persistent` (default) or `temporary`.
        #[arg(
            long,
            value_name = "persistent|temporary",
            default_value = "persistent"
        )]
        durability: String,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
    /// Diff two storage snapshots and, optionally, derive a TTL extension plan.
    ///
    /// `--old` and `--new` each point to a JSON file that is the output of
    /// `sdkt storage analyze --format json` (a serialised `StorageReport`).
    ///
    /// Without `--extend-plan` the command prints the diff entries only.
    ///
    /// With `--extend-plan` the command additionally prints the remediation
    /// plan: the contract ID, the ledger keys covering the removed/expiring
    /// entries, and a suggested `--ledgers` value.  Nothing is signed or
    /// submitted.
    ///
    /// Duplicate ledger keys within a single snapshot are rejected with an
    /// error rather than silently dropped.
    ///
    /// Exit codes: 0 in all non-error cases (including an empty plan).
    #[command(name = "storage-diff", alias = "diff")]
    StorageDiff {
        /// Path to the OLD (baseline) storage snapshot JSON file.
        #[arg(long, value_name = "FILE")]
        old: String,
        /// Path to the NEW (current) storage snapshot JSON file.
        #[arg(long, value_name = "FILE")]
        new: String,
        /// Derive and print a TTL extension plan from the diff.
        /// Prints the contract, ledger keys, and suggested --ledgers value.
        /// No transaction is built, signed, or submitted.
        #[arg(long, default_value_t = false)]
        extend_plan: bool,
        #[arg(short, long, default_value = "pretty")]
        format: String,
    },
}

/// — Contract verification report.
///
/// Serializes directly to the JSON schema defined in _PLAN.md §10.
/// `local_wasm_hash` / `local_wasm_size_bytes` / `match` are `Option` so they
/// serialize as `null` when no local WASM is supplied (OnChainOnly mode).
#[derive(Debug, serde::Serialize)]
struct VerificationReport {
    contract_id: String,
    network: String,
    on_chain_wasm_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_wasm_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_wasm_size_bytes: Option<usize>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    matches: Option<bool>,
    verification_status: String,
    explanation: String,
}

/// — Contract health / posture report.
///
/// Aggregates the existing read-only surfaces (`inspect_contract` +
/// `StorageAnalyzer`) plus optional verification into one report.
/// Serializes to the JSON schema in _PLAN.md §12.
#[derive(Debug, Clone, serde::Serialize)]
struct ContractHealthReport {
    contract_id: String,
    network: String,
    /// "healthy" | "at_risk" | "critical" (snake_case for stable parsing)
    health: String,
    /// bool when --wasm supplied, null otherwise
    #[serde(rename = "verified", skip_serializing_if = "Option::is_none")]
    verified: Option<bool>,
    on_chain_wasm_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_wasm_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_wasm_size_bytes: Option<usize>,
    storage: HealthStorage,
    /// Human-readable verdict reasons (empty when healthy)
    #[serde(default)]
    reasons: Vec<String>,
}

/// Storage subsection of [`ContractHealthReport`] (mirrors `StorageReport`
/// field names; omits `total_size_bytes`/`entries` per _PLAN.md §12).
#[derive(Debug, Clone, serde::Serialize)]
struct HealthStorage {
    total_entries: usize,
    instance_entries: usize,
    persistent_entries: usize,
    temporary_entries: usize,
    other_entries: usize,
    ttl: Option<HealthTtl>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct HealthTtl {
    minimum_ttl: u32,
    maximum_ttl: u32,
    average_ttl: u32,
    expiring_entries_count: usize,
    estimated_rent_cost: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ProjectHealthRow {
    alias: String,
    contract_id: String,
    network: String,
    health: String,
    verdict: String,
    #[serde(rename = "verified", skip_serializing_if = "Option::is_none")]
    verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum_ttl: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiring_entries_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_chain_wasm_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    short_wasm_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<HealthStorage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<ContractHealthReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthFailOn {
    AtRisk,
    Critical,
}

fn health_severity_rank(health: &str) -> u8 {
    match health {
        "critical" => 0,
        "not_found" => 1,
        "error" => 2,
        "at_risk" => 3,
        "healthy" => 4,
        _ => 5,
    }
}

fn sort_project_health_rows(items: &mut [ProjectHealthRow]) {
    items.sort_by(|a, b| {
        health_severity_rank(&a.health)
            .cmp(&health_severity_rank(&b.health))
            .then_with(|| a.alias.cmp(&b.alias))
    });
}

fn evaluate_health_rollup_failure(items: &[ProjectHealthRow], threshold: HealthFailOn) -> bool {
    items.iter().any(|item| match threshold {
        HealthFailOn::Critical => {
            item.health == "critical" || item.health == "not_found" || item.health == "error"
        }
        HealthFailOn::AtRisk => {
            item.health == "critical"
                || item.health == "not_found"
                || item.health == "error"
                || item.health == "at_risk"
        }
    })
}

fn format_short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// — Pure health-verdict derivation (no I/O, fully testable).
///
/// Rules (transparent, per _PLAN.md §10):
/// - `verified == Some(false)` → Critical (deployed != built).
/// - else `expiring_soon > 0` → AtRisk (entries near TTL expiry).
/// - else `total_entries == 0` → AtRisk (empty contract).
/// - else → Healthy.
fn derive_verdict(
    verified: Option<bool>,
    expiring_soon: usize,
    total_entries: usize,
    expiring_soon_ledgers: u32,
) -> (String, Vec<String>) {
    let mut reasons: Vec<String> = Vec::new();

    if verified == Some(false) {
        reasons.push(
            "On-chain WASM does NOT match the supplied local file. Rebuild and redeploy, \
or confirm you are comparing the correct artifact."
                .to_string(),
        );
        return ("critical".to_string(), reasons);
    }

    if expiring_soon > 0 {
        let warning_days = (u64::from(expiring_soon_ledgers) * 5).div_ceil(86_400);
        reasons.push(format!(
            "{} storage entr{} expiring soon (within ~{} day{}).",
            expiring_soon,
            if expiring_soon == 1 {
                "y is"
            } else {
                "ies are"
            },
            warning_days,
            if warning_days == 1 { "" } else { "s" }
        ));
    }

    if total_entries == 0 {
        reasons.push("Contract has no storage entries (unusual for a live contract).".to_string());
    }

    if !reasons.is_empty() {
        return ("at_risk".to_string(), reasons);
    }

    ("healthy".to_string(), reasons)
}

/// Orchestrates the contract health report (read-only).
///
/// - Offline-hashes `--wasm` first (fail-fast) when supplied.
/// - Fetches on-chain WASM hash via `sdkt-rpc::inspect_contract` (no bytecode download).
/// - Fetches storage posture via `sdkt-storage::StorageAnalyzer` (no new RPC).
/// - Reuses `verification_outcome` for the local-vs-onchain comparison.
async fn contract_health(
    client: &SorobanRpcClient,
    contract_id: &str,
    local_wasm: Option<&[u8]>,
    network: &str,
) -> Result<ContractHealthReport, String> {
    // Optional local WASM — hashed fully offline FIRST (fail fast).
    let local_hash = match local_wasm {
        Some(bytes) => {
            let meta = sdkt_wasm::parse_metadata(bytes).map_err(|e| format!("{}", e))?;
            Some((meta.hash, meta.size_bytes))
        }
        None => None,
    };

    // On-chain WASM hash only (read-only, existing RPC).
    let inspection = inspect_contract(client, contract_id)
        .await
        .map_err(|e| match e {
            sdkt_rpc::RpcError::ContractNotFound => {
                format!("contract {} not found on {}", contract_id, network)
            }
            other => format!("{}", other),
        })?;
    let on_chain_hash = inspection.wasm_hash;

    // Storage posture (read-only, existing RPC via StorageAnalyzer).
    let cfg = load_config();
    let storage_report = sdkt_storage::StorageAnalyzer::with_config(
        client.clone(),
        cfg.storage.max_entries,
        cfg.storage.ttl_warning_days,
    )
    .inspect_contract_storage(contract_id)
    .await
    .map_err(|e| format!("{}", e))?;

    // Optional -style verification (reuse existing helper, no duplicate logic).
    let verified = local_hash
        .as_ref()
        .and_then(|(h, s)| verification_outcome(&on_chain_hash, Some((h.clone(), *s))).0);

    let expiring_soon = storage_report
        .ttl_summary
        .as_ref()
        .map(|t| t.expiring_entries_count)
        .unwrap_or(0);

    let (health, reasons) = derive_verdict(
        verified,
        expiring_soon,
        storage_report.total_entries,
        // Saturating: same days→ledgers conversion as StorageAnalyzer.
        cfg.storage.ttl_warning_days.saturating_mul(17_280),
    );

    let ttl = storage_report.ttl_summary.as_ref().map(|t| HealthTtl {
        minimum_ttl: t.minimum_ttl,
        maximum_ttl: t.maximum_ttl,
        average_ttl: t.average_ttl,
        expiring_entries_count: t.expiring_entries_count,
        estimated_rent_cost: t.estimated_rent_cost,
    });

    Ok(ContractHealthReport {
        contract_id: contract_id.to_string(),
        network: network.to_string(),
        health,
        verified,
        on_chain_wasm_hash: on_chain_hash,
        local_wasm_hash: local_hash.as_ref().map(|(h, _)| h.clone()),
        local_wasm_size_bytes: local_hash.as_ref().map(|(_, s)| *s),
        storage: HealthStorage {
            total_entries: storage_report.total_entries,
            instance_entries: storage_report.instance_entries,
            persistent_entries: storage_report.persistent_entries,
            temporary_entries: storage_report.temporary_entries,
            other_entries: storage_report.other_entries,
            ttl,
        },
        reasons,
    })
}

/// Pure comparison logic for (no I/O, fully testable).
///
/// Given the on-chain hash and an optional local `(hash, size)` pair, returns
/// the `(match, status, explanation)` triple per _PLAN.md §10/§11.
fn verification_outcome(
    on_chain_hash: &str,
    local: Option<(String, usize)>,
) -> (Option<bool>, String, String) {
    match local {
        Some((ref lh, _size)) => {
            if *lh == on_chain_hash {
                (Some(true), "Verified".to_string(), String::new())
            } else {
                (
                    Some(false),
                    "Mismatch".to_string(),
                    format!(
                        "The deployed bytecode does NOT match the local file.\nOn-chain : {}\nLocal    : {}\nRebuild and redeploy, or confirm you are comparing the correct artifact.",
                        on_chain_hash, lh
                    ),
                )
            }
        }
        None => (
            None,
            "OnChainOnly".to_string(),
            "No local WASM provided; reporting on-chain hash only.".to_string(),
        ),
    }
}

/// Orchestrates contract verification ().
///
/// Fetches the on-chain WASM hash via `sdkt-rpc::inspect_contract` (no bytecode
/// download) and compares it against the offline local WASM hash from
/// `sdkt-wasm::parse_metadata`. `local_wasm` is optional: when `None`, the
/// report is `OnChainOnly` (no comparison verdict).
async fn verify_contract(
    client: &SorobanRpcClient,
    contract_id: &str,
    local_wasm: Option<&[u8]>,
    network: &str,
) -> Result<VerificationReport, String> {
    // Hash the local WASM fully offline FIRST (fail fast on bad/missing files
    // before touching the network), per _PLAN.md "Offline hashing".
    let local_hash = match local_wasm {
        Some(bytes) => {
            let meta = sdkt_wasm::parse_metadata(bytes).map_err(|e| format!("{}", e))?;
            Some((meta.hash, meta.size_bytes))
        }
        None => None,
    };

    // On-chain hash only — never download the bytecode.
    let inspection = inspect_contract(client, contract_id)
        .await
        .map_err(|e| format!("{}", e))?;

    let on_chain_hash = inspection.wasm_hash;

    // Capture report fields from the (still-owned) local hash before the
    // comparison consumes it.
    let local_wasm_hash = local_hash.as_ref().map(|(h, _)| h.clone());
    let local_wasm_size_bytes = local_hash.as_ref().map(|(_, s)| *s);

    let (matches, status, explanation) = verification_outcome(&on_chain_hash, local_hash);

    Ok(VerificationReport {
        contract_id: contract_id.to_string(),
        network: network.to_string(),
        on_chain_wasm_hash: on_chain_hash,
        local_wasm_hash,
        local_wasm_size_bytes,
        matches,
        verification_status: status,
        explanation,
    })
}

// === post-deploy verification (issue #89) ===
//
// Design decision (the issue leaves the failure semantics open): a failed
// verification is NEVER a deploy failure — the upload and create
// transactions have settled, so claiming the deploy failed would be false.
// Instead the failure is loud and machine-catchable in three ways:
//   (a) pretty output prints a hard warning on stderr naming both hashes;
//   (b) JSON output carries an explicit `"verification": {"status": "failed",
//       ...}` object (see `DeployVerification`);
//   (c) the process exits with code 3 — distinct from 0 (success), 1
//       (deploy/IO failure) and 2 (usage error) — so CI can tell "the
//       contract is on-chain but the code does not match the artifact" apart
//       from a failed deployment. No other exit code 3 exists in this CLI.

/// Exit code for "deploy settled, but post-deploy verification failed"
/// (issue #89). See the design note above.
const EXIT_VERIFICATION_FAILED: i32 = 3;

/// How many times a post-deploy verification lookup is attempted when the
/// contract is reported as not found yet, and how long to wait between
/// attempts. A just-settled create can take a moment to become visible to a
/// read RPC; the total extra wait (~1s) stays far below any deploy timeout.
const VERIFY_NOT_FOUND_ATTEMPTS: usize = 3;
const VERIFY_NOT_FOUND_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// True when a verification error means "contract not yet visible": the
/// `RpcError::ContractNotFound` display, as surfaced through
/// `verify_contract`/`inspect_contract` (the same signal
/// `contract_not_found_status` matches).
fn is_verify_not_found(e: &str) -> bool {
    e.contains("Contract not found on the network")
}

/// Status of the post-deploy on-chain WASM hash check (issue #89).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum DeployVerificationStatus {
    Verified,
    Failed,
    Skipped,
}

/// Compact outcome of the post-deploy verification (issue #89), attached to
/// deploy output as the additive `verification` field. Serializes camelCase
/// to match the surrounding deploy JSON (`wasmHash`, `contractId`, ...).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DeployVerification {
    status: DeployVerificationStatus,
    /// On-chain WASM hash, when the contract could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    on_chain_wasm_hash: Option<String>,
    /// Hash of the local artifact (or the `--wasm-hash` value), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    local_wasm_hash: Option<String>,
    /// Why verification failed, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl DeployVerification {
    fn skipped() -> Self {
        Self {
            status: DeployVerificationStatus::Skipped,
            on_chain_wasm_hash: None,
            local_wasm_hash: None,
            reason: None,
        }
    }
}

/// Verify a just-deployed contract against the artifact bytes already in
/// memory (issue #89). Reuses `verify_contract` — the same on-chain hash
/// comparison `sdkt verify` runs — so no new RPC calls exist beyond what
/// verify already makes, and the file is never read a second time.
///
/// A just-settled create can take a moment to become visible to a read RPC,
/// so a bare "contract not found" is retried briefly before it is reported
/// as a verification failure. A hash mismatch is definitive and is never
/// retried.
async fn verify_deployed_wasm(
    client: &SorobanRpcClient,
    contract_id: &str,
    wasm_bytes: &[u8],
    network: &str,
) -> DeployVerification {
    // Offline local hash for the report even when the RPC side fails, so the
    // JSON still names the artifact that was deployed.
    let local_hash = sdkt_wasm::parse_metadata(wasm_bytes).map(|m| m.hash).ok();
    let mut attempt = 0;
    loop {
        attempt += 1;
        match verify_contract(client, contract_id, Some(wasm_bytes), network).await {
            Ok(report) => {
                if report.matches == Some(true) {
                    return DeployVerification {
                        status: DeployVerificationStatus::Verified,
                        on_chain_wasm_hash: Some(report.on_chain_wasm_hash),
                        local_wasm_hash: report.local_wasm_hash,
                        reason: None,
                    };
                }
                return DeployVerification {
                    status: DeployVerificationStatus::Failed,
                    on_chain_wasm_hash: Some(report.on_chain_wasm_hash.clone()),
                    local_wasm_hash: report.local_wasm_hash.clone(),
                    reason: Some(format!(
                        "on-chain WASM hash {} does not match local artifact {}",
                        report.on_chain_wasm_hash,
                        report.local_wasm_hash.as_deref().unwrap_or("<unknown>")
                    )),
                };
            }
            Err(e) => {
                if is_verify_not_found(&e) && attempt < VERIFY_NOT_FOUND_ATTEMPTS {
                    tokio::time::sleep(VERIFY_NOT_FOUND_DELAY).await;
                    continue;
                }
                return DeployVerification {
                    status: DeployVerificationStatus::Failed,
                    on_chain_wasm_hash: None,
                    local_wasm_hash: local_hash,
                    reason: Some(format!("could not verify on-chain WASM hash: {e}")),
                };
            }
        }
    }
}

/// Same check for the create-only `--wasm-hash` path, where no local bytes
/// exist: the expected hash is the flag value itself, compared against the
/// on-chain hash from the existing inspection path (`inspect_contract`).
/// Hex is case-insensitive, so both sides are normalized before comparing —
/// an uppercase `--wasm-hash` value must not produce a false mismatch.
async fn verify_deployed_wasm_hash(
    client: &SorobanRpcClient,
    contract_id: &str,
    expected_wasm_hash: &str,
) -> DeployVerification {
    let expected = expected_wasm_hash.to_ascii_lowercase();
    let mut attempt = 0;
    loop {
        attempt += 1;
        match inspect_contract(client, contract_id).await {
            Ok(inspection) => {
                if inspection.wasm_hash.eq_ignore_ascii_case(&expected) {
                    return DeployVerification {
                        status: DeployVerificationStatus::Verified,
                        on_chain_wasm_hash: Some(inspection.wasm_hash),
                        local_wasm_hash: Some(expected),
                        reason: None,
                    };
                }
                return DeployVerification {
                    status: DeployVerificationStatus::Failed,
                    on_chain_wasm_hash: Some(inspection.wasm_hash.clone()),
                    local_wasm_hash: Some(expected.clone()),
                    reason: Some(format!(
                        "on-chain WASM hash {} does not match expected {}",
                        inspection.wasm_hash, expected
                    )),
                };
            }
            Err(e) => {
                if matches!(e, sdkt_rpc::RpcError::ContractNotFound)
                    && attempt < VERIFY_NOT_FOUND_ATTEMPTS
                {
                    tokio::time::sleep(VERIFY_NOT_FOUND_DELAY).await;
                    continue;
                }
                return DeployVerification {
                    status: DeployVerificationStatus::Failed,
                    on_chain_wasm_hash: None,
                    local_wasm_hash: Some(expected),
                    reason: Some(format!("could not verify on-chain WASM hash: {e}")),
                };
            }
        }
    }
}

/// Short network name for the verification report (issue #89), mirroring
/// `resolve_target_network`'s naming: the profile name when one was given,
/// else the well-known name for the passphrase, else "custom". The report
/// field is informational only; it never affects the RPC calls.
fn verification_network_name(profile: Option<&str>, passphrase: &str) -> String {
    if let Some(profile) = profile {
        return profile.to_string();
    }
    match passphrase {
        "Test SDF Network ; September 2015" => "testnet".to_string(),
        "Public Global Stellar Network ; September 2015" => "mainnet".to_string(),
        "Test SDF Future Network ; October 2022" => "futurenet".to_string(),
        _ => "custom".to_string(),
    }
}

/// Print the loud post-deploy verification warning (issue #89) to stderr, in
/// both pretty and JSON mode, so JSON stdout stays parseable. The deployment
/// has settled — this is not a deploy failure — but the caller exits with
/// [`EXIT_VERIFICATION_FAILED`] so CI can catch it. `recheck` names the exact
/// recheck the operator should run: for a file deploy, `sdkt verify
/// --contract <id> --wasm <file>` on the same network (which actually
/// compares the artifact); for a hash-only deploy, comparing the reported
/// on-chain hash with the original `--wasm-hash`.
fn print_verification_failure_warning(
    contract_id: &str,
    verification: &DeployVerification,
    recheck: &str,
) {
    eprintln!("Warning: post-deploy verification FAILED for {contract_id}");
    if let Some(reason) = &verification.reason {
        eprintln!("  {reason}");
    }
    eprintln!(
        "  The deployment has settled, but the deployed code could not be confirmed to match the local artifact."
    );
    eprintln!("  {recheck}");
}

/// Attach the post-deploy `verification` object to the existing deploy JSON
/// (issue #89). Additive only — the deploy fields are untouched (same
/// parse/mutate pattern as the audit report's `spec_correlated` field).
fn deploy_json_with_verification(
    res: &sdkt_rpc::DeployResult,
    verification: &DeployVerification,
) -> String {
    let mut value: serde_json::Value =
        serde_json::from_str(&sdkt_rpc::format_json(res)).unwrap_or(serde_json::json!({}));
    value["verification"] = serde_json::to_value(verification).unwrap_or(serde_json::Value::Null);
    serde_json::to_string(&value).unwrap_or_else(|_| sdkt_rpc::format_json(res))
}

// === release-assurance foundation: shared types + pure classifiers ===
// (No new engine — reuses sdkt-wasm, sdkt-audit, verify_contract, contract_health.)

/// Status of a single release-assurance check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum RaStatus {
    Pass,
    Review,
    Fail,
    Skipped,
    Error,
}

impl std::fmt::Display for RaStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            RaStatus::Pass => "PASS",
            RaStatus::Review => "REVIEW",
            RaStatus::Fail => "FAIL",
            RaStatus::Skipped => "SKIPPED",
            RaStatus::Error => "ERROR",
        };
        f.write_str(s)
    }
}

/// A single check section: status + machine-readable detail.
#[derive(Debug, serde::Serialize)]
struct RaCheck {
    status: RaStatus,
    detail: String,
}

/// Result of an on-chain check: the existing engine's report, or a classified
/// status paired with the engine's original error message.
type OnChainResult<T> = Result<T, (RaStatus, String)>;

/// Artifact section.
#[derive(Debug, serde::Serialize)]
struct ArtifactResult {
    #[serde(flatten)]
    check: RaCheck,
    /// The candidate WASM metadata (hash/size/spec), when parsed successfully.
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<sdkt_wasm::WasmMetadata>,
}

/// Security section, carrying the full audit report when run.
#[derive(Debug, serde::Serialize)]
struct SecurityResult {
    #[serde(flatten)]
    check: RaCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    audit: Option<sdkt_audit::AuditReport>,
}

/// Upgrade-safety section.
#[derive(Debug, serde::Serialize)]
struct UpgradeResult {
    #[serde(flatten)]
    check: RaCheck,
    /// Where the verdict came from: `previous WASM`, `live contract <id>`, etc.
    baseline: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<sdkt_wasm::UpgradeVerdict>,
}

/// Deployed verification section (reuses `verify_contract`'s report).
#[derive(Debug, serde::Serialize)]
struct VerifyResult {
    #[serde(flatten)]
    check: RaCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<VerificationReport>,
}

/// Contract health section (reuses `contract_health`'s report).
#[derive(Debug, serde::Serialize)]
struct HealthResult {
    #[serde(flatten)]
    check: RaCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<ContractHealthReport>,
}

/// Network fit section (compares candidate size against live `ContractMaxSizeBytes`).
#[derive(Debug, serde::Serialize)]
struct NetworkFitResult {
    #[serde(flatten)]
    check: RaCheck,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_size_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_contract_size_bytes: Option<u32>,
}

const RELEASE_ASSURANCE_SCHEMA_VERSION: u32 = 1;

/// Aggregate, machine-readable release-assurance result.
#[derive(Debug, serde::Serialize)]
struct ReleaseAssuranceReport {
    contract: Option<String>,
    network: String,
    artifact: ArtifactResult,
    security: SecurityResult,
    upgrade_safety: UpgradeResult,
    verification: VerifyResult,
    health: HealthResult,
    network_fit: NetworkFitResult,
    /// Fuzz evidence attached from a completed campaign
    /// (`--fuzz-evidence`); absent (and JSON-skipped) unless supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fuzz: Option<FuzzEvidenceResult>,
    release_status: String,
    reasons: Vec<String>,
    /// Release-assurance report format version.
    schema_version: u32,
    /// CLI that produced this report.
    tool: &'static str,
    /// Version of the CLI build that produced this report.
    version: &'static str,
}

/// Release-assurance section for a recorded fuzz campaign evidence file.
#[derive(Debug, serde::Serialize)]
struct FuzzEvidenceResult {
    #[serde(flatten)]
    check: RaCheck,
    evidence: sdkt_fuzz::CampaignEvidence,
}

/// Deterministic status from an audit report:
/// critical findings → FAIL, warnings → REVIEW, otherwise PASS.
fn audit_status(summary: &sdkt_audit::AuditSummary) -> RaStatus {
    if summary.critical > 0 {
        RaStatus::Fail
    } else if summary.warning > 0 {
        RaStatus::Review
    } else {
        RaStatus::Pass
    }
}

/// Deterministic status from an upgrade verdict.
fn upgrade_verdict_status(verdict: &sdkt_wasm::UpgradeVerdict) -> RaStatus {
    if verdict.compatible {
        RaStatus::Pass
    } else {
        RaStatus::Fail
    }
}

/// Deterministic status from a verification report's match result.
fn verification_status(matched: Option<bool>) -> RaStatus {
    match matched {
        Some(true) => RaStatus::Pass,
        Some(false) => RaStatus::Fail,
        None => RaStatus::Review,
    }
}

/// Deterministic status from a contract-health label.
fn health_status(health: &str) -> RaStatus {
    match health {
        "healthy" => RaStatus::Pass,
        "at_risk" => RaStatus::Review,
        "critical" => RaStatus::Fail,
        _ => RaStatus::Error,
    }
}

/// Aggregate the final release status from individual check statuses.
/// FAIL/Error dominate; any REVIEW/SKIPPED (with no hard failure) → REVIEW;
/// otherwise PASS.
fn aggregate_release_status(statuses: &[RaStatus]) -> String {
    if statuses
        .iter()
        .any(|s| *s == RaStatus::Fail || *s == RaStatus::Error)
    {
        return "FAIL".to_string();
    }
    if statuses
        .iter()
        .any(|s| *s == RaStatus::Review || *s == RaStatus::Skipped)
    {
        return "REVIEW".to_string();
    }
    "PASS".to_string()
}

/// Map an on-chain check error string onto a status: a missing contract is a
/// hard FAIL (blocking), any transport/engine error is an ERROR.
fn contract_not_found_status(e: &str) -> RaStatus {
    if e.contains("Contract not found") || e.contains("not found on") {
        RaStatus::Fail
    } else {
        RaStatus::Error
    }
}

/// Validates an operator-supplied byte threshold.
///
/// Thresholds are policy inputs, not network constants: SDKT ships no default
/// and hardcodes no Stellar limit. `0` would reject every artifact, so it is
/// rejected up front.
fn validate_size_threshold_bytes(value: Option<u64>, flag: &str) -> Result<(), String> {
    if value == Some(0) {
        return Err(format!(
            "{flag} must be greater than 0 (0 would reject every artifact)"
        ));
    }
    Ok(())
}

/// Validates an operator-supplied percentage threshold (finite, non-negative).
fn validate_size_threshold_pct(value: Option<f64>, flag: &str) -> Result<(), String> {
    if let Some(v) = value {
        if !v.is_finite() {
            return Err(format!("{flag} must be a finite number (got {v})"));
        }
        if v < 0.0 {
            return Err(format!("{flag} must not be negative (got {v})"));
        }
    }
    Ok(())
}

/// Renders a growth value for policy messages, including the undefined case.
fn format_growth_pct(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format!("{p}%"),
        None => "undefined (zero-byte baseline)".to_string(),
    }
}

/// Evaluate the operator-supplied size policy against a measured size pair.
///
/// Returns the violated rules (empty when satisfied). Pure, shared by
/// `sdkt diff` and `sdkt release-assurance` so both commands enforce the same
/// semantics. Boundaries are inclusive: a violation requires size `>` limit or
/// growth `>` pct — a value exactly at the threshold passes. `old_bytes: None`
/// means no baseline is available (growth requested without one) and is always
/// a violation rather than a silent skip. `size_delta_pct` returning `None`
/// (zero-byte baseline, non-empty candidate) is also a violation: the request
/// cannot be evaluated honestly.
fn evaluate_size_policy(
    old_bytes: Option<usize>,
    new_bytes: usize,
    max_size_bytes: Option<u64>,
    max_growth_pct: Option<f64>,
) -> Vec<String> {
    let mut violations = Vec::new();
    if let Some(max) = max_size_bytes {
        if new_bytes as u64 > max {
            violations.push(format!(
                "artifact size {} bytes exceeds --max-size-bytes {}",
                new_bytes, max
            ));
        }
    }
    if let Some(max_pct) = max_growth_pct {
        match old_bytes {
            None => violations.push(
                "--max-growth-pct requires a previous artifact (--previous-wasm) to measure growth"
                    .to_string(),
            ),
            Some(old) => match sdkt_wasm::size_delta_pct(old, new_bytes) {
                Some(pct) if pct > max_pct => violations.push(format!(
                    "size growth {} exceeds --max-growth-pct {}",
                    format_growth_pct(Some(pct)),
                    max_pct
                )),
                Some(_) => {}
                None => violations.push(format!(
                    "size growth is {} — cannot be compared against --max-growth-pct {}",
                    format_growth_pct(None),
                    max_pct
                )),
            },
        }
    }
    violations
}

/// Map a [`sdkt_wasm::SpecDiff`]'s sizes onto the shared size policy.
fn evaluate_size_policy_for_diff(
    diff: &sdkt_wasm::SpecDiff,
    max_size_bytes: Option<u64>,
    max_growth_pct: Option<f64>,
) -> Vec<String> {
    evaluate_size_policy(
        Some(diff.old.size_bytes),
        diff.new.size_bytes,
        max_size_bytes,
        max_growth_pct,
    )
}

/// Apply the opt-in size policy to a finished release-assurance report.
///
/// Mutates the artifact section (status → FAIL, violation text appended to its
/// detail) and then re-runs the existing aggregation so `release_status`,
/// `reasons`, and the process exit code stay internally consistent. No policy
/// flags ⇒ the report is returned untouched.
fn apply_size_policy_to_assurance(
    report: &mut ReleaseAssuranceReport,
    previous_wasm_path: Option<&str>,
    max_size_bytes: Option<u64>,
    max_growth_pct: Option<f64>,
) -> Result<(), String> {
    if max_size_bytes.is_none() && max_growth_pct.is_none() {
        return Ok(());
    }
    // An unparsable candidate has no measurable size; the artifact section is
    // already FAIL and the report must not be softened by policy.
    let Some(new_bytes) = report.artifact.metadata.as_ref().map(|m| m.size_bytes) else {
        return Ok(());
    };
    // Growth needs the baseline size only; a missing/unreadable file is an
    // explicit error (the caller already required --previous-wasm for growth).
    let previous_size_bytes = match (previous_wasm_path, max_growth_pct) {
        (Some(path), Some(_)) => Some(
            fs::read(path)
                .map_err(|e| format!("Failed to read previous WASM {}: {}", path, e))?
                .len(),
        ),
        _ => None,
    };
    let violations = evaluate_size_policy(
        previous_size_bytes,
        new_bytes,
        max_size_bytes,
        max_growth_pct,
    );
    if violations.is_empty() {
        return Ok(());
    }
    for v in &violations {
        report
            .artifact
            .check
            .detail
            .push_str(&format!("; size policy: {v}"));
    }
    report.artifact.check.status = RaStatus::Fail;
    // Re-aggregate with the existing model so status/reasons/exit stay coherent.
    let mut statuses = vec![
        report.artifact.check.status,
        report.security.check.status,
        report.upgrade_safety.check.status,
        report.verification.check.status,
        report.health.check.status,
        // A recorded fuzz-evidence status must survive re-aggregation.
        report
            .fuzz
            .as_ref()
            .map(|f| f.check.status)
            .unwrap_or(RaStatus::Pass),
    ];
    if report.network_fit.check.status != RaStatus::Skipped {
        statuses.push(report.network_fit.check.status);
    }
    report.release_status = aggregate_release_status(&statuses);
    report.reasons.retain(|r| r != "Artifact: FAIL");
    report.reasons.insert(0, "Artifact: FAIL".to_string());
    Ok(())
}

/// Format the aggregate report pretty text.
fn format_release_assurance_pretty(r: &ReleaseAssuranceReport) -> String {
    let mut out = String::new();
    out.push_str("Soroban Release Assurance\n");
    out.push_str("────────────────────────\n");
    out.push_str(&format!("Artifact        {}\n", r.artifact.check.status));
    out.push_str(&format!("Security        {}\n", r.security.check.status));
    out.push_str(&format!(
        "Upgrade Safety  {}\n",
        r.upgrade_safety.check.status
    ));
    out.push_str(&format!(
        "Verification    {}\n",
        r.verification.check.status
    ));
    out.push_str(&format!("Contract Health {}\n", r.health.check.status));
    out.push_str(&format!("Network Fit     {}\n", r.network_fit.check.status));
    if r.network_fit.check.status == RaStatus::Fail {
        out.push_str(&format!("  {}\n", r.network_fit.check.detail));
    }
    if let Some(f) = &r.fuzz {
        out.push_str(&format!("Fuzz Evidence   {}\n", f.check.status));
    }
    out.push('\n');
    out.push_str(&format!(
        "RELEASE STATUS  {}\n",
        r.release_status.to_uppercase()
    ));
    if !r.reasons.is_empty() {
        out.push('\n');
        out.push_str("Reasons:\n");
        for reason in &r.reasons {
            out.push_str(&format!("  - {}\n", reason));
        }
    }
    out
}

/// Pretty-print the aggregate report to stdout.
fn print_release_assurance_pretty(r: &ReleaseAssuranceReport) {
    print!("{}", format_release_assurance_pretty(r));
}

/// Pretty-print the aggregate report to stderr (preserves parseable stdout in JSON mode).
fn eprint_release_assurance_pretty(r: &ReleaseAssuranceReport) {
    eprint!("{}", format_release_assurance_pretty(r));
}

/// Read-only release-assurance composition reusing the existing SDKT engines:
/// artifact (sdkt-wasm metadata) → security (sdkt-audit) → upgrade safety
/// (sdkt-wasm diff/verdict) → deployed verification (`verify_contract`) →
/// contract health (`contract_health`), aggregated into one release status.
///
/// No mutation, signing, submission, TTL extend/restore, or filesystem writes
/// are performed. The returned report is printed and exit-coded by the caller.
//
/// One parameter per `ReleaseAssurance` CLI flag; bundling would only relocate
/// the clap surface into a throwaway struct.
#[allow(clippy::too_many_arguments)]
async fn run_release_assurance(
    client: &SorobanRpcClient,
    wasm_path: &str,
    previous_wasm_path: Option<&str>,
    audit_paths: &[String],
    disable: &[String],
    contract_id: Option<&str>,
    network: &str,
    fuzz_evidence: Option<&str>,
) -> Result<ReleaseAssuranceReport, String> {
    // ---- 1. ARTIFACT (existing sdkt-wasm metadata engine, offline) ----
    let candidate_bytes = fs::read(wasm_path)
        .map_err(|e| format!("Failed to read WASM file {}: {}", wasm_path, e))?;

    let artifact = match sdkt_wasm::parse_metadata(&candidate_bytes) {
        Ok(metadata) => {
            let detail = format!(
                "valid WASM v{} ({} bytes, sha256 {})",
                metadata.version, metadata.size_bytes, metadata.hash
            );
            ArtifactResult {
                check: RaCheck {
                    status: RaStatus::Pass,
                    detail,
                },
                metadata: Some(metadata),
            }
        }
        Err(e) => ArtifactResult {
            check: RaCheck {
                status: RaStatus::Fail,
                detail: format!("{} is not valid WASM: {}", wasm_path, e),
            },
            metadata: None,
        },
    };

    // ---- 2. SECURITY (existing sdkt-audit engine, offline) ----
    let security = run_release_security(audit_paths, disable).await;

    // ---- 3. UPGRADE SAFETY (existing upgrade engine, offline vs previous or live) ----
    let upgrade = run_release_upgrade_safety(
        client,
        &candidate_bytes,
        previous_wasm_path,
        contract_id,
        network,
        &artifact,
    )
    .await;

    // ---- 4. VERIFICATION + 5. HEALTH (existing verify_contract / contract_health) ----
    // Errors carry (status, message): a not-found contract is a blocking FAIL,
    // anything else is an ERROR; both keep the engine's own message.
    let (verification, health): (
        OnChainResult<VerificationReport>,
        OnChainResult<ContractHealthReport>,
    ) = match contract_id {
        None => (
            Err((
                RaStatus::Skipped,
                "--contract not supplied; on-chain check skipped".to_string(),
            )),
            Err((
                RaStatus::Skipped,
                "--contract not supplied; on-chain check skipped".to_string(),
            )),
        ),
        Some(_) if artifact.check.status != RaStatus::Pass => (
            Err((
                RaStatus::Skipped,
                "candidate WASM artifact is invalid; on-chain check skipped".to_string(),
            )),
            Err((
                RaStatus::Skipped,
                "candidate WASM artifact is invalid; on-chain check skipped".to_string(),
            )),
        ),
        Some(cid) => {
            let v = verify_contract(client, cid, Some(&candidate_bytes), network)
                .await
                .map_err(|e| (contract_not_found_status(&e), e));
            let h = contract_health(client, cid, Some(&candidate_bytes), network)
                .await
                .map_err(|e| (contract_not_found_status(&e), e));
            (v, h)
        }
    };

    let verification_result = match verification {
        Ok(report) => VerifyResult {
            check: RaCheck {
                status: verification_status(report.matches),
                detail: if report.explanation.is_empty() {
                    report.verification_status.clone()
                } else {
                    report.explanation.clone()
                },
            },
            report: Some(report),
        },
        Err((status, msg)) => VerifyResult {
            check: RaCheck {
                status,
                detail: msg,
            },
            report: None,
        },
    };

    let health_result = match health {
        Ok(report) => {
            let st = health_status(&report.health);
            let detail = if report.reasons.is_empty() {
                format!("health: {}", report.health)
            } else {
                report.reasons.join(" ")
            };
            HealthResult {
                check: RaCheck { status: st, detail },
                report: Some(report),
            }
        }
        Err((status, msg)) => HealthResult {
            check: RaCheck {
                status,
                detail: msg,
            },
            report: None,
        },
    };

    // ---- 6. NETWORK FIT (live ContractMaxSizeBytes vs candidate size) ----
    let candidate_size_bytes = artifact.metadata.as_ref().map(|m| m.size_bytes);
    let network_fit = if artifact.check.status != RaStatus::Pass {
        evaluate_network_fit(None, None, None)
    } else {
        match sdkt_rpc::network_capture::capture_network_config(client).await {
            Ok(cfg) => evaluate_network_fit(
                candidate_size_bytes,
                cfg.max_contract_size_bytes.value,
                None,
            ),
            Err(e) => evaluate_network_fit(candidate_size_bytes, None, Some(&e.to_string())),
        }
    };

    // ---- 7. FUZZ EVIDENCE (recorded, never executed here) ----
    //
    // `--fuzz-evidence` attaches the evidence JSON written by an already
    // completed `sdkt fuzz` campaign. Release assurance does not run
    // campaigns: it records what a completed one produced, and only
    // `Classification::Finding` entries count as security evidence.
    let (fuzz_evidence, fuzz_status) = read_fuzz_evidence(fuzz_evidence)?;

    let mut statuses = vec![
        artifact.check.status,
        security.check.status,
        upgrade.check.status,
        verification_result.check.status,
        health_result.check.status,
    ];
    if network_fit.check.status != RaStatus::Skipped {
        statuses.push(network_fit.check.status);
    }
    if let Some(fuzz) = fuzz_status {
        // Fold the recorded evidence status in as one more section.
        statuses.push(fuzz);
    }
    let release_status = aggregate_release_status(&statuses);

    let mut reasons = Vec::new();
    for (label, s) in [
        ("Artifact", artifact.check.status),
        ("Security", security.check.status),
        ("Upgrade Safety", upgrade.check.status),
        ("Verification", verification_result.check.status),
        ("Contract Health", health_result.check.status),
        ("Network Fit", network_fit.check.status),
    ] {
        if matches!(s, RaStatus::Fail | RaStatus::Error | RaStatus::Review) {
            reasons.push(format!("{}: {}", label, s));
        }
    }
    if let Some(s) = fuzz_status {
        if matches!(s, RaStatus::Fail | RaStatus::Error | RaStatus::Review) {
            reasons.push(format!("Fuzz Evidence: {s}"));
        }
    }

    Ok(ReleaseAssuranceReport {
        contract: contract_id.map(|c| c.to_string()),
        network: network.to_string(),
        artifact,
        security,
        upgrade_safety: upgrade,
        verification: verification_result,
        health: health_result,
        network_fit,
        fuzz: fuzz_evidence,
        release_status,
        reasons,
        schema_version: RELEASE_ASSURANCE_SCHEMA_VERSION,
        tool: "sdkt",
        version: env!("CARGO_PKG_VERSION"),
    })
}

/// Compare candidate artifact size against a captured `ContractMaxSizeBytes` limit.
///
/// - `Pass` when `candidate_size_bytes <= max_contract_size_bytes` (inclusive).
/// - `Fail` when `candidate_size_bytes > max_contract_size_bytes`, naming both byte counts.
/// - `Skipped` when either the candidate size or the network limit is unavailable.
fn evaluate_network_fit(
    candidate_size_bytes: Option<usize>,
    max_contract_size_bytes: Option<u32>,
    unavailable_reason: Option<&str>,
) -> NetworkFitResult {
    let Some(size) = candidate_size_bytes else {
        return NetworkFitResult {
            check: RaCheck {
                status: RaStatus::Skipped,
                detail: "candidate WASM artifact is invalid; network fit skipped".to_string(),
            },
            candidate_size_bytes: None,
            max_contract_size_bytes,
        };
    };
    let Some(limit) = max_contract_size_bytes else {
        let reason =
            unavailable_reason.unwrap_or("ContractMaxSizeBytes unavailable from network capture");
        return NetworkFitResult {
            check: RaCheck {
                status: RaStatus::Skipped,
                detail: format!("network limit unavailable ({reason}); network fit skipped"),
            },
            candidate_size_bytes: Some(size),
            max_contract_size_bytes: None,
        };
    };
    if size <= limit as usize {
        NetworkFitResult {
            check: RaCheck {
                status: RaStatus::Pass,
                detail: format!(
                    "candidate size {size} bytes fits within network limit {limit} bytes"
                ),
            },
            candidate_size_bytes: Some(size),
            max_contract_size_bytes: Some(limit),
        }
    } else {
        NetworkFitResult {
            check: RaCheck {
                status: RaStatus::Fail,
                detail: format!("candidate size {size} bytes exceeds network limit {limit} bytes"),
            },
            candidate_size_bytes: Some(size),
            max_contract_size_bytes: Some(limit),
        }
    }
}

/// Read a fuzz evidence JSON file produced by a completed `sdkt fuzz`
/// campaign.
///
/// Returns `(section, status)`: the section is `None` only when
/// `--fuzz-evidence` was not supplied (existing releases with no fuzz
/// section are unaffected), and the status folds into the aggregate. Only
/// `Classification::Finding` entries are security evidence; a completed
/// campaign with at least one executed case and zero findings scores `PASS`,
/// findings score `FAIL`, and incomplete or zero-case evidence scores `ERROR`.
fn read_fuzz_evidence(
    path: Option<&str>,
) -> Result<(Option<FuzzEvidenceResult>, Option<RaStatus>), String> {
    let Some(path) = path else {
        return Ok((None, None));
    };
    let file = std::fs::File::open(path)
        .map_err(|e| format!("Failed to read fuzz evidence {path}: {e}"))?;
    let evidence: sdkt_fuzz::CampaignEvidence =
        serde_json::from_reader(std::io::BufReader::new(file))
            .map_err(|e| format!("Failed to parse fuzz evidence {path}: {e}"))?;

    let status = if !evidence.campaign_completed || evidence.case_count == 0 {
        RaStatus::Error
    } else if !evidence.findings.is_empty() {
        RaStatus::Fail
    } else {
        // Completed with zero findings: a clean record, not "not executed".
        RaStatus::Pass
    };
    let detail = if !evidence.campaign_completed {
        format!(
            "fuzz campaign incomplete (campaign_completed=false, cases={})",
            evidence.case_count,
        )
    } else if evidence.case_count == 0 {
        "fuzz campaign executed 0 cases; zero-case evidence is not a passing campaign".to_string()
    } else {
        format!(
            "fuzz campaign: cases={} findings={} minimized={} artifacts={} replayed={} deterministic={}",
            evidence.case_count,
            evidence.findings.len(),
            evidence.minimized_findings,
            evidence.artifacts_available,
            evidence.replay.len(),
            evidence.deterministic,
        )
    };
    Ok((
        Some(FuzzEvidenceResult {
            check: RaCheck { status, detail },
            evidence,
        }),
        Some(status),
    ))
}

/// ---- 2. SECURITY engine reuse ----
async fn run_release_security(audit_paths: &[String], disable: &[String]) -> SecurityResult {
    if audit_paths.is_empty() {
        return SecurityResult {
            check: RaCheck {
                status: RaStatus::Skipped,
                detail: "no --audit supplied; static security audit not executed".to_string(),
            },
            audit: None,
        };
    }

    let disabled_refs: Vec<&str> = disable.iter().map(String::as_str).collect();

    let mut source_paths = Vec::new();
    for input in audit_paths {
        let input_path = std::path::Path::new(input);
        match collect_rust_sources(input_path) {
            Ok(mut files) => source_paths.append(&mut files),
            Err(e) => {
                return SecurityResult {
                    check: RaCheck {
                        status: RaStatus::Error,
                        detail: format!("Failed to discover Rust sources '{}': {}", input, e),
                    },
                    audit: None,
                };
            }
        }
    }
    source_paths.sort();
    source_paths.dedup();

    if source_paths.is_empty() {
        return SecurityResult {
            check: RaCheck {
                status: RaStatus::Error,
                detail: "No Rust source files (.rs) found in the supplied --audit paths"
                    .to_string(),
            },
            audit: None,
        };
    }

    let mut aggregate = sdkt_audit::AuditReport::default();
    for source_path in &source_paths {
        let source = match fs::read_to_string(source_path) {
            Ok(source) => source,
            Err(e) => {
                aggregate.add(sdkt_audit::Finding {
                    rule_id: "AUDIT-IO".to_string(),
                    severity: sdkt_audit::Severity::Critical,
                    message: format!("Failed to read source: {}", e),
                    location: None,
                    file: Some(source_path.display().to_string()),
                    line: None,
                });
                continue;
            }
        };

        match sdkt_audit::audit_source_with(&source, &disabled_refs) {
            Ok(report) => {
                for f in &report.findings {
                    let mut finding = f.clone();
                    finding.file = Some(source_path.display().to_string());
                    aggregate.add(finding);
                }
            }
            Err(_) => {
                aggregate.add(sdkt_audit::Finding {
                    rule_id: "AUDIT-PARSE".to_string(),
                    severity: sdkt_audit::Severity::Critical,
                    message: "Failed to parse Rust source".to_string(),
                    location: None,
                    file: Some(source_path.display().to_string()),
                    line: None,
                });
            }
        }
    }

    let status = audit_status(&aggregate.summary);
    let detail = format!(
        "{} critical, {} warning, {} info findings across {} file(s)",
        aggregate.summary.critical,
        aggregate.summary.warning,
        aggregate.summary.info,
        source_paths.len()
    );

    SecurityResult {
        check: RaCheck { status, detail },
        audit: Some(aggregate),
    }
}

/// ---- 3. UPGRADE SAFETY engine reuse ----
async fn run_release_upgrade_safety(
    client: &SorobanRpcClient,
    candidate_bytes: &[u8],
    previous_wasm_path: Option<&str>,
    contract_id: Option<&str>,
    network: &str,
    artifact: &ArtifactResult,
) -> UpgradeResult {
    if artifact.check.status != RaStatus::Pass {
        return UpgradeResult {
            check: RaCheck {
                status: RaStatus::Skipped,
                detail: "candidate WASM artifact is invalid; upgrade-safety skipped".to_string(),
            },
            baseline: "none".to_string(),
            verdict: None,
        };
    }

    if let Some(prev_path) = previous_wasm_path {
        match fs::read(prev_path) {
            Ok(prev_bytes) => match sdkt_wasm::upgrade_safety_wasm(&prev_bytes, candidate_bytes) {
                Ok(verdict) => {
                    let detail = if verdict.compatible {
                        format!(
                            "compatible ({} breaking, {} non-breaking)",
                            verdict.breaking_changes.len(),
                            verdict.non_breaking_changes.len()
                        )
                    } else {
                        format!(
                            "INCOMPATIBLE ({} breaking changes)",
                            verdict.breaking_changes.len()
                        )
                    };
                    UpgradeResult {
                        check: RaCheck {
                            status: upgrade_verdict_status(&verdict),
                            detail,
                        },
                        baseline: format!("previous WASM {}", prev_path),
                        verdict: Some(verdict),
                    }
                }
                Err(e) => UpgradeResult {
                    check: RaCheck {
                        status: RaStatus::Error,
                        detail: format!("failed to diff baseline WASM: {}", e),
                    },
                    baseline: format!("previous WASM {}", prev_path),
                    verdict: None,
                },
            },
            Err(e) => UpgradeResult {
                check: RaCheck {
                    status: RaStatus::Error,
                    detail: format!("Failed to read previous WASM {}: {}", prev_path, e),
                },
                baseline: format!("previous WASM {}", prev_path),
                verdict: None,
            },
        }
    } else if let Some(cid) = contract_id {
        // Offline upgrade-safety needs a baseline: fetch the deployed WASM.
        match upgrade_assurance_against_deployed(client, cid, candidate_bytes, network).await {
            Ok((_diff, verdict, wasm_hash)) => {
                let detail = if verdict.compatible {
                    format!(
                        "compatible vs live {} ({} breaking, {} non-breaking)",
                        wasm_hash,
                        verdict.breaking_changes.len(),
                        verdict.non_breaking_changes.len()
                    )
                } else {
                    format!(
                        "INCOMPATIBLE vs live {} ({} breaking changes)",
                        wasm_hash,
                        verdict.breaking_changes.len()
                    )
                };
                UpgradeResult {
                    check: RaCheck {
                        status: upgrade_verdict_status(&verdict),
                        detail,
                    },
                    baseline: format!("live contract {}", cid),
                    verdict: Some(verdict),
                }
            }
            Err(e) => UpgradeResult {
                check: RaCheck {
                    status: contract_not_found_status(&e),
                    detail: e,
                },
                baseline: format!("live contract {}", cid),
                verdict: None,
            },
        }
    } else {
        UpgradeResult {
            check: RaCheck {
                status: RaStatus::Skipped,
                detail: "no --previous-wasm and no --contract; upgrade-safety needs a baseline (off-line diff vs on-chain)".to_string(),
            },
            baseline: "none".to_string(),
            verdict: None,
        }
    }
}

/// Guard that deletes a temporary file on drop so fetched previous-WASM bytes
/// for `sdkt project deploy --release-assurance` are always cleaned up (#545).
struct TempFileDropGuard(std::path::PathBuf);

impl Drop for TempFileDropGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Preflight every deploying contract through `run_release_assurance` before
/// any upload begins (#545).
///
/// Sections executed: Artifact, Security (against `contract.path`), and Upgrade
/// Safety (when a prior deployment record exists for the alias, fetching the
/// deployed bytes via `inspect_contract` -> `get_wasm_bytecode` into a temp
/// file cleaned up on exit). Fuzz Evidence, Verification, and Contract Health
/// are skipped by construction (`contract_id: None`, `fuzz_evidence: None`).
async fn preflight_project_release_assurance(
    client: &SorobanRpcClient,
    deploying: &[sdkt_core::project::ResolvedContract],
    record_file: &sdkt_core::deployment::DeploymentRecordFile,
    network_key: &str,
    network_name: &str,
    fmt: OutputFormat,
) -> Result<(), String> {
    for contract in deploying {
        let wasm_str = contract.wasm_artifact.to_string_lossy().into_owned();
        if !contract.wasm_artifact.exists() {
            return Err(format!(
                "release-assurance preflight failed for '{}': unreadable WASM '{}'",
                contract.alias, wasm_str
            ));
        }

        // If a deployment record exists for this alias, fetch the deployed
        // WASM bytes via inspect_contract -> get_wasm_bytecode into a temp file.
        let mut _temp_guard: Option<TempFileDropGuard> = None;
        let mut prev_wasm_path: Option<String> = None;
        if let Some(rec) = record_file.record_for(network_key, &contract.alias) {
            if let Ok(ins) = inspect_contract(client, &rec.contract_id).await {
                if let Ok(prev_bytes) = get_wasm_bytecode(client, &ins.wasm_hash).await {
                    let tmp_path = std::env::temp_dir().join(format!(
                        "sdkt-preflight-prev-{}-{}.wasm",
                        contract.alias,
                        std::process::id()
                    ));
                    let write_res = std::fs::write(&tmp_path, &prev_bytes);
                    write_res.map_err(|e| {
                        format!(
                            "release-assurance preflight failed for '{}': cannot write temporary previous WASM: {e}",
                            contract.alias
                        )
                    })?;
                    prev_wasm_path = Some(tmp_path.to_string_lossy().into_owned());
                    _temp_guard = Some(TempFileDropGuard(tmp_path));
                }
            }
        }

        let audit_paths = vec![contract.path.clone()];
        let report = run_release_assurance(
            client,
            &wasm_str,
            prev_wasm_path.as_deref(),
            &audit_paths,
            &[],
            None,
            network_name,
            None,
        )
        .await
        .map_err(|e| {
            format!(
                "release-assurance preflight failed for '{}': {e}",
                contract.alias
            )
        })?;

        if fmt != OutputFormat::Json {
            println!(
                "  • Preflight '{}': {} (Artifact: {}, Security: {}, Upgrade Safety: {})",
                contract.alias,
                report.release_status,
                report.artifact.check.status,
                report.security.check.status,
                report.upgrade_safety.check.status
            );
        }

        if report.release_status == "FAIL"
            || report.artifact.check.status == RaStatus::Error
            || report.security.check.status == RaStatus::Error
            || report.upgrade_safety.check.status == RaStatus::Error
        {
            let reasons = if report.reasons.is_empty() {
                report.release_status.clone()
            } else {
                report.reasons.join(", ")
            };
            return Err(format!(
                "release-assurance preflight failed for '{}': {}",
                contract.alias, reasons
            ));
        }
    }
    Ok(())
}

/// Parse a `--salt` value (40 hex chars) into a 20-byte deployment salt.
/// Shared by `deploy` and `project deploy`; validates strictly.
fn parse_salt_hex(s: &str) -> Result<[u8; 20], String> {
    let sh = s.trim();
    if sh.len() != 40 {
        return Err(format!(
            "Invalid --salt: must be 20-byte hex (40 hex chars), got length {}",
            sh.len()
        ));
    }
    if let Some(pos) = sh.chars().position(|c| !c.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid --salt: character at index {} is not a hex digit",
            pos
        ));
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = u8::from_str_radix(&sh[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("Invalid --salt hex at byte {}: {}", i, e))?;
    }
    Ok(out)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// True when an RPC URL may carry credentials, so it must never be printed
/// in a resume command: a userinfo part (`scheme://user:pass@host`), or a
/// query string / fragment, where API tokens commonly live. A plain
/// endpoint without any of those is safe to print verbatim.
fn rpc_url_may_contain_credentials(url: &str) -> bool {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..authority_end].contains('@') || rest.contains(['?', '#'])
}

/// Warning for `sdkt events --topic` when `symbol` will not match the event's
/// `topic[0]` on the wire. For a `#[contractevent]` that is its first prefix
/// topic (the snake_case event name by default), not the declared event name,
/// so querying by the name (`Transfer`) silently matches nothing when the
/// prefix differs (`transfer`). Events without prefix topics fall back to their
/// name. Returns `None` when the symbol is a wire topic of some declared event.
fn unknown_event_topic_warning(spec: &sdkt_wasm::ContractSpec, symbol: &str) -> Option<String> {
    // (declared name, topic[0] on the wire) per event.
    let events: Vec<(&str, &str)> = spec
        .events
        .iter()
        .map(|ev| {
            let wire = ev.prefix_topics.first().unwrap_or(&ev.name);
            (ev.name.as_str(), wire.as_str())
        })
        .collect();
    if events.iter().any(|(_, wire)| *wire == symbol) {
        return None;
    }
    if let Some((_, wire)) = events.iter().find(|(name, _)| *name == symbol) {
        return Some(format!(
            "Warning: '{symbol}' is the ABI name of an event, not its wire topic; \
             did you mean '{wire}'? (the wire topic is the prefix topic). Querying anyway."
        ));
    }
    let mut msg = format!("Warning: event topic '{symbol}' is not declared in the contract ABI");
    if events.is_empty() {
        msg.push_str(" (the ABI declares no events)");
    } else {
        let close = events.iter().find(|(name, wire)| {
            name.eq_ignore_ascii_case(symbol) || wire.eq_ignore_ascii_case(symbol)
        });
        if let Some((_, wire)) = close {
            msg.push_str(&format!(
                "; did you mean '{wire}'? (topics are case-sensitive)"
            ));
        }
        let mut declared: Vec<&str> = Vec::new();
        for (_, wire) in &events {
            if !declared.contains(wire) {
                declared.push(wire);
            }
        }
        msg.push_str(&format!("; declared: {}", declared.join(", ")));
    }
    msg.push_str(". Querying anyway.");
    Some(msg)
}

/// Opt-in CI gate (issue #298). Returns `true` when a finding at or above
/// `level` exists, meaning the audit must exit non-zero.
fn audit_gate_trips(level: sdkt_audit::Severity, summary: &sdkt_audit::AuditSummary) -> bool {
    match level {
        sdkt_audit::Severity::Critical => summary.critical > 0,
        sdkt_audit::Severity::Warning => summary.critical > 0 || summary.warning > 0,
        sdkt_audit::Severity::Info => summary.total > 0,
    }
}

/// Apply the gate: print the reason on stderr and exit 1 when it trips.
/// Called at every exit path of `audit` so `--format sarif` cannot bypass it.
fn apply_audit_gate(level: Option<sdkt_audit::Severity>, summary: &sdkt_audit::AuditSummary) {
    let Some(level) = level else { return };
    if !audit_gate_trips(level, summary) {
        return;
    }
    let label = match level {
        sdkt_audit::Severity::Critical => "critical",
        sdkt_audit::Severity::Warning => "warning",
        sdkt_audit::Severity::Info => "info",
    };
    eprintln!(
        "audit: findings at or above '{label}' threshold \
         ({} critical, {} warning, {} info) — failing as requested",
        summary.critical, summary.warning, summary.info
    );
    process::exit(1);
}

/// Report the result of `package unpack` / `package verify-bundle`: the bundle
/// descriptor summary plus, when requested, the round-trip verdict.
fn print_bundle_result(
    fmt: OutputFormat,
    bundle: &sdkt_core::package::PackageBundle,
    tree: &Path,
    artifact: Option<&Path>,
    descriptor: &Path,
    verified: Option<bool>,
) {
    let git_deps = bundle.entries.iter().filter(|e| e.source == "git").count();
    if fmt == OutputFormat::Json {
        let mut doc = serde_json::json!({
            "tree": tree.display().to_string(),
            "descriptor": descriptor.display().to_string(),
            "schema": bundle.schema,
            "name": bundle.name,
            "version": bundle.version,
            "format": bundle.format,
            "lock_sha256": bundle.lock_sha256,
            "dependencies": bundle.entries.len(),
            "verified": verified,
        });
        if let Some(a) = artifact {
            doc["artifact"] = serde_json::json!(a.display().to_string());
        }
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        return;
    }

    match artifact {
        Some(a) => {
            println!("Unpacked {} v{}", bundle.name, bundle.version);
            println!("  artifact:     {}", a.display());
        }
        None => println!("Bundle {} v{}", bundle.name, bundle.version),
    }
    println!("  tree:         {}", tree.display());
    println!("  descriptor:   {}", descriptor.display());
    println!("  lock sha256:  {}", bundle.lock_sha256);
    println!(
        "  dependencies: {} ({} git)",
        bundle.entries.len(),
        git_deps
    );
    match verified {
        Some(true) => println!(
            "  verification: OK — sdkt.lock sha256 and {} git checkout(s) match the descriptor",
            git_deps
        ),
        Some(false) => {
            println!("  verification: MISMATCH — the tree does not reproduce the descriptor")
        }
        None => {}
    }
}

fn parse_format_str(s: &str) -> OutputFormat {
    match s.to_lowercase().as_str() {
        "json" => OutputFormat::Json,
        "pretty" => OutputFormat::Pretty,
        other => {
            eprintln!("Invalid format '{}'. Use 'json' or 'pretty'.", other);
            process::exit(2);
        }
    }
}

/// One entry of a `--batch` file for `sdkt call`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BatchCall {
    /// Function to invoke (must exist in the ABI when one is available).
    function: String,
    /// Typed arguments in the existing `TYPE:VALUE` syntax.
    args: Vec<String>,
    /// Composite arguments as JSON arrays.
    args_json: Vec<String>,
    /// Key the decoded result is filed under in the batch output. Defaults
    /// to the function name and must be unique across the batch.
    key: String,
}

/// Parse and validate a `--batch` file's contents.
///
/// The file must contain a JSON array of objects shaped
/// `{ "function": "<NAME>", "args": [...], "args_json": [...],
/// "key": "<OPTIONAL>" }`. `args` / `args_json` are optional per entry;
/// `key` defaults to the function name and must be unique across the batch.
///
/// Every failure names the offending entry by its 0-based index, and
/// duplicate keys are rejected here — before any network call is made —
/// because the whole file is validated before execution starts.
fn parse_batch_file(text: &str) -> Result<Vec<BatchCall>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("batch file is not valid JSON: {e}"))?;
    let entries = value
        .as_array()
        .ok_or("batch file must contain a JSON array of calls")?;
    if entries.is_empty() {
        return Err("batch file contains no calls".to_string());
    }
    let mut calls = Vec::with_capacity(entries.len());
    let mut seen_keys: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("batch entry {i}: must be a JSON object"))?;
        let function = obj
            .get("function")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("batch entry {i}: missing \"function\""))?
            .to_string();
        let args = parse_batch_string_array(obj.get("args"), i, "args")?;
        let args_json = parse_batch_string_array(obj.get("args_json"), i, "args_json")?;
        let key = match obj.get("key") {
            Some(v) => v
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("batch entry {i}: \"key\" must be a non-empty string"))?
                .to_string(),
            None => function.clone(),
        };
        if let Some(prev) = seen_keys.get(&key) {
            return Err(format!(
                "batch entry {i}: duplicate key \"{key}\" (first used by batch entry {prev})"
            ));
        }
        seen_keys.insert(key.clone(), i);
        calls.push(BatchCall {
            function,
            args,
            args_json,
            key,
        });
    }
    Ok(calls)
}

/// Read one optional `args` / `args_json` field of a batch entry: absent
/// means no arguments; present must be an array of strings.
fn parse_batch_string_array(
    value: Option<&serde_json::Value>,
    index: usize,
    field: &str,
) -> Result<Vec<String>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                format!("batch entry {index}: \"{field}\" must be a JSON array of strings")
            })?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(
                    item.as_str()
                        .ok_or_else(|| {
                            format!(
                                "batch entry {index}: \"{field}\" must be a JSON array of strings"
                            )
                        })?
                        .to_string(),
                );
            }
            Ok(out)
        }
    }
}

/// Check every batch entry against the ABI spec: each entry's function must
/// be declared in the spec. Runs before any entry executes, so an unknown
/// function is a usage error naming the entry index.
fn validate_batch_functions(
    entries: &[BatchCall],
    spec: &sdkt_wasm::ContractSpec,
) -> Result<(), String> {
    for (i, entry) in entries.iter().enumerate() {
        if !spec.functions.iter().any(|f| f.name == entry.function) {
            let name = entry.function.as_str();
            return Err(format!(
                "batch entry {i}: unknown function \"{name}\" (not found in ABI)"
            ));
        }
    }
    Ok(())
}

/// Render batch results as a single JSON object mapping each entry key to
/// its decoded result, preserving file order. Built by hand (rather than
/// `serde_json::json!`) because `serde_json::Map` sorts keys unless the
/// `preserve_order` feature is enabled.
fn format_batch_json(results: &[(String, String)]) -> Result<String, String> {
    let mut out = String::from("{");
    for (i, (key, value)) in results.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).map_err(|e| e.to_string())?);
        out.push(':');
        out.push_str(&serde_json::to_string(value).map_err(|e| e.to_string())?);
    }
    out.push('}');
    Ok(out)
}

/// Execute a `--batch` file: every entry runs sequentially through the
/// same read-only simulation + ABI-decoding path as a single `sdkt call`
/// (zero-fake sequence, never signed or submitted), and one result object
/// is printed at the end.
///
/// Validation is deliberately front-loaded: the file is parsed, every
/// entry's arguments are encoded, and (when an ABI is available) every
/// function name is checked — all before the first simulation. A usage
/// problem therefore fails fast with exit code 2 and no network call is
/// made for a rejected batch. The first entry whose simulation fails stops
/// the batch with an error naming its index and function, and no result
/// object is printed.
async fn run_call_batch(
    contract_id: &str,
    alias: Option<&str>,
    batch_path: &str,
    fmt: OutputFormat,
    abi: Option<&String>,
    abi_contract: Option<&String>,
    net: &NetworkArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    use sdkt_rpc::simulate_transaction;
    use sdkt_xdr::scval_from_base64;

    let text = match std::fs::read_to_string(batch_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: cannot read batch file '{batch_path}': {e}");
            process::exit(2);
        }
    };
    let entries = match parse_batch_file(&text) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(2);
        }
    };

    // Encode every entry's arguments up front, so a bad argument is a
    // usage error before any entry runs.
    let mut entry_args: Vec<Vec<String>> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let name = entry.function.as_str();
        let mut parsed = match parse_typed_args(&entry.args, true) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error: batch entry {i} ({name}): {e}");
                process::exit(2);
            }
        };
        for json in &entry.args_json {
            match sdkt_xdr::json_args_to_base64(json) {
                Ok(mut more) => parsed.append(&mut more),
                Err(e) => {
                    eprintln!("Error: batch entry {i} ({name}): {e}");
                    process::exit(2);
                }
            }
        }
        entry_args.push(parsed);
    }

    // Resolve network config (no I/O) and the ABI spec once, before
    // executing any entry.
    let network_config = resolve_network_config(
        net.rpc_url.clone(),
        net.network_passphrase.clone(),
        net.network_profile.clone(),
    )?;
    let client = SorobanRpcClient::from_config(&network_config);
    let abi_spec = commands::abi::resolve_abi_spec(abi, abi_contract, &client)
        .await
        .map_err(Box::<dyn std::error::Error>::from)?;
    if let Some(spec) = &abi_spec {
        if let Err(e) = validate_batch_functions(&entries, spec) {
            eprintln!("Error: {e}");
            process::exit(2);
        }
    }

    let mut results: Vec<(String, String)> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let name = entry.function.as_str();
        // Read-only: zero-fake sequence, exactly as the single-call path.
        // This transaction is never signed or submitted — only simulated.
        let params = sdkt_xdr::builder::InvokeTransactionParams {
            source_account: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".into(),
            sequence: 0,
            fee: 0,
            contract_id: contract_id.to_string(),
            function: entry.function.clone(),
            args: entry_args[i].clone(),
            memo: None,
        };
        let envelope = sdkt_xdr::builder::build_invoke_transaction(&params)
            .map_err(|e| format!("batch entry {i} ({name}): failed to build transaction: {e}"))?;
        match simulate_transaction(&client, &envelope).await {
            Ok(resp) => {
                if let Some(err) = &resp.error {
                    return Err(format!("batch entry {i} ({name}): simulation error: {err}").into());
                }
                let result_raw = resp
                    .results
                    .first()
                    .map(|r| r.xdr.clone())
                    .unwrap_or_default();
                // Decode exactly as the single-call path does.
                let result_display = if result_raw.is_empty() {
                    "(void)".into()
                } else if let Some(spec) = &abi_spec {
                    match scval_from_base64(&result_raw) {
                        Some(scval) => {
                            if spec
                                .functions
                                .iter()
                                .find(|f| f.name == entry.function)
                                .is_none()
                            {
                                eprintln!(
                                    "warning: function '{name}' not found in ABI — showing raw result"
                                );
                            }
                            sdkt_xdr::abi_decode::decode_with_abi(spec, &scval, None).label
                        }
                        None => {
                            eprintln!("warning: could not parse result ScVal — showing raw result");
                            result_raw.clone()
                        }
                    }
                } else {
                    result_raw.clone()
                };
                results.push((entry.key.clone(), result_display));
            }
            Err(e) => {
                return Err(format!("batch entry {i} ({name}): RPC simulation failed: {e}").into());
            }
        }
    }

    if fmt == OutputFormat::Json {
        let results_json = format_batch_json(&results)?;
        if let Some(a) = alias {
            println!(
                "{{\"contract\":{},\"alias\":{},\"results\":{results_json}}}",
                serde_json::to_string(contract_id)?,
                serde_json::to_string(a)?,
            );
        } else {
            println!("{results_json}");
        }
    } else {
        println!("Contract:  {}", format_contract_display(contract_id, alias));
        for (entry, (_, display)) in entries.iter().zip(results.iter()) {
            println!("== {} ==", entry.key);
            println!("Function:  {}", entry.function);
            println!("Result:    {display}");
        }
    }
    Ok(())
}

/// Run `sdkt account transactions <ADDRESS>`: list an account's
/// transactions from Soroban RPC `getTransactions`.
///
/// Read-only: no signing, no submission, no Horizon request. The scan is
/// bounded (`--max-matches`, `--max-pages`, terminal empty page, exhausted cursor)
/// and results keep the RPC's ascending ledger order (oldest first).
#[allow(clippy::too_many_arguments)]
async fn run_account_transactions(
    address: String,
    start_ledger: Option<u32>,
    limit: u32,
    cursor: Option<String>,
    max_matches: usize,
    max_pages: usize,
    format: String,
    net: NetworkArgs,
) {
    if sdkt_xdr::decode_account_id(&address).is_err() {
        eprintln!("Invalid account address '{address}'. Expected a G... StrKey address.");
        process::exit(2);
    }
    if cursor.is_some() && start_ledger.is_some() {
        eprintln!(
            "--cursor cannot be combined with --start-ledger: a request carrying --cursor must omit --start-ledger; resume with the cursor alone"
        );
        process::exit(2);
    }
    if max_matches == 0 {
        eprintln!("--max-matches must be at least 1");
        process::exit(2);
    }
    if max_pages == 0 {
        eprintln!("--max-pages must be at least 1");
        process::exit(2);
    }

    let fmt = parse_format_str(&format);
    let client = resolve_rpc_client(
        net.rpc_url.clone(),
        net.network_passphrase.clone(),
        net.network_profile.clone(),
    );
    let options = AccountTransactionsOptions {
        start_ledger,
        cursor,
        limit,
        max_matches,
        max_pages,
    };
    match get_account_transactions(&client, &address, options).await {
        Ok(scan) => {
            if fmt == OutputFormat::Json {
                match serde_json::to_string(&scan) {
                    Ok(json_str) => println!("{json_str}"),
                    Err(e) => {
                        eprintln!("Error serializing account transactions: {e}");
                        process::exit(1);
                    }
                }
            } else {
                println!("Account transactions for {address}:");
                println!();
                if scan.transactions.is_empty() {
                    println!("  (no transactions in the scanned range)");
                } else {
                    for tx in &scan.transactions {
                        println!(
                            "  Ledger: {}  TxHash: {}  Status: {}  Fee: {}",
                            tx.ledger,
                            tx.tx_hash,
                            tx.status,
                            tx.fee_charged.as_deref().unwrap_or("unknown")
                        );
                    }
                }
                println!();
                println!(
                    "Scanned: {}  Matched: {}  Pages: {}",
                    scan.scanned, scan.matched, scan.pages
                );
                println!(
                    "Retention: oldestLedger {} - latestLedger {}",
                    scan.oldest_ledger, scan.latest_ledger
                );
                if let Some(cursor) = &scan.next_cursor {
                    println!("Next cursor: {cursor}");
                }
            }
        }
        Err(e) => {
            eprintln!("Error fetching account transactions: {e}");
            process::exit(1);
        }
    }
}

/// Formats a byte count for the `wasm cache list` table (`530 B`, `1.2 KB`,
/// `3.4 MB`). `None` renders as `unknown`: the entry is a half-pair whose
/// other file is missing.
fn format_cache_size(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else {
        return "unknown".to_string();
    };
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Report a build failure in the requested format and exit non-zero.
fn build_error_exit(e: &sdkt_core::build::BuildError, fmt: OutputFormat) -> ! {
    if fmt == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "success": false,
                "error": e.to_string(),
            }))
            .expect("serialize build error")
        );
    } else {
        eprintln!("Error building workspace: {}", e);
    }
    std::process::exit(1);
}

/// Validate a `(timeout, interval)` wait pair before any transaction is
/// submitted.
///
/// `interval` must be non-zero — a zero interval spins the poll loop without
/// advancing. `timeout` must cover at least one interval — a timeout below the
/// interval could never observe a settled transaction. Both errors name the
/// offending values so the operator can correct them without a source dive.
/// Callers exit with status 2 (usage error) on `Err`.
fn validate_poll_pair(timeout: u64, interval: u64) -> Result<(), String> {
    if interval == 0 {
        return Err("--interval must be greater than 0".to_string());
    }
    if timeout < interval {
        return Err(format!(
            "--timeout ({timeout}s) must be at least one --interval ({interval}s)"
        ));
    }
    Ok(())
}

/// Validate a transaction hash before any RPC call is made.
///
/// A transaction hash is the 64-character hexadecimal encoding of the 32-byte
/// transaction hash. Anything else is a usage error; `tx status` callers exit
/// with status 2 on `Err`.
fn validate_transaction_hash(hash: &str) -> Result<(), String> {
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid transaction hash '{hash}': expected 64 hexadecimal characters"
        ));
    }
    Ok(())
}

/// Map a [`sdkt_rpc::TransactionStatus`] to the `tx status` display label and
/// process exit code.
///
/// Success exits 0, a settled failure exits 1, an unknown hash exits 2, and a
/// point-in-time `Pending` lookup exits 0 — it has not failed, the operator
/// only asked whether it settled yet.
fn tx_status_label_and_exit(status: sdkt_rpc::TransactionStatus) -> (&'static str, i32) {
    match status {
        sdkt_rpc::TransactionStatus::Success => ("SUCCESS", 0),
        sdkt_rpc::TransactionStatus::Failed => ("FAILED", 1),
        sdkt_rpc::TransactionStatus::NotFound => ("NOT_FOUND", 2),
        sdkt_rpc::TransactionStatus::Pending => ("PENDING", 0),
    }
}

/// Decode a base64 `result_xdr` (`TransactionResult`) from a `getTransaction`
/// response into its JSON form, via the generic XDR decoder.
///
/// A corrupt `result_xdr` is an error naming the hash, never a silent empty
/// result; callers exit with status 2 on `Err`.
fn decode_tx_status_result(result_xdr: &str, hash: &str) -> Result<serde_json::Value, String> {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(result_xdr.trim())
        .map_err(|e| format!("invalid result_xdr for transaction {hash}: {e}"))?;
    sdkt_xdr::decode_bytes(&raw, Some("transactionresult"))
        .map_err(|e| format!("invalid result_xdr for transaction {hash}: {e}"))
}

/// Decode a base64 `result_meta_xdr` (`TransactionMeta`) the same way.
/// A corrupt `result_meta_xdr` is an error naming the hash, like the result.
fn decode_tx_status_result_meta(
    result_meta_xdr: &str,
    hash: &str,
) -> Result<serde_json::Value, String> {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(result_meta_xdr.trim())
        .map_err(|e| format!("invalid result_meta_xdr for transaction {hash}: {e}"))?;
    sdkt_xdr::decode_bytes(&raw, Some("transactionmeta"))
        .map_err(|e| format!("invalid result_meta_xdr for transaction {hash}: {e}"))
}

/// Extract the invoke return value from a settled successful transaction's
/// result metadata.
///
/// Since protocol 30 the `TransactionResult` no longer carries the return
/// value — `InvokeHostFunctionResult::Success` holds only a hash — and the
/// value lives in the Soroban transaction meta instead:
/// `SorobanTransactionMeta.return_value` (V3) or
/// `SorobanTransactionMetaV2.return_value` (V4).
///
/// Returns `None` when the meta is absent, corrupt, carries no Soroban meta,
/// or holds no return value.
fn invoke_return_scval(result_meta_xdr: &str) -> Option<stellar_xdr::ScVal> {
    use base64::Engine as _;
    use stellar_xdr::{Limits, ReadXdr, TransactionMeta};
    let raw = base64::engine::general_purpose::STANDARD
        .decode(result_meta_xdr.trim())
        .ok()?;
    let meta = TransactionMeta::from_xdr(
        &raw,
        Limits {
            depth: 64,
            len: 1_048_576,
        },
    )
    .ok()?;
    match meta {
        TransactionMeta::V3(meta) => meta.soroban_meta.map(|soroban| soroban.return_value),
        TransactionMeta::V4(meta) => meta.soroban_meta.and_then(|soroban| soroban.return_value),
        TransactionMeta::V0(_) | TransactionMeta::V1(_) | TransactionMeta::V2(_) => None,
    }
}

/// Terminate with a machine-parseable error envelope when `--format json` is
/// active, otherwise keep the human-readable stderr contract.
///
/// JSON consumers pipe `sdkt <cmd> --format json` into `jq`; a prose line on
/// stderr with empty stdout is a parse failure for them. In JSON mode the
/// error goes to stdout as `{"error": "<msg>"}` and stderr stays empty.
fn fail_cli(msg: impl AsRef<str>, json_mode: bool) -> ! {
    if json_mode {
        println!("{}", serde_json::json!({ "error": msg.as_ref() }));
    } else {
        eprintln!("{}", msg.as_ref());
    }
    process::exit(1);
}

/// Pretty-print a decoded transaction envelope for `tx decode`.
fn print_envelope_pretty(view: &sdkt_xdr::EnvelopeView) {
    println!("Transaction Envelope ({}):", view.envelope_type);
    println!("  Source:     {}", view.source);
    println!("  Sequence:   {}", view.sequence);
    println!("  Fee:        {} stroops", view.fee);
    if let Some(memo) = &view.memo {
        println!("  Memo:       {}", memo);
    }
    println!("  Operations ({}):", view.operations.len());
    for (i, op) in view.operations.iter().enumerate() {
        println!("    [{}] {}", i, op.kind);
        if let Some(source) = &op.source {
            println!("        Source:    {}", source);
        }
        if let Some(contract) = &op.contract {
            println!("        Contract:  {}", contract);
        }
        if let Some(function) = &op.function {
            println!("        Function:  {}", function);
        }
        if !op.args.is_empty() {
            println!("        Args:      {}", op.args.join(", "));
        }
        if op.auth_entries > 0 {
            println!("        Auth:      {} entries", op.auth_entries);
        }
    }
    if let Some(soroban) = &view.soroban {
        println!("  Soroban Data:");
        println!(
            "    Footprint:    {} read-only, {} read-write",
            soroban.read_only, soroban.read_write
        );
        println!("    Instructions: {}", soroban.instructions);
        println!("    Disk reads:   {} bytes", soroban.disk_read_bytes);
        println!("    Writes:       {} bytes", soroban.write_bytes);
        println!("    Resource fee: {} stroops", soroban.resource_fee);
    }
    print_signatures("  ", &view.signatures);
    if let Some(bump) = &view.fee_bump {
        println!("  Fee Bump:");
        println!("    Fee source: {}", bump.fee_source);
        println!("    Fee:        {} stroops", bump.fee);
        print_signatures("    ", &bump.signatures);
    }
}

fn print_signatures(indent: &str, signatures: &[sdkt_xdr::envelope::SignatureView]) {
    println!("{}Signatures: {}", indent, signatures.len());
    for sig in signatures {
        match &sig.signer {
            Some(signer) => println!("{}  - ed25519, {}", indent, signer),
            None => println!("{}  - hint {} (signer not in envelope)", indent, sig.hint),
        }
    }
}

/// Print the structural validation report (pretty or JSON), unchanged.
fn print_validation_report(
    report: &sdkt_core::validation::TransactionValidationReport,
    fmt: OutputFormat,
) {
    if fmt == OutputFormat::Json {
        println!("{}", serde_json::to_string(report).unwrap());
    } else {
        println!("Validation Report:");
        if report.valid {
            println!("  Status: VALID");
        } else {
            println!("  Status: INVALID");
        }
        if !report.errors.is_empty() {
            println!("  Errors:");
            for err in &report.errors {
                println!("    - {}", err.message());
            }
        }
        if !report.warnings.is_empty() {
            println!("  Warnings:");
            for warn in &report.warnings {
                println!("    - {:?}", warn);
            }
        }
    }
}

/// One signer's verification outcome for `tx validate --verify-signatures`.
#[derive(serde::Serialize)]
struct SignerVerification {
    address: String,
    hint: String,
    status: String,
    candidates: usize,
}

/// An envelope signature matching no supplied signer.
#[derive(serde::Serialize)]
struct UnmatchedSignature {
    index: usize,
    hint: String,
}

/// The full signature-verification result for one envelope.
struct SignatureVerification {
    signers: Vec<SignerVerification>,
    unmatched: Vec<UnmatchedSignature>,
}

/// The outer envelope signatures (a fee-bump envelope contributes only the
/// outer signatures, matching `verify_signature`).
fn outer_signatures(
    envelope: &stellar_xdr::TransactionEnvelope,
) -> &[stellar_xdr::DecoratedSignature] {
    match envelope {
        stellar_xdr::TransactionEnvelope::TxV0(e) => &e.signatures,
        stellar_xdr::TransactionEnvelope::Tx(e) => &e.signatures,
        stellar_xdr::TransactionEnvelope::TxFeeBump(e) => &e.signatures,
    }
}

/// Human-readable network name for the signature report.
fn network_display_name(network: &Network) -> String {
    match network {
        Network::Testnet => "testnet".to_string(),
        Network::Mainnet => "mainnet".to_string(),
        Network::Futurenet => "futurenet".to_string(),
        Network::Custom(p) => p.clone(),
    }
}

/// Verify every supplied signer against one parsed envelope (offline).
///
/// Returns the per-signer status and candidate count plus the unmatched
/// signatures. Fails only when the envelope hash cannot be computed.
fn verify_signatures_for_envelope(
    env_b64: &str,
    signers: &[PublicKeySigner],
    addresses: &[String],
    network: &Network,
) -> Result<SignatureVerification, String> {
    let envelope = <stellar_xdr::TransactionEnvelope as stellar_xdr::ReadXdr>::from_xdr_base64(
        env_b64,
        stellar_xdr::Limits::none(),
    )
    .map_err(|e| format!("invalid transaction envelope: {}", e))?;
    let opts = SigningOptions::with(network.clone());
    let mut results = Vec::new();
    let mut signer_hints: Vec<[u8; 4]> = Vec::new();
    for (address, signer) in addresses.iter().zip(signers.iter()) {
        let status = sdkt_xdr::verify_signature_status(&envelope, signer, &opts)
            .map_err(|e| format!("cannot compute envelope hash: {}", e))?;
        let pubkey = signer.public_key_bytes();
        let hint = [pubkey[28], pubkey[29], pubkey[30], pubkey[31]];
        signer_hints.push(hint);
        let candidates = outer_signatures(&envelope)
            .iter()
            .filter(|s| s.hint.0 == hint)
            .count();
        results.push(SignerVerification {
            address: address.clone(),
            hint: hex::encode(hint),
            status: status.as_str().to_string(),
            candidates,
        });
    }
    let mut unmatched = Vec::new();
    for (index, sig) in outer_signatures(&envelope).iter().enumerate() {
        if !signer_hints.contains(&sig.hint.0) {
            unmatched.push(UnmatchedSignature {
                index,
                hint: hex::encode(sig.hint.0),
            });
        }
    }
    Ok(SignatureVerification {
        signers: results,
        unmatched,
    })
}

/// Print the `Signatures:` section of a validation report.
fn print_signature_verification(v: &SignatureVerification, network: &Network) {
    println!("Signatures:");
    println!("  Network: {}", network_display_name(network));
    for s in &v.signers {
        let word = if s.candidates == 1 {
            "candidate"
        } else {
            "candidates"
        };
        println!(
            "  - {} {} hint {} ({} {})",
            s.status, s.address, s.hint, s.candidates, word
        );
    }
    for u in &v.unmatched {
        println!("  - UNMATCHED #{} hint {}", u.index, u.hint);
    }
}

/// Pretty-print a [`sdkt_storage::SnapshotDiff`] to stdout.
fn print_diff_pretty(diff: &sdkt_storage::SnapshotDiff) {
    use sdkt_storage::DiffStatus;

    println!("Storage Diff for Contract: {}", diff.contract_id);
    if diff.capture_context.as_deref() == Some("unknown") {
        println!("Capture context: unknown");
        if let Some(ref net) = diff.network {
            println!("Network:         {}", net);
        }
    } else {
        match (diff.old_ledger, diff.new_ledger, diff.ledger_delta) {
            (Some(old_l), Some(new_l), Some(delta)) => {
                println!(
                    "Capture context: old ledger {}, new ledger {} (ledger delta: {:+})",
                    old_l, new_l, delta
                );
                if let Some(ref net) = diff.network {
                    println!("Network:         {}", net);
                }
            }
            _ => {
                println!("Capture context: unknown");
                if let Some(ref net) = diff.network {
                    println!("Network:         {}", net);
                }
            }
        }
    }
    println!("Total entries: {}", diff.entries.len());

    let removed: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.status == DiffStatus::Removed)
        .collect();
    let added: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.status == DiffStatus::Added)
        .collect();
    let expiring: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.status == DiffStatus::ExpiringSoon)
        .collect();
    let value_changed: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.status == DiffStatus::ValueChanged)
        .collect();
    let unchanged: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.status == DiffStatus::Unchanged)
        .collect();

    println!(
        "  Removed:       {} | Expiring Soon: {} | Value Changed: {} | Unchanged: {}",
        removed.len(),
        expiring.len(),
        value_changed.len(),
        unchanged.len()
    );

    if !removed.is_empty() {
        println!("\nRemoved entries ({}):", removed.len());
        for e in &removed {
            println!(
                "  [removed] key={}{} (old_ttl={})",
                e.key,
                e.label
                    .as_ref()
                    .map_or(String::new(), |l| format!(" label={l}")),
                e.old_ttl.map_or("?".to_string(), |t| t.to_string())
            );
        }
    }
    if !expiring.is_empty() {
        println!("\nExpiring soon ({}):", expiring.len());
        for e in &expiring {
            let norm_str = e
                .normalized_old_ttl
                .map_or(String::new(), |n| format!(" normalized_old_ttl={n}"));
            println!(
                "  [expiring] key={}{}{} (ttl={})",
                e.key,
                e.label
                    .as_ref()
                    .map_or(String::new(), |l| format!(" label={l}")),
                norm_str,
                e.new_ttl.map_or("?".to_string(), |t| t.to_string())
            );
        }
    }
    if !added.is_empty() {
        println!("\nAdded entries ({}):", added.len());
        for e in &added {
            println!(
                "  [added] key={}{} (ttl={})",
                e.key,
                e.label
                    .as_ref()
                    .map_or(String::new(), |l| format!(" label={l}")),
                e.new_ttl.map_or("?".to_string(), |t| t.to_string())
            );
        }
    }
    if !value_changed.is_empty() {
        println!("\nValue changed ({}):", value_changed.len());
        for e in &value_changed {
            let old_short = e
                .old_value
                .as_deref()
                .map(shorten_value)
                .unwrap_or_else(|| "?".to_string());
            let new_short = e
                .new_value
                .as_deref()
                .map(shorten_value)
                .unwrap_or_else(|| "?".to_string());
            println!(
                "  [value_changed] key={}{} ttl={} (old_value={} new_value={})",
                e.key,
                e.label
                    .as_ref()
                    .map_or(String::new(), |l| format!(" label={l}")),
                e.new_ttl.map_or("?".to_string(), |t| t.to_string()),
                old_short,
                new_short
            );
        }
    }
    if !unchanged.is_empty() {
        println!("\nUnchanged entries ({}):", unchanged.len());
        for e in &unchanged {
            let norm_str = e
                .normalized_old_ttl
                .map_or(String::new(), |n| format!(" normalized_old_ttl={n}"));
            println!(
                "  [unchanged] key={}{}{} (ttl={})",
                e.key,
                e.label
                    .as_ref()
                    .map_or(String::new(), |l| format!(" label={l}")),
                norm_str,
                e.new_ttl.map_or("?".to_string(), |t| t.to_string())
            );
        }
    }
    if unchanged.is_empty()
        && removed.is_empty()
        && added.is_empty()
        && expiring.is_empty()
        && value_changed.is_empty()
    {
        println!("  (no entries)");
    }
}

/// Shorten a base64 XDR value for display: keep the first 16 and last 8
/// characters plus a SHA-256 fingerprint (first 8 hex chars) of the complete
/// value, so two distinct values sharing head, tail, and length still print
/// differently in the `[value_changed]` line.
fn shorten_value(value: &str) -> String {
    if value.len() <= 24 {
        value.to_string()
    } else {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        let fp = hasher.finalize();
        format!(
            "{}…{}#{} ({} chars)",
            &value[..16],
            &value[value.len() - 8..],
            hex::encode(&fp[..4]),
            value.len()
        )
    }
}

/// Project an ABI key name without changing the raw LedgerKey used for identity.
fn storage_key_label(raw: &str, spec: &sdkt_wasm::ContractSpec) -> String {
    use stellar_xdr::ScVal;

    let Ok(stellar_xdr::LedgerKey::ContractData(data)) = sdkt_xdr::decode_ledger_key(raw) else {
        return raw.to_string();
    };
    if matches!(data.key, ScVal::LedgerKeyContractInstance) {
        return "instance".to_string();
    }
    let (name, args): (String, &[ScVal]) = match &data.key {
        ScVal::Symbol(name) => (name.to_utf8_string_lossy(), &[]),
        ScVal::Vec(Some(items)) => match items.first() {
            Some(ScVal::Symbol(name)) => (name.to_utf8_string_lossy(), &items[1..]),
            _ => return raw.to_string(),
        },
        _ => return raw.to_string(),
    };
    let name = name.as_str();
    let mut matches =
        spec.custom_types
            .iter()
            .filter(|ty| ty.kind == "union")
            .flat_map(|ty| {
                ty.members.iter().filter_map(move |member| {
                    (member.name == name
                        && member.types.len() == args.len()
                        && member.types.iter().zip(args).all(|(ty, value)| {
                            match ty.name.as_str() {
                                "bool" => matches!(value, ScVal::Bool(_)),
                                "u32" => matches!(value, ScVal::U32(_)),
                                "i32" => matches!(value, ScVal::I32(_)),
                                "u64" => matches!(value, ScVal::U64(_)),
                                "i64" => matches!(value, ScVal::I64(_)),
                                "u128" => matches!(value, ScVal::U128(_)),
                                "i128" => matches!(value, ScVal::I128(_)),
                                "string" => matches!(value, ScVal::String(_)),
                                "symbol" => matches!(value, ScVal::Symbol(_)),
                                "address" => matches!(value, ScVal::Address(_)),
                                "bytes" => matches!(value, ScVal::Bytes(_)),
                                _ => true,
                            }
                        }))
                    .then_some((ty.name.as_str(), member))
                })
            });
    let Some((type_name, member)) = matches.next() else {
        return raw.to_string();
    };
    if matches.next().is_some() {
        return raw.to_string();
    }
    if member.types.is_empty() {
        format!("{type_name}::{}", member.name)
    } else {
        let args = member
            .types
            .iter()
            .map(|ty| ty.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!("{type_name}::{}({args})", member.name)
    }
}

/// Shared typed-argument parser used by `call`, `tx build`, and `invoke`.
///
/// Accepts `TYPE:VALUE` pairs (u32|i32|u64|i64|timepoint|duration|u128|i128|bool|string|bytes|
/// address) and returns base64-encoded `ScVal` strings ready for
/// `InvokeTransactionParams::args`. Values without a recognized `TYPE:` prefix
/// are passed through as-is (assumed pre-encoded base64 ScVal), matching the
/// historical `tx build` behavior.
/// Decode a `bytes:` hex value, shared by `parse_typed_args` and `run_encode`
/// so both report the same error for the same input. Non-ASCII input is
/// rejected up front: slicing at byte offsets would otherwise land inside a
/// multi-byte character and panic.
fn parse_hex_bytes(raw: &str) -> Result<Vec<u8>, String> {
    let hex = raw.trim();
    if !hex.is_ascii() {
        return Err(format!("invalid bytes value: {raw} (expected ASCII hex)"));
    }
    if !hex.len().is_multiple_of(2) {
        return Err(format!(
            "invalid bytes value: {raw} (hex must have an even number of digits)"
        ));
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .map_err(|_| format!("invalid bytes value: {raw} (invalid hex byte)"))
        })
        .collect()
}

fn parse_typed_args(args: &[String], strict: bool) -> Result<Vec<String>, String> {
    use sdkt_xdr::{scval_to_base64, Address, IntoScVal};
    use stellar_xdr::{Duration, TimePoint};
    let mut parsed = Vec::new();
    for a in args.iter() {
        if let Some((t, v)) = a.split_once(':') {
            let b64 = match t.to_lowercase().as_str() {
                "u32" => {
                    let n: u32 = v.parse().map_err(|_| format!("invalid u32 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "i32" => {
                    let n: i32 = v.parse().map_err(|_| format!("invalid i32 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "u64" => {
                    let n: u64 = v.parse().map_err(|_| format!("invalid u64 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "timepoint" => {
                    let n: u64 = v
                        .parse()
                        .map_err(|_| format!("invalid timepoint value: {v}"))?;
                    scval_to_base64(&TimePoint(n).into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "duration" => {
                    let n: u64 = v
                        .parse()
                        .map_err(|_| format!("invalid duration value: {v}"))?;
                    scval_to_base64(&Duration(n).into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "i64" => {
                    let n: i64 = v.parse().map_err(|_| format!("invalid i64 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "u128" => {
                    let n: u128 = v.parse().map_err(|_| format!("invalid u128 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "i128" => {
                    let n: i128 = v.parse().map_err(|_| format!("invalid i128 value: {v}"))?;
                    scval_to_base64(&n.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "bool" => {
                    let b: bool = v.parse().map_err(|_| format!("invalid bool value: {v}"))?;
                    scval_to_base64(&b.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "string" => scval_to_base64(&v.into_scval().map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?,
                "bytes" => {
                    let b = parse_hex_bytes(v)?;
                    scval_to_base64(&b.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "address" => {
                    let addr = Address::from_strkey(v)
                        .map_err(|_| format!("invalid Stellar address: {v}"))?;
                    scval_to_base64(&addr.into_scval().map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?
                }
                "symbol" => {
                    use stellar_xdr::{ScSymbol, ScVal};
                    if v.len() > 32 {
                        return Err(format!("symbol exceeds 32 bytes (got {} bytes)", v.len()));
                    }
                    if !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        return Err(
                            "invalid symbol value: use only ASCII letters, digits, and _".into(),
                        );
                    }
                    let sym_val = ScVal::Symbol(
                        ScSymbol::try_from(v).map_err(|_| "invalid symbol value".to_string())?,
                    );
                    scval_to_base64(&sym_val).map_err(|e| e.to_string())?
                }
                _ => {
                    if strict {
                        return Err(format!(
                            "unknown arg type '{t}'. Use u32|i32|u64|i64|timepoint|duration|u128|i128|bool|string|symbol|bytes|address"
                        ));
                    }
                    a.clone() // passthrough: pre-encoded base64 ScVal
                }
            };
            parsed.push(b64);
        } else if strict {
            return Err(format!(
                "invalid arg format '{a}'. Use TYPE:VALUE (e.g. u32:100, address:G...)"
            ));
        } else {
            parsed.push(a.clone());
        }
    }
    Ok(parsed)
}

/// Typed-argument type names accepted by [`parse_typed_args`] in strict
/// mode. A string element in an `--args-file` array whose prefix before
/// the first `:` is one of these is parsed as a `--args` TYPE:VALUE
/// element; any other JSON value is parsed as one `--args-json` element.
const TYPED_ARG_TYPES: &[&str] = &[
    "u32",
    "i32",
    "u64",
    "i64",
    "timepoint",
    "duration",
    "u128",
    "i128",
    "bool",
    "string",
    "symbol",
    "bytes",
    "address",
];

/// Load `--args-file` arguments (#509), shared by `sdkt call` and
/// `sdkt invoke`. Each file contains a JSON array; elements are encoded
/// in file order and files concatenate in flag order. The file is parsed
/// as JSON only — never as shell, with no expansion or interpolation.
/// Any failure is a one-line error naming the file, raised before any
/// transaction is built or submitted.
fn load_args_files(paths: &[String]) -> Result<Vec<String>, String> {
    let mut parsed = Vec::new();
    for path in paths {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("--args-file {path}: cannot read file: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| format!("--args-file {path}: invalid JSON: {e}"))?;
        let elements = value
            .as_array()
            .ok_or_else(|| format!("--args-file {path}: expected a JSON array of arguments"))?;
        for (index, element) in elements.iter().enumerate() {
            let encoded = match element {
                serde_json::Value::String(text)
                    if text.split_once(':').is_some_and(|(t, _)| {
                        TYPED_ARG_TYPES.contains(&t.to_lowercase().as_str())
                    }) =>
                {
                    parse_typed_args(std::slice::from_ref(text), true)
                }
                other => sdkt_xdr::json_args_to_base64(
                    &serde_json::Value::Array(vec![other.clone()]).to_string(),
                )
                .map_err(|e| e.to_string()),
            }
            .map_err(|e| format!("--args-file {path}: element {index}: {e}"))?;
            parsed.extend(encoded);
        }
    }
    Ok(parsed)
}

/// Assemble call/invoke arguments in documented order (#509): `--args`,
/// then `--args-json`, then `--args-file` contents in flag order.
fn assemble_call_args(
    args: &[String],
    args_json: &[String],
    args_file: &[String],
) -> Result<Vec<String>, String> {
    let mut parsed = parse_typed_args(args, true)?;
    for json in args_json {
        parsed.extend(sdkt_xdr::json_args_to_base64(json).map_err(|e| e.to_string())?);
    }
    parsed.extend(load_args_files(args_file)?);
    Ok(parsed)
}

fn render_contract_interface(spec: &sdkt_wasm::ContractSpec, markdown: bool) -> String {
    let mut out = String::new();
    let heading = if markdown {
        "# Contract Interface"
    } else {
        "Contract Interface"
    };
    out.push_str(heading);
    out.push_str("\n\n");
    out.push_str(if markdown {
        "## Functions\n\n"
    } else {
        "Functions:\n"
    });
    for function in &spec.functions {
        let params = function
            .parameters
            .iter()
            .map(|p| format!("{}: {}", p.name, p.type_.name))
            .collect::<Vec<_>>()
            .join(", ");
        let outputs = function
            .outputs
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let signature = format!(
            "{}({}) -> {}",
            function.name,
            params,
            if outputs.is_empty() { "()" } else { &outputs }
        );
        if markdown {
            out.push_str(&format!("- `{signature}`\n"));
        } else {
            out.push_str(&format!("  {}\n", signature));
        }
        if !function.doc.is_empty() {
            out.push_str(&format!("  {}\n", function.doc));
        }
    }
    if !spec.events.is_empty() {
        out.push_str(if markdown {
            "\n## Events\n\n"
        } else {
            "\nEvents:\n"
        });
        for event in &spec.events {
            out.push_str(&format!(
                "{}{}\n",
                if markdown { "- " } else { "  " },
                event.name
            ));
        }
    }
    if !spec.custom_types.is_empty() {
        out.push_str(if markdown {
            "\n## Types\n\n"
        } else {
            "\nTypes:\n"
        });
        for ty in &spec.custom_types {
            let members = ty
                .members
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "{}{}{}{}\n",
                if markdown { "- **" } else { "  " },
                ty.name,
                if markdown { "**" } else { "" },
                if members.is_empty() {
                    format!(" ({})", ty.kind)
                } else {
                    format!(" ({}) {{{}}}", ty.kind, members)
                }
            ));
            if !ty.doc.is_empty() {
                out.push_str(&format!("  {}\n", ty.doc));
            }
        }
    }
    out.trim_end().to_string()
}

/// Parse a `storage read` durability value into `ContractDataDurability`.
fn parse_durability(s: &str) -> Result<stellar_xdr::ContractDataDurability, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "persistent" | "p" => Ok(stellar_xdr::ContractDataDurability::Persistent),
        "temporary" | "temp" | "t" => Ok(stellar_xdr::ContractDataDurability::Temporary),
        other => Err(format!(
            "invalid durability '{other}' (expected persistent|temporary)"
        )),
    }
}

/// Resolve the effective base64 `LedgerKey` for `storage read` from its mutually
/// exclusive key sources: the raw `--key-xdr` escape hatch, a typed
/// `--map-key`/`--key-arg` spec, or `--instance`.
///
/// Pure (no network/I/O) so the key-construction and validation logic is
/// unit-testable without a live RPC.
fn resolve_storage_read_key(
    contract: &str,
    key_xdr: Option<&str>,
    map_key: Option<&str>,
    key_arg: &[String],
    instance: bool,
    durability: &str,
) -> Result<String, String> {
    let sources = [key_xdr.is_some(), map_key.is_some(), instance]
        .into_iter()
        .filter(|b| *b)
        .count();
    if sources == 0 {
        return Err(
            "provide a key via --key-xdr <BASE64|HEX>, --map-key <SYMBOL> \
             [--key-arg TYPE:VALUE ...], or --instance"
                .to_string(),
        );
    }
    if sources > 1 {
        return Err("specify only one of --key-xdr, --map-key, or --instance".to_string());
    }
    if !key_arg.is_empty() && map_key.is_none() {
        return Err("--key-arg requires --map-key".to_string());
    }

    if let Some(raw) = key_xdr {
        if raw.trim().is_empty() {
            return Err("--key-xdr must not be empty".to_string());
        }
        // Escape hatch: pass the raw LedgerKey through unchanged.
        return Ok(raw.to_string());
    }

    // Typed construction.
    let (key, dur) = if instance {
        // Instance storage is a single, always-persistent ledger entry.
        (
            stellar_xdr::ScVal::LedgerKeyContractInstance,
            stellar_xdr::ContractDataDurability::Persistent,
        )
    } else {
        let symbol = map_key.expect("map_key present when instance/key_xdr absent");
        let args_b64 = parse_typed_args(key_arg, true)?;
        let key = sdkt_xdr::build_map_key(symbol, &args_b64).map_err(|e| e.to_string())?;
        (key, parse_durability(durability)?)
    };

    sdkt_xdr::encode_ledger_key(&sdkt_xdr::LedgerKeyParams::ContractDataEntry {
        contract: contract.to_string(),
        key,
        durability: dur,
    })
    .map_err(|e| format!("failed to build LedgerKey: {e}"))
}

/// Resolve the list of extra `LedgerKey`s for `storage analyze` from the supplied
/// CLI arguments.
///
/// Accepts repeatable raw keys via `key_xdr` (`--key-xdr`/`--key`) and/or a typed
/// key specification via `--map-key`/`--key-arg`/`--durability`.
///
/// Validates key specifications offline without network/RPC calls.
fn resolve_storage_analyze_keys(
    contract: &str,
    key_xdr: &[String],
    map_key: Option<&str>,
    key_arg: &[String],
    durability: &str,
) -> Result<Vec<String>, String> {
    if !key_arg.is_empty() && map_key.is_none() {
        return Err("--key-arg requires --map-key".to_string());
    }

    let mut keys = Vec::new();

    for raw in key_xdr {
        if raw.trim().is_empty() {
            return Err("--key-xdr must not be empty".to_string());
        }
        // Validate that raw is valid base64 or hex XDR for a LedgerKey
        sdkt_xdr::decode_ledger_key(raw).map_err(|e| format!("invalid LedgerKey: {e}"))?;
        keys.push(raw.to_string());
    }

    if let Some(symbol) = map_key {
        let typed_key =
            resolve_storage_read_key(contract, None, Some(symbol), key_arg, false, durability)?;
        keys.push(typed_key);
    } else if durability != "persistent" {
        // Validate durability even if map_key is absent, so invalid durability flags error offline.
        parse_durability(durability)?;
    }

    Ok(keys)
}

/// Encode typed `TYPE:VALUE` values to a single base64 XDR `ScVal` string.
///
/// This is the write-direction counterpart to `sdkt decode`. Supported types
/// are the primitives this CLI already encodes elsewhere (`parse_typed_args`):
/// `u32`, `i32`, `u64`, `i64`, `timepoint`, `duration`, `u128`, `i128`, `bool`, `address`, `string`,
/// `symbol`, `bytes`. `json:<JSON>` encodes one composite value through
/// `sdkt_xdr::json_to_scval`. Exactly one value is encoded per invocation;
/// passing more than one is rejected to keep the output unambiguous.
fn run_encode(values: &[String]) -> Result<String, String> {
    if values.is_empty() {
        return Err("no input provided: pass a value like u32:100".to_string());
    }
    if values.len() > 1 {
        return Err(format!(
            "expected exactly one value, got {} — encode one value per invocation",
            values.len()
        ));
    }

    let arg = &values[0];
    let (ty, raw) = arg.split_once(':').ok_or_else(|| {
        format!("invalid arg format '{arg}'. Use TYPE:VALUE (e.g. u32:100, address:G...)")
    })?;

    use sdkt_xdr::{scval_to_base64, Address, IntoScVal};
    use stellar_xdr::{Duration, ScSymbol, ScVal, TimePoint};
    let scval = match ty.to_lowercase().as_str() {
        "u32" => raw
            .parse::<u32>()
            .map_err(|_| format!("invalid u32 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "i32" => raw
            .parse::<i32>()
            .map_err(|_| format!("invalid i32 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "u64" => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid u64 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "timepoint" => TimePoint(
            raw.parse::<u64>()
                .map_err(|_| format!("invalid timepoint value: {raw}"))?,
        )
        .into_scval()
        .map_err(|e| e.to_string())?,
        "duration" => Duration(
            raw.parse::<u64>()
                .map_err(|_| format!("invalid duration value: {raw}"))?,
        )
        .into_scval()
        .map_err(|e| e.to_string())?,
        "i64" => raw
            .parse::<i64>()
            .map_err(|_| format!("invalid i64 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "u128" => raw
            .parse::<u128>()
            .map_err(|_| format!("invalid u128 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "i128" => raw
            .parse::<i128>()
            .map_err(|_| format!("invalid i128 value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "bool" => raw
            .parse::<bool>()
            .map_err(|_| format!("invalid bool value: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "string" => raw.to_string().into_scval().map_err(|e| e.to_string())?,
        "bytes" => parse_hex_bytes(raw)?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "symbol" => {
            if raw.len() > 32 {
                return Err(format!("symbol exceeds 32 bytes (got {} bytes)", raw.len()));
            }
            if !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err("invalid symbol value: use only ASCII letters, digits, and _".into());
            }
            ScVal::Symbol(ScSymbol::try_from(raw).map_err(|_| "invalid symbol value".to_string())?)
        }
        "address" => Address::from_strkey(raw)
            .map_err(|_| format!("invalid Stellar address: {raw}"))?
            .into_scval()
            .map_err(|e| e.to_string())?,
        "json" => {
            let value: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| format!("invalid JSON in '{arg}': {e}"))?;
            sdkt_xdr::json_to_scval(&value).map_err(|e| format!("cannot encode '{arg}': {e}"))?
        }
        other => {
            return Err(format!(
                "unknown type '{other}'. Use u32|i32|u64|i64|timepoint|duration|u128|i128|bool|string|symbol|bytes|address"
            ))
        }
    };

    scval_to_base64(&scval).map_err(|e| e.to_string())
}

#[cfg(test)]
mod encode_tests {
    use super::{
        format_batch_json, parse_batch_file, parse_typed_args, run_encode,
        validate_batch_functions, validate_poll_pair,
    };

    #[test]
    fn poll_pair_defaults_are_valid() {
        // The CLI defaults (60s timeout, 1s interval) must pass validation.
        assert!(validate_poll_pair(60, 1).is_ok());
    }

    #[test]
    fn poll_pair_zero_interval_is_rejected() {
        let err = validate_poll_pair(60, 0).expect_err("zero interval must error");
        assert!(err.contains("--interval"), "{err}");
    }

    #[test]
    fn poll_pair_timeout_below_interval_is_rejected() {
        let err = validate_poll_pair(2, 5).expect_err("timeout below interval must error");
        assert!(err.contains("--timeout"), "{err}");
        assert!(err.contains("--interval"), "{err}");
        assert!(err.contains('2'), "{err}");
        assert!(err.contains('5'), "{err}");
    }

    #[test]
    fn poll_pair_equal_timeout_and_interval_is_valid() {
        // timeout == interval is the minimum valid pair (one poll).
        assert!(validate_poll_pair(5, 5).is_ok());
    }

    #[test]
    fn new_types_match_runtime_typed_arguments() {
        for input in [
            "u128:0",
            "u128:+42",
            "u128:18446744073709551617",
            "u128:340282366920938463463374607431768211455",
            "timepoint:0",
            "timepoint:1758000000",
            "timepoint:18446744073709551615",
            "duration:0",
            "duration:86400",
            "duration:18446744073709551615",
            "U128:1000000",
            "i128:0",
            "i128:-0",
            "i128:+42",
            "i128:-1000",
            "i128:18446744073709551617",
            "i128:-18446744073709551617",
            "i128:170141183460469231731687303715884105727",
            "i128:-170141183460469231731687303715884105728",
            "I128:-1",
            "bytes:000aFF",
            "ByTeS:DeAdBeEf",
            "bytes:",
            "bytes: \t\n",
            "bytes:\u{2003}000aFF\u{2003}",
            "bytes:\u{2003}",
            // The runtime parser accepts a leading plus in each radix pair.
            "bytes:+f",
            "bytes:0a+F",
        ] {
            let args = [input.to_string()];
            let encoded = run_encode(&args).unwrap_or_else(|e| panic!("{input}: {e}"));
            for strict in [false, true] {
                let runtime =
                    parse_typed_args(&args, strict).unwrap_or_else(|e| panic!("{input}: {e}"));
                assert_eq!(encoded, runtime[0], "{input} (strict={strict})");
            }
        }
    }

    #[test]
    fn parse_typed_args_rejects_non_ascii_bytes_without_panic() {
        // "a€" has an even byte length (1 + 3), so only the ASCII guard stops
        // the pair slicing from cutting into the '€'.
        for value in ["💥", "a€"] {
            let input = [format!("bytes:{value}")];
            let expected = format!("invalid bytes value: {value} (expected ASCII hex)");
            for strict in [false, true] {
                let err = parse_typed_args(&input, strict).unwrap_err();
                assert_eq!(err, expected, "strict={strict}");
            }
            assert_eq!(run_encode(&input).unwrap_err(), expected);
        }
    }

    #[test]
    fn parse_typed_args_bytes_errors_match_encode() {
        for input in ["bytes:abc", "bytes:zz", "bytes: 0g "] {
            let args = [input.to_string()];
            let encode_err = run_encode(&args).unwrap_err();
            for strict in [false, true] {
                assert_eq!(parse_typed_args(&args, strict).unwrap_err(), encode_err);
            }
        }
    }

    /// Encode a `json:` input and decode the result back to an `ScVal`.
    fn encode_json(json: &str) -> stellar_xdr::ScVal {
        let b64 = run_encode(&[format!("json:{json}")]).unwrap_or_else(|e| panic!("{json}: {e}"));
        sdkt_xdr::scval_from_base64(&b64).expect("valid ScVal XDR")
    }

    fn string(s: &str) -> stellar_xdr::ScVal {
        use sdkt_xdr::IntoScVal;
        s.to_string().into_scval().expect("short string")
    }

    #[test]
    fn json_scalars_follow_converter_mapping() {
        use stellar_xdr::ScVal;
        assert_eq!(encode_json("null"), ScVal::Void);
        assert_eq!(encode_json("true"), ScVal::Bool(true));
        assert_eq!(encode_json("false"), ScVal::Bool(false));
        assert_eq!(encode_json("1"), ScVal::U32(1));
        assert_eq!(encode_json("-5"), ScVal::I32(-5));
        assert_eq!(encode_json("4294967296"), ScVal::U64(4_294_967_296));
        assert_eq!(encode_json("18446744073709551615"), ScVal::U64(u64::MAX));
        assert_eq!(encode_json("-2147483649"), ScVal::I64(-2_147_483_649));
        // An integer-valued JSON number matches the explicit scalar form byte for byte.
        assert_eq!(
            run_encode(&["json:-5".to_string()]),
            run_encode(&["i32:-5".to_string()])
        );
    }

    #[test]
    fn json_containers_encode_as_one_value() {
        use stellar_xdr::ScVal;
        let ScVal::Vec(Some(items)) = encode_json("[1,2,3]") else {
            panic!("expected a Vec");
        };
        assert_eq!(
            items.0.to_vec(),
            vec![ScVal::U32(1), ScVal::U32(2), ScVal::U32(3)]
        );
        assert!(matches!(encode_json("[]"), ScVal::Vec(Some(v)) if v.0.is_empty()));
        assert!(matches!(encode_json("{}"), ScVal::Map(Some(m)) if m.0.is_empty()));

        let ScVal::Map(Some(map)) = encode_json(r#"{"bob":"250","alice":"100"}"#) else {
            panic!("expected a Map");
        };
        // Keys are Strings, emitted in sorted order as Soroban maps require.
        let keys: Vec<_> = map.0.iter().map(|e| e.key.clone()).collect();
        assert_eq!(keys, vec![string("alice"), string("bob")]);
        assert_eq!(map.0[0].val, string("100"));
    }

    #[test]
    fn json_nesting_is_preserved() {
        use stellar_xdr::ScVal;
        let ScVal::Vec(Some(outer)) = encode_json(r#"[{"alice":"100"},[null,true]]"#) else {
            panic!("expected a Vec");
        };
        assert!(matches!(&outer.0[0], ScVal::Map(Some(m)) if m.0.len() == 1));
        let ScVal::Vec(Some(inner)) = &outer.0[1] else {
            panic!("expected a nested Vec");
        };
        assert_eq!(inner.0.to_vec(), vec![ScVal::Void, ScVal::Bool(true)]);
    }

    #[test]
    fn json_errors_name_the_input_without_panicking() {
        for input in ["json:[1,2", "json:{alice:1}", "json:", "json:[1] trailing"] {
            let err = run_encode(&[input.to_string()]).unwrap_err();
            assert!(
                err.starts_with(&format!("invalid JSON in '{input}': ")),
                "{input}: {err}"
            );
        }
        // Valid JSON the converter cannot represent (floats) is also reported per input.
        let err = run_encode(&["json:1.5".to_string()]).unwrap_err();
        assert_eq!(err, "cannot encode 'json:1.5': invalid JSON argument: 1.5");
    }

    #[test]
    fn timepoint_and_duration_reject_invalid_u64_values_consistently() {
        for input in [
            "timepoint:abc",
            "timepoint:-1",
            "timepoint:18446744073709551616",
            "duration:abc",
            "duration:-1",
            "duration:18446744073709551616",
        ] {
            let args = [input.to_string()];
            let encode_error = run_encode(&args).unwrap_err();
            for strict in [false, true] {
                assert_eq!(parse_typed_args(&args, strict).unwrap_err(), encode_error);
            }
        }
    }
    #[test]
    fn batch_file_parses_entries_with_default_keys() {
        let calls =
            parse_batch_file(r#"[{"function": "name"}, {"function": "decimals", "key": "dec"}]"#)
                .expect("valid batch file");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].function, "name");
        assert_eq!(calls[0].key, "name");
        assert!(calls[0].args.is_empty());
        assert!(calls[0].args_json.is_empty());
        assert_eq!(calls[1].function, "decimals");
        assert_eq!(calls[1].key, "dec");
    }

    #[test]
    fn batch_file_accepts_args_and_args_json() {
        let calls = parse_batch_file(
            r#"[{"function": "balance", "args": ["address:GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"], "args_json": ["[1, 2]"]}]"#,
        )
        .expect("valid batch file");
        assert_eq!(calls[0].args.len(), 1);
        assert_eq!(calls[0].args_json.len(), 1);
        assert_eq!(calls[0].key, "balance");
    }

    #[test]
    fn batch_file_rejects_duplicate_keys() {
        let err =
            parse_batch_file(r#"[{"function": "name"}, {"function": "symbol", "key": "name"}]"#)
                .expect_err("duplicate keys must be rejected");
        assert!(err.contains("batch entry 1"), "{err}");
        assert!(err.contains("duplicate key"), "{err}");
    }

    #[test]
    fn batch_file_rejects_duplicate_function_names_without_keys() {
        // Two entries for the same function default to the same key.
        let err = parse_batch_file(r#"[{"function": "name"}, {"function": "name"}]"#)
            .expect_err("default-key duplicates must be rejected");
        assert!(err.contains("batch entry 1"), "{err}");
        assert!(err.contains("duplicate key"), "{err}");
    }

    #[test]
    fn batch_file_rejects_missing_function() {
        let err = parse_batch_file(r#"[{"args": ["u32:1"]}, {"function": "name"}]"#)
            .expect_err("missing function must be rejected");
        assert!(err.contains("batch entry 0"), "{err}");
        assert!(err.contains("missing \"function\""), "{err}");
    }

    #[test]
    fn batch_file_rejects_malformed_json() {
        let err = parse_batch_file("[{").expect_err("malformed JSON must be rejected");
        assert!(err.contains("not valid JSON"), "{err}");
    }

    #[test]
    fn batch_file_rejects_non_array() {
        let err = parse_batch_file(r#"{"function": "name"}"#)
            .expect_err("non-array top level must be rejected");
        assert!(err.contains("JSON array"), "{err}");
    }

    #[test]
    fn batch_file_rejects_empty_array() {
        let err = parse_batch_file("[]").expect_err("empty batch must be rejected");
        assert!(err.contains("no calls"), "{err}");
    }

    #[test]
    fn batch_file_rejects_non_string_args() {
        let err = parse_batch_file(r#"[{"function": "name", "args": [42]}]"#)
            .expect_err("non-string args must be rejected");
        assert!(err.contains("batch entry 0"), "{err}");
    }

    #[test]
    fn batch_file_rejects_non_object_entry() {
        let err = parse_batch_file(r#"["name"]"#).expect_err("non-object entry must be rejected");
        assert!(err.contains("batch entry 0"), "{err}");
    }

    #[test]
    fn batch_json_output_preserves_file_order() {
        let out = format_batch_json(&[
            ("name".to_string(), "\"My Token\"".to_string()),
            ("decimals".to_string(), "u32(7)".to_string()),
        ])
        .expect("rendering must succeed");
        assert_eq!(out, r#"{"name":"\"My Token\"","decimals":"u32(7)"}"#);
    }

    #[test]
    fn batch_function_validation_rejects_unknown_function() {
        let spec = sdkt_wasm::ContractSpec {
            env_meta: None,
            functions: vec![sdkt_wasm::ContractFunction {
                name: "hello".to_string(),
                doc: String::new(),
                parameters: vec![],
                outputs: vec![],
            }],
            custom_types: vec![],
            events: vec![],
        };
        let entries = parse_batch_file(r#"[{"function": "hello"}, {"function": "nope"}]"#)
            .expect("valid batch file");
        let err = validate_batch_functions(&entries, &spec)
            .expect_err("unknown function must be rejected");
        assert!(err.contains("batch entry 1"), "{err}");
        assert!(err.contains("unknown function"), "{err}");
        assert!(err.contains("nope"), "{err}");
    }
}

/// One contract in a `project deploy --dry-run` plan.
struct DryRunContract {
    alias: String,
    /// Predicted contract ID, or the recorded one when skipped.
    contract_id: String,
    /// SHA-256 of the WASM artifact (hex), or the recorded hash when skipped.
    wasm_hash: String,
    /// Salt used for the prediction (hex), or the recorded salt when skipped.
    salt: String,
    skipped: bool,
}

/// Preview a multi-contract deployment without submitting anything.
///
/// Resolves the workspace deploy order, predicts each contract's address
/// and WASM hash offline with the same derivation the single-deploy dry run
/// and the real deploy path use (`sdkt_xdr::derive_contract_id`), and
/// prints the plan. With `--skip-deployed`, aliases whose recorded contract
/// still exists on-chain (verified read-only via `getLedgerEntries`, the
/// same check the real path uses) are marked skipped instead of predicted.
///
/// This path never signs, never loads a signing key (the source account is
/// the identity's public key, read from the identity store only), never
/// submits, and never writes `.sdkt-deployments.json`. Without
/// `--skip-deployed` it makes no RPC calls at all.
/// Result of resolving a contract reference (`C...` ID or `@alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedContractRef {
    contract_id: String,
    alias: Option<String>,
}

/// Compute the deployment record network key for a resolved `NetworkArgs` + passphrase.
fn deployment_network_key(net: &NetworkArgs, passphrase: &str) -> String {
    sdkt_core::deployment::network_key(
        if net.network_passphrase.is_some() {
            None
        } else {
            net.network_profile.as_deref()
        },
        passphrase,
    )
}

/// Resolve a contract reference (`C...` ID or `@alias`) against `record_path`.
///
/// Bare contract IDs pass through untouched without reading `record_path`.
/// `@alias` references are looked up under `network_key`; missing aliases or a
/// missing record file produce a one-line error naming both the alias and profile.
fn resolve_contract_ref_from_path(
    raw: &str,
    network_key: &str,
    record_path: &Path,
) -> Result<ResolvedContractRef, String> {
    let Some(alias) = raw.strip_prefix('@') else {
        return Ok(ResolvedContractRef {
            contract_id: raw.to_string(),
            alias: None,
        });
    };
    if alias.is_empty() {
        return Err(format!(
            "Unknown deployment alias '@' for network profile '{network_key}'"
        ));
    }
    let record_file = sdkt_core::deployment::DeploymentRecordFile::read(record_path)?;
    match record_file.record_for(network_key, alias) {
        Some(record) => Ok(ResolvedContractRef {
            contract_id: record.contract_id.clone(),
            alias: Some(alias.to_string()),
        }),
        None => Err(format!(
            "Unknown deployment alias '@{alias}' for network profile '{network_key}' (not found in {})",
            record_path.display()
        )),
    }
}

/// Resolve a contract reference against the default `.sdkt-deployments.json`.
fn resolve_contract_ref(raw: &str, network_key: &str) -> Result<ResolvedContractRef, String> {
    resolve_contract_ref_from_path(
        raw,
        network_key,
        Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE),
    )
}

/// Format a contract ID for pretty output, appending `(alias @...)` when resolved from an alias.
fn format_contract_display(contract_id: &str, alias: Option<&str>) -> String {
    match alias {
        Some(a) => format!("{contract_id} (alias @{a})"),
        None => contract_id.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn project_deploy_dry_run(
    config: &DevKitConfig,
    salt_bytes: Option<[u8; 20]>,
    skip_deployed: bool,
    identity: &str,
    net: &NetworkArgs,
    fmt: OutputFormat,
) -> Result<(), String> {
    // 4.1 — advisory lock check, same as the real path (read-only).
    let lock_report = sdkt_core::lock::verify_lock(Path::new("."), config);
    if lock_report.present && !lock_report.consistent && fmt != OutputFormat::Json {
        eprintln!("⚠ Warning: sdkt.lock is stale — run `sdkt build` to refresh it.");
    }

    let network_config = resolve_network_config(
        net.rpc_url.clone(),
        net.network_passphrase.clone(),
        net.network_profile.clone(),
    )?;
    let network = match network_config.passphrase.as_str() {
        "Test SDF Network ; September 2015" => sdkt_xdr::sign::Network::Testnet,
        "Public Global Stellar Network ; September 2015" => sdkt_xdr::sign::Network::Mainnet,
        "Test SDF Future Network ; October 2022" => sdkt_xdr::sign::Network::Futurenet,
        other => sdkt_xdr::sign::Network::Custom(other.to_string()),
    };
    let network_key = deployment_network_key(net, &network_config.passphrase);
    let record_path = Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE);
    let record_file = sdkt_core::deployment::DeploymentRecordFile::read(record_path)?;

    // Source account only: resolve the identity's public key without
    // loading the secret. The signing key is deliberately never loaded
    // on this path — `resolve_public_identity` reads only the stored
    // `public_key` line, never `secret_key`.
    let identity_store = sdkt_storage::IdentityStore::new()
        .map_err(|e| format!("Failed to access identity store: {}", e))?;
    let identity_obj = identity_store
        .resolve_public_identity(identity)
        .map_err(|e| format!("Failed to resolve identity public key: {}", e))?;
    let source_account = identity_obj.public_key.clone();

    // The RPC client is only needed for the --skip-deployed existence
    // check (read-only); without it the dry run is fully offline.
    let client = if skip_deployed {
        Some(resolve_rpc_client(
            net.rpc_url.clone(),
            net.network_passphrase.clone(),
            net.network_profile.clone(),
        ))
    } else {
        None
    };

    let salt_generated = salt_bytes.is_none();
    let salt = salt_bytes.unwrap_or_else(sdkt_rpc::deploy::generate_salt);
    let salt_hex = hex::encode(salt);

    let resolved = sdkt_core::project::resolve_project(config)
        .map_err(|e| format!("Error resolving project: {}", e))?;

    let mut plan: Vec<DryRunContract> = Vec::new();
    for contract in &resolved {
        // --skip-deployed: honor the record only when the recorded contract
        // still exists on-chain — the same rule as the real deploy path.
        if skip_deployed {
            if let Some(record) = record_file.record_for(&network_key, &contract.alias) {
                let client = client.as_ref().expect("skip-deployed builds a client");
                match sdkt_rpc::storage::contract_exists(client, &record.contract_id).await {
                    Ok(true) => {
                        plan.push(DryRunContract {
                            alias: contract.alias.clone(),
                            contract_id: record.contract_id.clone(),
                            wasm_hash: record.wasm_hash.clone(),
                            salt: record.salt.clone().unwrap_or_default(),
                            skipped: true,
                        });
                        continue;
                    }
                    Ok(false) => {
                        if fmt != OutputFormat::Json {
                            eprintln!(
                                "    ⚠ Recorded contract for '{}' is no longer on-chain; would re-deploy.",
                                contract.alias
                            );
                        }
                    }
                    Err(e) => {
                        return Err(format!(
                            "Failed to verify recorded contract for '{}': {}",
                            contract.alias, e
                        ));
                    }
                }
            }
        }

        let wasm_bytes = fs::read(&contract.wasm_artifact)
            .map_err(|e| format!("Failed to read WASM for '{}': {}", contract.alias, e))?;
        let wasm_digest: [u8; 32] = Sha256::digest(&wasm_bytes).into();
        let contract_id = sdkt_xdr::derive_contract_id(
            &network.network_id(),
            &source_account,
            &salt,
            &wasm_digest,
        )
        .map_err(|e| format!("Failed to derive predicted contract ID: {}", e))?;
        plan.push(DryRunContract {
            alias: contract.alias.clone(),
            contract_id,
            wasm_hash: hex::encode(wasm_digest),
            salt: salt_hex.clone(),
            skipped: false,
        });
    }

    let to_deploy = plan.iter().filter(|c| !c.skipped).count();
    let skipped = plan.len() - to_deploy;

    if fmt == OutputFormat::Json {
        let contracts: Vec<_> = plan
            .iter()
            .map(|c| {
                serde_json::json!({
                    "alias": c.alias,
                    "contractId": c.contract_id,
                    "wasmHash": c.wasm_hash,
                    "salt": c.salt,
                    "skipped": c.skipped,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "status": "dry_run",
                "submitted": false,
                "network": network_key,
                "salt": salt_hex,
                "contracts": contracts,
                "contracts_to_deploy": to_deploy,
                "contracts_skipped": skipped,
            }))
            .unwrap()
        );
    } else {
        println!(
            "Project deployment plan (dry run, network: {}):",
            network_key
        );
        for c in &plan {
            if c.skipped {
                println!("  {} (skipped — already deployed)", c.alias);
                println!("    Contract ID: {}", c.contract_id);
                println!("    WASM hash:   {}", c.wasm_hash);
                if !c.salt.is_empty() {
                    println!("    Salt:        {}", c.salt);
                }
            } else {
                println!("  {}", c.alias);
                println!("    Contract ID: {} (predicted)", c.contract_id);
                println!("    WASM hash:   {}", c.wasm_hash);
                println!("    Salt:        {}", c.salt);
            }
        }
        println!(
            "Totals: {} contract(s) to deploy, {} skipped.",
            to_deploy, skipped
        );
        if salt_generated {
            println!(
                "Salt was auto-generated ({}). Pass --salt {} to the real deploy to land these addresses.",
                salt_hex, salt_hex
            );
        }
        println!("No transactions submitted.");
    }
    Ok(())
}

#[cfg(test)]
mod tx_status_tests {
    use super::{
        decode_tx_status_result, decode_tx_status_result_meta, invoke_return_scval,
        tx_status_label_and_exit, validate_transaction_hash,
    };
    use sdkt_rpc::TransactionStatus;
    use stellar_xdr::{
        Hash, InvokeHostFunctionResult, Limits, OperationResult, OperationResultTr, ScVal,
        SorobanTransactionMeta, SorobanTransactionMetaV2, TransactionMeta, TransactionMetaV3,
        TransactionMetaV4, TransactionResult, TransactionResultExt, TransactionResultResult,
        WriteXdr,
    };

    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn success_result_xdr() -> String {
        use base64::Engine as _;
        let tx = TransactionResult {
            fee_charged: 100,
            result: TransactionResultResult::TxSuccess(
                vec![OperationResult::OpInner(
                    OperationResultTr::InvokeHostFunction(InvokeHostFunctionResult::Success(
                        Hash::default(),
                    )),
                )]
                .try_into()
                .unwrap(),
            ),
            ext: TransactionResultExt::V0,
        };
        base64::engine::general_purpose::STANDARD.encode(tx.to_xdr(Limits::none()).unwrap())
    }

    fn failed_result_xdr() -> String {
        use base64::Engine as _;
        let tx = TransactionResult {
            fee_charged: 100,
            result: TransactionResultResult::TxFailed(
                vec![OperationResult::OpInner(
                    OperationResultTr::InvokeHostFunction(InvokeHostFunctionResult::Trapped),
                )]
                .try_into()
                .unwrap(),
            ),
            ext: TransactionResultExt::V0,
        };
        base64::engine::general_purpose::STANDARD.encode(tx.to_xdr(Limits::none()).unwrap())
    }

    /// V3 meta whose Soroban meta carries `return_value`.
    fn v3_meta_xdr(return_value: ScVal) -> String {
        use base64::Engine as _;
        let meta = TransactionMeta::V3(TransactionMetaV3 {
            soroban_meta: Some(SorobanTransactionMeta {
                events: vec![].try_into().unwrap(),
                return_value,
                diagnostic_events: vec![].try_into().unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        });
        base64::engine::general_purpose::STANDARD.encode(meta.to_xdr(Limits::none()).unwrap())
    }

    /// V4 meta whose Soroban meta carries `return_value`.
    fn v4_meta_xdr(return_value: Option<ScVal>) -> String {
        use base64::Engine as _;
        let meta = TransactionMeta::V4(TransactionMetaV4 {
            soroban_meta: Some(SorobanTransactionMetaV2 {
                return_value,
                ..Default::default()
            }),
            ..Default::default()
        });
        base64::engine::general_purpose::STANDARD.encode(meta.to_xdr(Limits::none()).unwrap())
    }

    /// V3 meta with no Soroban meta at all.
    fn v3_meta_without_soroban_xdr() -> String {
        use base64::Engine as _;
        let meta = TransactionMeta::V3(TransactionMetaV3 {
            soroban_meta: None,
            ..Default::default()
        });
        base64::engine::general_purpose::STANDARD.encode(meta.to_xdr(Limits::none()).unwrap())
    }

    #[test]
    fn status_labels_and_exit_codes_cover_all_four_values() {
        assert_eq!(
            tx_status_label_and_exit(TransactionStatus::Success),
            ("SUCCESS", 0)
        );
        assert_eq!(
            tx_status_label_and_exit(TransactionStatus::Failed),
            ("FAILED", 1)
        );
        assert_eq!(
            tx_status_label_and_exit(TransactionStatus::NotFound),
            ("NOT_FOUND", 2)
        );
        assert_eq!(
            tx_status_label_and_exit(TransactionStatus::Pending),
            ("PENDING", 0)
        );
    }

    #[test]
    fn hash_validation_accepts_64_hex_characters() {
        assert!(validate_transaction_hash(HASH).is_ok());
        assert!(validate_transaction_hash(&"AB".repeat(32)).is_ok());
        assert!(validate_transaction_hash(&"0123456789abcdef".repeat(4)).is_ok());
    }

    #[test]
    fn hash_validation_rejects_malformed_hashes() {
        for bad in [
            "".to_string(),
            "xyz".to_string(),
            "ab".repeat(31),
            "ab".repeat(33),
            "g".repeat(64),
            "ab cd".repeat(13),
        ] {
            let err = validate_transaction_hash(&bad).expect_err("malformed hash must error");
            assert!(err.contains("invalid transaction hash"), "{bad}: {err}");
            assert!(err.contains("64 hexadecimal"), "{bad}: {err}");
        }
    }

    #[test]
    fn result_decoding_roundtrips_a_successful_transaction_result() {
        let xdr = success_result_xdr();
        let decoded = decode_tx_status_result(&xdr, HASH).unwrap();
        assert_eq!(decoded["fee_charged"], "100");
        assert!(decoded["result"]["tx_success"].is_array(), "{decoded}");
    }

    #[test]
    fn corrupt_result_xdr_errors_naming_the_hash() {
        for bad in ["not-base64!!!", "AAAA"] {
            let err = decode_tx_status_result(bad, HASH).expect_err("corrupt result must error");
            assert!(err.contains(HASH), "{err}");
        }
    }

    #[test]
    fn corrupt_result_meta_xdr_errors_naming_the_hash() {
        let err = decode_tx_status_result_meta("not-base64!!!", HASH)
            .expect_err("corrupt meta must error");
        assert!(err.contains(HASH), "{err}");
    }

    #[test]
    fn invoke_return_extraction_finds_the_return_value_in_v3_and_v4_meta() {
        // Protocol 30 moved the invoke return value out of the
        // TransactionResult into the Soroban transaction meta.
        assert_eq!(
            invoke_return_scval(&v3_meta_xdr(ScVal::U32(42))),
            Some(ScVal::U32(42))
        );
        assert_eq!(
            invoke_return_scval(&v4_meta_xdr(Some(ScVal::U32(42)))),
            Some(ScVal::U32(42))
        );
    }

    #[test]
    fn invoke_return_extraction_is_none_without_a_return_value() {
        assert_eq!(invoke_return_scval(&v3_meta_without_soroban_xdr()), None);
        assert_eq!(invoke_return_scval(&v4_meta_xdr(None)), None);
        assert_eq!(invoke_return_scval("not-base64!!!"), None);
    }

    #[test]
    fn failed_result_still_decodes_as_a_transaction_result() {
        let decoded = decode_tx_status_result(&failed_result_xdr(), HASH).unwrap();
        assert!(decoded["result"]["tx_failed"].is_array(), "{decoded}");
    }
}

/// Execute `sdkt config validate` (#565): offline two-stage validation of `.sdkt.toml`.
fn run_config_validate(fmt: OutputFormat) {
    let config_path = Path::new(".sdkt.toml");
    if !config_path.exists() {
        if fmt == OutputFormat::Json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "valid": true,
                    "problems": []
                }))
                .unwrap()
            );
        } else {
            println!("No .sdkt.toml found; default configuration applies.");
            println!("Configuration is valid");
        }
        return;
    }

    let base_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let content = match fs::read_to_string(config_path) {
        Ok(c) => c,
        Err(e) => {
            let problems = vec![sdkt_core::ConfigProblem {
                section: ".sdkt.toml".to_string(),
                key: "io".to_string(),
                message: format!("cannot read .sdkt.toml: {e}"),
            }];
            render_config_problems(&problems, fmt);
            process::exit(1);
        }
    };

    // Stage 1: schema validation on raw TOML text
    let stage1 = sdkt_core::validate_config_schema(&content);
    if !stage1.is_empty() {
        render_config_problems(&stage1, fmt);
        process::exit(1);
    }

    // Parse into DevKitConfig (catches type mismatches after clean schema pass)
    let cfg = match DevKitConfig::from_toml(&content) {
        Ok(c) => c,
        Err(e) => {
            let problems = vec![sdkt_core::ConfigProblem {
                section: ".sdkt.toml".to_string(),
                key: "deserialize".to_string(),
                message: format!("invalid configuration value in .sdkt.toml: {e}"),
            }];
            render_config_problems(&problems, fmt);
            process::exit(1);
        }
    };

    // Stage 2: semantic validation on parsed struct
    if let Err(stage2) = cfg.validate(base_dir) {
        render_config_problems(&stage2, fmt);
        process::exit(1);
    }

    if fmt == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "valid": true,
                "problems": []
            }))
            .unwrap()
        );
    } else {
        println!("Configuration is valid");
    }
}

fn render_config_problems(problems: &[sdkt_core::ConfigProblem], fmt: OutputFormat) {
    if fmt == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "valid": false,
                "problems": problems
            }))
            .unwrap()
        );
    } else {
        for p in problems {
            eprintln!("error: {}.{}: {}", p.section, p.key, p.message);
        }
        eprintln!("{} problem(s) found", problems.len());
    }
}

fn load_config() -> DevKitConfig {
    match DevKitConfig::from_file(".sdkt.toml") {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error loading .sdkt.toml: {}", e);
            process::exit(1);
        }
    }
}

/// Validate a `sdkt project add` entry, in order, failing fast with a
/// one-line error. Nothing is written when any check fails. On success
/// returns the [`ContractConfig`] to persist.
fn validate_project_add(
    alias: &str,
    path: &str,
    depends_on: &[String],
    ctor_args: &[String],
    config: &DevKitConfig,
) -> Result<ContractConfig, String> {
    if alias.is_empty()
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "invalid alias '{alias}': use only letters, digits, '_' and '-'"
        ));
    }
    if config.contracts.contains_key(alias) {
        return Err(format!("contract '{alias}' already exists in .sdkt.toml"));
    }
    let dir = Path::new(path);
    if !dir.exists() {
        return Err(format!("path '{path}' does not exist"));
    }
    if !dir.is_dir() {
        return Err(format!("path '{path}' is not a directory"));
    }
    if !dir.join("Cargo.toml").is_file() {
        return Err(format!("path '{path}' does not contain a Cargo.toml"));
    }
    // A repeated dependency would save cleanly and then fail
    // `resolve_deploy_order` with DuplicateDependency, blocking project
    // graph consumers until the file is hand-fixed — reject it here.
    let mut seen_deps: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for dep in depends_on {
        if !config.contracts.contains_key(dep) {
            return Err(format!(
                "unknown dependency '{dep}': no contract with that alias in .sdkt.toml"
            ));
        }
        if !seen_deps.insert(dep.as_str()) {
            return Err(format!(
                "duplicate dependency '{dep}': list each dependency only once"
            ));
        }
    }
    // Strict parse: an untyped value (e.g. `nope`) or an unknown type must
    // fail here, not pass through as a pre-encoded ScVal. The stored form
    // stays the original TYPE:VALUE string, as in `deploy --arg`.
    if let Err(e) = parse_typed_args(ctor_args, true) {
        return Err(format!("invalid --ctor-arg: {e}"));
    }
    Ok(ContractConfig {
        path: path.to_string(),
        deploy_after: Vec::new(),
        depends_on: depends_on.to_vec(),
        ctor_args: ctor_args.to_vec(),
    })
}

/// Persist one new `[contracts.<alias>]` entry to `.sdkt.toml`.
///
/// The entry is grafted into the original TOML document with `toml_edit`,
/// so every other section of an existing file survives byte-for-byte
/// (comments, key order, and sections the config struct does not model are
/// all untouched). A `[contracts]` table written as an inline table (which
/// cannot take a `[contracts.<alias>]` header) is converted to a standard
/// table in place — its entries survive, only that one item is re-rendered.
/// A file that does not exist yet is created minimal, containing only the
/// new entry. The result is verified by re-parsing it through
/// [`DevKitConfig`] before the write lands; if the document cannot be
/// updated without losing content (unparseable file, `contracts` defined
/// as a non-table value, or a failed round-trip check), this returns an
/// error and the file is left unchanged — there is no lossy fallback.
///
/// The write is atomic (temp file in the same directory + rename),
/// mirroring [`sdkt_core::deployment::DeploymentRecordFile::write`].
fn save_project_contract(
    config_path: &Path,
    config: &DevKitConfig,
    alias: &str,
    entry: &ContractConfig,
) -> Result<(), String> {
    use std::io::Write as _;

    let existing = match fs::read_to_string(config_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("Failed to read {}: {e}", config_path.display()));
        }
    };

    let mut doc: toml_edit::DocumentMut = match &existing {
        Some(text) => text.parse().map_err(|e| {
            format!(
                "Failed to parse {} as TOML: {e}; the file was left unchanged",
                config_path.display()
            )
        })?,
        None => toml_edit::DocumentMut::new(),
    };

    // Serialize the new entry with `toml` (the same shape the loader
    // expects), then graft its fields into a fresh table.
    let entry_toml =
        toml::to_string(entry).map_err(|e| format!("Failed to serialize new entry: {e}"))?;
    let entry_doc: toml_edit::DocumentMut = entry_toml
        .parse()
        .map_err(|e| format!("Failed to serialize new entry: {e}"))?;
    let alias_table = entry_doc.as_table().clone();

    // Resolve the `contracts` table. An inline table cannot take a
    // `[contracts.<alias>]` header, so convert it to a standard table
    // first; the conversion rewrites only that one item.
    match doc.as_table_mut().entry("contracts") {
        toml_edit::Entry::Occupied(mut occupied) => {
            let item = occupied.get_mut();
            if let toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)) = item {
                let converted = inline_table_to_table(inline);
                *item = toml_edit::Item::Table(converted);
            }
            if item.as_table().is_none() {
                return Err(format!(
                    "Cannot add contract '{alias}': '.sdkt.toml' defines 'contracts' as a non-table value; the file was left unchanged"
                ));
            }
        }
        toml_edit::Entry::Vacant(vacant) => {
            vacant.insert(toml_edit::Item::Table(toml_edit::Table::new()));
        }
    }
    let contracts = doc
        .as_table_mut()
        .get_mut("contracts")
        .and_then(|item| item.as_table_mut())
        .expect("contracts is a table here");
    contracts.insert(alias, toml_edit::Item::Table(alias_table));

    let new_text = doc.to_string();

    // Verify the result round-trips through DevKitConfig serde with the
    // new entry present and every previous entry intact.
    let round_trips = DevKitConfig::from_toml(&new_text)
        .map(|parsed| {
            parsed.contracts.get(alias) == Some(entry)
                && config
                    .contracts
                    .iter()
                    .all(|(a, c)| parsed.contracts.get(a) == Some(c))
        })
        .unwrap_or(false);
    if !round_trips {
        return Err(format!(
            "Cannot add contract '{alias}': the updated .sdkt.toml would not load; the file was left unchanged"
        ));
    }

    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_path = parent.join(format!(".sdkt.toml.tmp.{}", std::process::id()));
    let mut tmp_file = fs::File::create(&tmp_path).map_err(|e| {
        format!(
            "Failed to create temp config file {}: {e}",
            tmp_path.display()
        )
    })?;
    tmp_file.write_all(new_text.as_bytes()).map_err(|e| {
        format!(
            "Failed to write temp config file {}: {e}",
            tmp_path.display()
        )
    })?;
    tmp_file.sync_all().map_err(|e| {
        format!(
            "Failed to sync temp config file {}: {e}",
            tmp_path.display()
        )
    })?;
    drop(tmp_file);
    fs::rename(&tmp_path, config_path)
        .map_err(|e| format!("Failed to write {}: {e}", config_path.display()))?;
    Ok(())
}

/// Convert an inline table to an equivalent standard table, preserving
/// every entry (nested inline tables become sub-tables recursively).
fn inline_table_to_table(inline: &toml_edit::InlineTable) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    for (key, value) in inline.iter() {
        let converted = match value {
            toml_edit::Value::InlineTable(inner) => {
                toml_edit::Item::Table(inline_table_to_table(inner))
            }
            other => toml_edit::Item::Value(other.clone()),
        };
        table.insert(key, converted);
    }
    table
}

#[cfg(test)]
mod project_add_tests {
    use super::{save_project_contract, validate_project_add};
    use sdkt_core::config::{ContractConfig, DevKitConfig};

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sdkt-project-add-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn contract_dir(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        dir
    }

    fn config_with(alias: &str, path: &str) -> DevKitConfig {
        let mut config = DevKitConfig::default();
        config.contracts.insert(
            alias.to_string(),
            ContractConfig {
                path: path.to_string(),
                deploy_after: Vec::new(),
                depends_on: Vec::new(),
                ctor_args: Vec::new(),
            },
        );
        config
    }

    #[test]
    fn bad_alias_is_rejected() {
        let config = DevKitConfig::default();
        for alias in ["", "has space", "has.dot", "has/slash", "has:colon"] {
            let err = validate_project_add(alias, ".", &[], &[], &config).unwrap_err();
            assert!(err.contains("invalid alias"), "{err}");
        }
        // A valid alias passes the alias check and reaches the path check.
        let err = validate_project_add("ok-alias_1", "no/such/dir", &[], &[], &config).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn duplicate_alias_is_rejected() {
        let dir = scratch_dir("dup");
        let token = contract_dir(&dir, "token");
        let config = config_with("token", token.to_str().unwrap());
        let err =
            validate_project_add("token", token.to_str().unwrap(), &[], &[], &config).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_path_is_rejected() {
        let config = DevKitConfig::default();
        let err = validate_project_add("token", "no/such/dir", &[], &[], &config).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn path_must_be_a_directory_with_cargo_toml() {
        let dir = scratch_dir("path");
        let file = dir.join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let config = DevKitConfig::default();
        let err =
            validate_project_add("token", file.to_str().unwrap(), &[], &[], &config).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");

        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err =
            validate_project_add("token", empty.to_str().unwrap(), &[], &[], &config).unwrap_err();
        assert!(err.contains("Cargo.toml"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_depends_on_is_rejected_and_names_the_alias() {
        let dir = scratch_dir("dep");
        let token = contract_dir(&dir, "token");
        let config = DevKitConfig::default();
        let err = validate_project_add(
            "token",
            token.to_str().unwrap(),
            &["missing-alias".to_string()],
            &[],
            &config,
        )
        .unwrap_err();
        assert!(err.contains("missing-alias"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicate_depends_on_is_rejected() {
        // Regression test (CodeRabbit review on PR #569): a repeated
        // dependency used to save cleanly and then fail
        // `resolve_deploy_order` with DuplicateDependency.
        let dir = scratch_dir("dupdep");
        let token = contract_dir(&dir, "token");
        let vault = contract_dir(&dir, "vault");
        let config = config_with("token", token.to_str().unwrap());
        let err = validate_project_add(
            "vault",
            vault.to_str().unwrap(),
            &["token".to_string(), "token".to_string()],
            &[],
            &config,
        )
        .unwrap_err();
        assert!(err.contains("duplicate dependency 'token'"), "{err}");
        // A single dependency stays valid.
        let entry = validate_project_add(
            "vault",
            vault.to_str().unwrap(),
            &["token".to_string()],
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(entry.depends_on, vec!["token".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_ctor_arg_is_rejected() {
        let dir = scratch_dir("ctor");
        let token = contract_dir(&dir, "token");
        let config = DevKitConfig::default();
        for bad in ["nope", "u32:not-a-number", "wat:1"] {
            let err = validate_project_add(
                "token",
                token.to_str().unwrap(),
                &[],
                &[bad.to_string()],
                &config,
            )
            .unwrap_err();
            assert!(err.contains("invalid --ctor-arg"), "{err}");
        }
        // Valid typed args pass.
        let entry = validate_project_add(
            "token",
            token.to_str().unwrap(),
            &[],
            &["u32:100".to_string()],
            &config,
        )
        .unwrap();
        assert_eq!(entry.ctor_args, vec!["u32:100".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_creates_minimal_file_when_none_exists() {
        let dir = scratch_dir("new");
        let path = dir.join(".sdkt.toml");
        let config = DevKitConfig::default();
        let entry = ContractConfig {
            path: "./contracts/token".to_string(),
            deploy_after: Vec::new(),
            depends_on: Vec::new(),
            ctor_args: vec!["u32:100".to_string()],
        };
        save_project_contract(&path, &config, "token", &entry).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("[network]") && !text.contains("[decode]"),
            "new file must contain only the new entry:\n{text}"
        );
        let back = DevKitConfig::from_file(&path).unwrap();
        assert_eq!(back.contracts.get("token"), Some(&entry));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_preserves_other_sections_byte_for_byte() {
        let dir = scratch_dir("append");
        let path = dir.join(".sdkt.toml");
        let before = "# Operator comment, must survive\n[network]\nrpc_url = \"http://localhost:8000\"\npassphrase = \"Standalone Network\"\n\n[contracts.token]\npath = \"contracts/token\"\n";
        std::fs::write(&path, before).unwrap();
        let config = DevKitConfig::from_file(&path).unwrap();
        let entry = ContractConfig {
            path: "./contracts/vault".to_string(),
            deploy_after: Vec::new(),
            depends_on: vec!["token".to_string()],
            ctor_args: Vec::new(),
        };
        save_project_contract(&path, &config, "vault", &entry).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.starts_with(before),
            "existing content must survive byte-for-byte:\n--- before ---\n{before}\n--- after ---\n{after}"
        );
        let back = DevKitConfig::from_file(&path).unwrap();
        assert_eq!(back.contracts.get("vault"), Some(&entry));
        assert_eq!(back.network.rpc_url, "http://localhost:8000");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_with_inline_empty_contracts_preserves_unmodeled_sections() {
        // Regression test (CodeRabbit review on PR #569): a file whose
        // `contracts` is an inline table used to fall back to serializing
        // only DevKitConfig, silently dropping unmodeled sections and
        // comments. The edit must preserve them instead.
        let dir = scratch_dir("inline-empty");
        let path = dir.join(".sdkt.toml");
        let before = "# Operator comment, must survive\n[tool]\nname = \"external-tool\"\n\ncontracts = {}\n";
        std::fs::write(&path, before).unwrap();
        let config = DevKitConfig::from_file(&path).unwrap();
        let entry = ContractConfig {
            path: "./contracts/token".to_string(),
            deploy_after: Vec::new(),
            depends_on: Vec::new(),
            ctor_args: Vec::new(),
        };
        save_project_contract(&path, &config, "token", &entry).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Operator comment, must survive"),
            "comment must survive:\n{after}"
        );
        assert!(
            after.contains("[tool]\nname = \"external-tool\""),
            "unmodeled [tool] section must survive:\n{after}"
        );
        let back = DevKitConfig::from_file(&path).unwrap();
        assert_eq!(back.contracts.get("token"), Some(&entry));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_with_inline_contracts_entry_preserves_existing_entry() {
        let dir = scratch_dir("inline-entry");
        let path = dir.join(".sdkt.toml");
        let before = "# Keep me\ncontracts = { token = { path = \"contracts/token\" } }\n";
        std::fs::write(&path, before).unwrap();
        let config = DevKitConfig::from_file(&path).unwrap();
        let entry = ContractConfig {
            path: "./contracts/vault".to_string(),
            deploy_after: Vec::new(),
            depends_on: vec!["token".to_string()],
            ctor_args: Vec::new(),
        };
        save_project_contract(&path, &config, "vault", &entry).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("# Keep me"),
            "comment must survive:\n{after}"
        );
        let back = DevKitConfig::from_file(&path).unwrap();
        assert_eq!(
            back.contracts.get("token").map(|c| c.path.as_str()),
            Some("contracts/token"),
            "inline-table entry must survive:\n{after}"
        );
        assert_eq!(back.contracts.get("vault"), Some(&entry));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_refuses_non_table_contracts_and_leaves_file_unchanged() {
        let dir = scratch_dir("non-table");
        let path = dir.join(".sdkt.toml");
        let before = "contracts = \"not-a-table\"\n";
        std::fs::write(&path, before).unwrap();
        let config = DevKitConfig::from_file(&path).unwrap_or_default();
        let entry = ContractConfig {
            path: "./contracts/token".to_string(),
            deploy_after: Vec::new(),
            depends_on: Vec::new(),
            ctor_args: Vec::new(),
        };
        let err = save_project_contract(&path, &config, "token", &entry).unwrap_err();
        assert!(err.contains("non-table"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a refused save must leave the file unchanged"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Resolve a fee source to its public account address without loading a secret.
fn resolve_fee_source_public_key(input: &str) -> Result<String, String> {
    let input = input.trim();
    if sdkt_xdr::decode_account_id(input).is_ok() {
        return Ok(input.to_string());
    }

    let store = sdkt_storage::IdentityStore::new()
        .map_err(|e| format!("Failed to access identity store: {e}"))?;
    store
        .resolve_public_identity(input)
        .map(|identity| identity.public_key)
        .map_err(|e| format!("Failed to resolve fee source identity: {e}"))
}

/// Resolve the signing [`Network`] for `sdkt tx sign` from `--network`,
/// `--network-profile`, and/or `--network-passphrase`.
///
/// `--network` is mutually exclusive with `--network-profile` and
/// `--network-passphrase`. When both `--network-profile` and
/// `--network-passphrase` are supplied, the profile is still validated via
/// `NetworkStore` and `--network-passphrase` takes precedence over the
/// profile's stored passphrase (matching `resolve_network_config` /
/// `tx submit`). Defaults to `Network::Testnet` when none are specified.
fn resolve_sign_network(
    network: Option<&str>,
    network_profile: Option<&str>,
    network_passphrase: Option<&str>,
) -> Result<Network, String> {
    if network.is_some() && (network_profile.is_some() || network_passphrase.is_some()) {
        return Err(
            "cannot use --network together with --network-profile or --network-passphrase; specify only one"
                .to_string(),
        );
    }

    if let Some(net_str) = network {
        // Match built-in labels case-insensitively, but keep the exact
        // custom passphrase (case and whitespace) for `Network::Custom`.
        let trimmed = net_str.trim();
        return match trimmed.to_ascii_lowercase().as_str() {
            "testnet" => Ok(Network::Testnet),
            "mainnet" => Ok(Network::Mainnet),
            "futurenet" => Ok(Network::Futurenet),
            _ => {
                if trimmed.to_ascii_lowercase().starts_with("custom:") {
                    Ok(Network::parse(net_str))
                } else {
                    Err(format!(
                        "invalid network '{}' (expected testnet|mainnet|futurenet|custom:<passphrase>)",
                        net_str
                    ))
                }
            }
        };
    }

    let profile_passphrase = if let Some(profile_name) = network_profile {
        // `open` never creates the store directory: verification is a
        // read-only command, so a missing profile must fail without
        // changing the filesystem.
        let store =
            NetworkStore::open().map_err(|e| format!("cannot open network store: {}", e))?;
        let profile = store
            .get(profile_name)
            .map_err(|e| format!("network profile '{}' not found: {}", profile_name, e))?;
        Some(profile.network_passphrase)
    } else {
        None
    };

    if let Some(passphrase) = network_passphrase {
        return Ok(Network::from_passphrase(passphrase));
    }

    if let Some(passphrase) = profile_passphrase {
        return Ok(Network::from_passphrase(&passphrase));
    }

    Ok(Network::Testnet)
}

/// Resolve a transaction envelope argument (`--input` / `--envelope`) to
/// envelope text.
///
/// Filesystem rules shared by `tx sign`, `tx validate`, `tx simulate` and
/// `tx submit`:
/// - If the path exists, read it as a file.
/// - If it does not exist but looks like a (missing) path, report a clear
///   "invalid file" error instead of silently mis-parsing it as base64.
/// - Otherwise treat the value as an inline base64 string.
///
/// `/` is part of the standard base64 alphabet, so a value that is
/// well-formed base64 is never treated as a path, even if it contains `/`.
fn resolve_tx_input(input: &str) -> Result<String, String> {
    if fs::metadata(input).is_ok() {
        return fs::read_to_string(input)
            .map_err(|e| format!("invalid file '{}': cannot read ({})", input, e));
    }
    let looks_like_path = input.contains('/')
        || input.contains('\\')
        || input.ends_with(".xdr")
        || input.ends_with(".txt");
    if looks_like_path && !is_standard_base64(input.trim()) {
        return Err(format!(
            "invalid file '{}': no such file or directory",
            input
        ));
    }
    Ok(input.to_string())
}

/// Whether `s` is padded standard base64 (`A-Z a-z 0-9 + /`, length a multiple
/// of four, at most two trailing `=`).
fn is_standard_base64(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    !s.is_empty()
        && s.len().is_multiple_of(4)
        && s.len() - body.len() <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

#[cfg(test)]
mod tx_input_tests {
    use super::{is_standard_base64, resolve_tx_input};

    #[test]
    fn base64_check_accepts_padded_standard_alphabet() {
        assert!(is_standard_base64("AAAA/+8="));
        assert!(is_standard_base64("AA=="));
        assert!(!is_standard_base64(""));
        assert!(!is_standard_base64("AAA"));
        assert!(!is_standard_base64("A==="));
        assert!(!is_standard_base64("tx/unsigned.xdr"));
        assert!(!is_standard_base64("AA=A"));
    }

    #[test]
    fn missing_path_is_reported_but_slashed_base64_passes_through() {
        let err = resolve_tx_input("no/such/tx.xdr").unwrap_err();
        assert_eq!(
            err,
            "invalid file 'no/such/tx.xdr': no such file or directory"
        );
        assert_eq!(resolve_tx_input("AAAA/+8=").unwrap(), "AAAA/+8=");
        assert_eq!(resolve_tx_input("not-base64").unwrap(), "not-base64");
    }
}

/// Render a `ContractFunction`'s signature as `name(params) -> outputs`.
fn sig_string(f: &sdkt_wasm::ContractFunction) -> String {
    let params: Vec<String> = f
        .parameters
        .iter()
        .map(|p| format!("{}: {}", p.name, p.type_.name))
        .collect();
    let outs: Vec<String> = f.outputs.iter().map(|o| o.name.clone()).collect();
    let out = if outs.is_empty() {
        "void".to_string()
    } else {
        outs.join(", ")
    };
    format!("{}({}) -> {}", f.name, params.join(", "), out)
}

/// Pretty-print an upgrade-safety verdict (used by `sdkt diff --upgrade-safety`).
fn print_upgrade_verdict(v: &sdkt_wasm::UpgradeVerdict) {
    println!("Upgrade Safety");
    println!("==============");
    println!();
    println!("Compatible: {}", if v.compatible { "YES" } else { "NO" });
    println!();
    println!("Breaking:");
    print_verdict_changes(&v.breaking_changes);
    println!();
    println!("Non-breaking:");
    print_verdict_changes(&v.non_breaking_changes);
}

/// Print one verdict change per line, indented with its old/new shape when the
/// engine recorded a detail (a signature, event, or type-definition change).
fn print_verdict_changes(changes: &[sdkt_wasm::VerdictChange]) {
    if changes.is_empty() {
        println!("  (none)");
        return;
    }
    for c in changes {
        println!("  - {}", c.label());
        for line in c.detail.lines() {
            println!("    {}", line.trim_start());
        }
    }
}

/// Fetch a deployed contract's WASM bytes via the existing composition
/// (`inspect_contract` → `get_wasm_bytecode`), returning the bytes plus the
/// on-chain WASM hash.
///
/// Shared by `verify --upgrade-safety` (via
/// `upgrade_assurance_against_deployed`) and `sdkt diff --old-contract /
/// --new-contract`, so both resolve a contract ID to bytes the same way. A
/// contract ID absent from the network fails with a clear "not found"
/// error, never a bytecode-decode panic.
async fn fetch_deployed_contract_wasm(
    client: &SorobanRpcClient,
    contract_id: &str,
    network: &str,
) -> Result<(Vec<u8>, String), String> {
    let inspection = inspect_contract(client, contract_id)
        .await
        .map_err(|e| match e {
            sdkt_rpc::RpcError::ContractNotFound => {
                format!("contract {} not found on {}", contract_id, network)
            }
            other => format!("{}", other),
        })?;
    let wasm_hash = inspection.wasm_hash;

    let deployed_bytes = get_wasm_bytecode(client, &wasm_hash)
        .await
        .map_err(|e| format!("could not fetch on-chain WASM for {}: {}", contract_id, e))?;

    Ok((deployed_bytes, wasm_hash))
}

/// — On-chain upgrade-safety verification.
///
/// Fetches the deployed contract's on-chain WASM via the path
/// (`inspect_contract` -> `get_wasm_bytecode`), parses its `ContractSpec`, and
/// runs the existing `SpecDiff`/`UpgradeVerdict` engine against a local
/// candidate WASM. No new RPC method, no new parser, no new verdict engine — it
/// reuses `sdkt-rpc` retrieval and `sdkt-wasm` diffing verbatim. Read-only; the
/// network/mainnet-safety guard is inherited from `resolve_rpc_client` in the
/// caller.
/// Minimal extraction: run the existing upgrade-safety engine
/// (`inspect_contract` → `get_wasm_bytecode` → `diff_wasm` →
/// `UpgradeVerdict::from_diff`) against the *deployed* contract.
///
/// Shared verbatim by `sdkt verify --upgrade-safety` and the release-assurance
/// composition so neither duplicates the comparison. Read-only.
async fn upgrade_assurance_against_deployed(
    client: &SorobanRpcClient,
    contract_id: &str,
    candidate_bytes: &[u8],
    network: &str,
) -> Result<(sdkt_wasm::SpecDiff, sdkt_wasm::UpgradeVerdict, String), String> {
    // Candidate WASM is parsed offline first (fail-fast on malformed input).
    sdkt_wasm::parse_metadata(candidate_bytes)
        .map_err(|e| format!("candidate is not valid WASM: {}", e))?;

    let (deployed_bytes, wasm_hash) =
        fetch_deployed_contract_wasm(client, contract_id, network).await?;

    // "old" side is the deployed contract; "new" side is the local candidate.
    let diff = sdkt_wasm::diff_wasm(&deployed_bytes, candidate_bytes)
        .map_err(|e| format!("failed to diff contracts: {}", e))?;
    let verdict = sdkt_wasm::UpgradeVerdict::from_diff(&diff);

    Ok((diff, verdict, wasm_hash))
}

async fn run_upgrade_safety(
    client: &SorobanRpcClient,
    contract_id: &str,
    alias: Option<&str>,
    candidate_bytes: &[u8],
    network: &str,
    fmt: OutputFormat,
) -> Result<(), String> {
    let (_diff, verdict, wasm_hash) =
        upgrade_assurance_against_deployed(client, contract_id, candidate_bytes, network).await?;

    if fmt == OutputFormat::Json {
        let json_str = if let Some(alias) = alias {
            let mut output = serde_json::to_value(&verdict).map_err(|e| format!("{}", e))?;
            output["contract_id"] = serde_json::json!(contract_id);
            output["alias"] = serde_json::json!(alias);
            serde_json::to_string_pretty(&output).map_err(|e| format!("{}", e))?
        } else {
            serde_json::to_string_pretty(&verdict).map_err(|e| format!("{}", e))?
        };
        println!("{json_str}");
    } else {
        print_upgrade_verdict(&verdict);
        println!();
        println!(
            "Baseline: live contract {} on {} (WASM {})",
            format_contract_display(contract_id, alias),
            network,
            wasm_hash
        );
    }
    Ok(())
}

/// Directory names pruned during recursive source discovery: build output
/// (`target`, `node_modules`) and VCS internals (`.git`) hold generated or
/// vendored `.rs` files that are not the project's own sources. Auditing
/// them wastes time and reports findings against code the operator does
/// not own. Matched by name at any depth.
const SKIPPED_DISCOVERY_DIRS: &[&str] = &["target", ".git", "node_modules"];

fn collect_rust_sources(path: &std::path::Path) -> Result<Vec<std::path::PathBuf>, std::io::Error> {
    if path.is_file() {
        // Preserve the single-file audit behavior for explicitly supplied source
        // files, including temporary files without a `.rs` extension. Directory
        // discovery below remains restricted to Rust source files. An
        // explicitly supplied file is audited even inside a skipped
        // directory (e.g. a generated file under `target/` passed directly).
        return Ok(vec![path.to_path_buf()]);
    }

    if !path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("path does not exist: {}", path.display()),
        ));
    }

    let mut files = Vec::new();
    // The supplied root itself is always traversed, even if it is named
    // like a skipped directory — the operator pointed at it explicitly.
    // Only directories discovered below it are pruned by name.
    let mut stack = vec![path.to_path_buf()];

    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let entry_path = entry.path();
            let file_type = entry.file_type()?;

            if file_type.is_dir() {
                let name = entry.file_name();
                if SKIPPED_DISCOVERY_DIRS
                    .iter()
                    .any(|skipped| name.as_os_str() == *skipped)
                {
                    continue;
                }
                stack.push(entry_path);
            } else if file_type.is_file() && entry_path.extension().is_some_and(|ext| ext == "rs") {
                files.push(entry_path);
            }
        }
    }

    files.sort();
    Ok(files)
}

#[cfg(test)]
mod collect_rust_sources_tests {
    use super::*;

    fn fixture_tree(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "sdkt-collect-sources-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            "src/lib.rs",
            "src/nested/mod.rs",
            "target/debug/build/pkg/out/generated.rs",
            "crates/inner/target/release/generated.rs",
            "crates/inner/src/lib.rs",
            ".git/hooks/sample.rs",
            "node_modules/dep/index.rs",
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "// fixture\n").unwrap();
        }
        root
    }

    #[test]
    fn directory_discovery_skips_generated_and_vcs_dirs_at_any_depth() {
        let root = fixture_tree("skip");
        let discovered = collect_rust_sources(&root).expect("discovery succeeds");
        let relative: Vec<String> = discovered
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            relative,
            vec![
                "crates/inner/src/lib.rs".to_string(),
                "src/lib.rs".to_string(),
                "src/nested/mod.rs".to_string(),
            ],
            "only project sources, in deterministic sorted order"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicitly_supplied_file_inside_skipped_dir_is_still_collected() {
        let root = fixture_tree("explicit");
        let generated = root.join("target/debug/build/pkg/out/generated.rs");
        let discovered = collect_rust_sources(&generated).expect("single file succeeds");
        assert_eq!(discovered, vec![generated]);
        let _ = std::fs::remove_dir_all(&root);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Windows debug builds overflow the default 1 MB main-thread stack
    // (introduced by the invoke command's deeper async call chain). Unix
    // platforms default to 8 MB, so only Windows users hit this. Run the
    // runtime on an explicitly sized thread so all platforms use the same
    // effective stack size. The runtime is created inside the spawned thread
    // so the CLI's async execution actually occurs on the larger stack.
    let result = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build Tokio runtime");

            // The boxed error is not `Send`, so string-ify it inside the
            // thread and rebuild a `Send` error on this side.
            match rt.block_on(async_main()) {
                Ok(()) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        })?
        .join()
        .map_err(|_| "main thread panicked".to_string())?;

    result.map_err(|e| -> Box<dyn std::error::Error> { e.into() })
}

// — `sdkt doctor`: baseline environment/project diagnostics.
//
// Core scope only: runtime, toolchain, project/config validity, and clear
// handling of non-project directories. Network/identity/plugin checks are
// intentionally out of scope for the doctor core.

/// Severity of a single diagnostic check result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Ok,
    Warning,
    Error,
}

/// One diagnostic check result: stable ID, status, message, optional fix hint.
#[derive(Debug, Clone, serde::Serialize)]
struct DoctorCheck {
    /// Stable machine-readable identifier (e.g. `runtime-version`).
    id: &'static str,
    status: CheckStatus,
    /// Human-readable one-line summary. Never contains secret material.
    message: String,
    /// Optional remediation hint shown only when status is not Ok.
    #[serde(skip_serializing_if = "Option::is_none")]
    remediation: Option<String>,
}

impl DoctorCheck {
    fn ok(id: &'static str, message: impl Into<String>) -> Self {
        Self {
            id,
            status: CheckStatus::Ok,
            message: message.into(),
            remediation: None,
        }
    }
    fn warn(id: &'static str, message: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self {
            id,
            status: CheckStatus::Warning,
            message: message.into(),
            remediation: Some(remediation.into()),
        }
    }
    fn err(id: &'static str, message: impl Into<String>, remediation: impl Into<String>) -> Self {
        Self {
            id,
            status: CheckStatus::Error,
            message: message.into(),
            remediation: Some(remediation.into()),
        }
    }
}

/// Aggregate doctor report.
#[derive(Debug, serde::Serialize)]
struct DoctorReport {
    checks: Vec<DoctorCheck>,
    /// true when no check has status Error (warnings allowed).
    healthy: bool,
}

impl DoctorReport {
    fn from_checks(checks: Vec<DoctorCheck>) -> Self {
        let healthy = checks.iter().all(|c| c.status != CheckStatus::Error);
        Self { checks, healthy }
    }
}

/// Pure executable lookup: true when `program` — or `program.exe`, the
/// Windows naming — exists as a file in any PATH entry. Checking the `.exe`
/// form on every platform is harmless (those files never exist as bare names
/// elsewhere) and keeps discovery correct on Windows without cfg hacks.
fn path_contains_command(path_var: &std::ffi::OsStr, program: &str) -> bool {
    std::env::split_paths(path_var)
        .any(|dir| dir.join(program).is_file() || dir.join(format!("{program}.exe")).is_file())
}

/// Look for a runnable program on PATH (name only; no output capture).
fn command_on_path(program: &str) -> bool {
    path_contains_command(&std::env::var_os("PATH").unwrap_or_default(), program)
}

/// True when `path` names a `.sdktplugin` bundle (case-insensitive extension).
/// Single predicate shared by the plugin install and update paths so the two
/// cannot drift apart.
fn is_sdktplugin_bundle(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("sdktplugin"))
}

/// Read a raw 32-byte Ed25519 public key file, exiting with a clear error on failure.
fn read_public_key_or_exit(
    key_path: &str,
) -> sdkt_audit::plugin_store::ed25519_dalek::VerifyingKey {
    let bytes = std::fs::read(key_path).unwrap_or_else(|e| {
        eprintln!("Error reading public key: {}", e);
        process::exit(1);
    });
    let arr: [u8; 32] = bytes.try_into().unwrap_or_else(|_| {
        eprintln!("Error: public key must be exactly 32 bytes");
        process::exit(1);
    });
    sdkt_audit::plugin_store::ed25519_dalek::VerifyingKey::from_bytes(&arr).unwrap_or_else(|_| {
        eprintln!("Error: invalid Ed25519 public key");
        process::exit(1);
    })
}

/// True when `installed` (the line-separated output of
/// `rustup target list --installed`) contains a WASM target that `sdkt build`
/// can compile contracts with. The build engine hardcodes
/// `wasm32-unknown-unknown` (see `sdkt_core::build`); `wasm32v1-none` is the
/// modern equivalent used by current soroban-sdk toolchains. `wasm32-wasip1`
/// is a plugin/playground target, NOT a contract build target, so it must not
/// count.
fn wasm_target_present(installed: &str) -> bool {
    installed.lines().any(|l| {
        let t = l.trim();
        t == "wasm32-unknown-unknown" || t == "wasm32v1-none"
    })
}

/// Detect the Rust WASM build target via `rustup target list --installed`
/// (offline, no compilation). Returns None when rustup cannot be executed.
fn wasm_target_installed() -> Option<bool> {
    let output = std::process::Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .ok()?;
    Some(wasm_target_present(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Collect baseline diagnostic checks. Purely offline and side-effect free.
fn collect_doctor_checks() -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    // 1. sdkt runtime availability (running means installed; report version).
    checks.push(DoctorCheck::ok(
        "sdkt-runtime",
        format!("sdkt {} is running", env!("CARGO_PKG_VERSION")),
    ));

    // 2. Rust/Cargo availability — required for `sdkt build` / source installs.
    let cargo = command_on_path("cargo");
    let rustc = command_on_path("rustc");
    if cargo && rustc {
        checks.push(DoctorCheck::ok(
            "rust-toolchain",
            "cargo and rustc found on PATH",
        ));
    } else {
        let missing = match (cargo, rustc) {
            (false, false) => "cargo and rustc are both missing".to_string(),
            (false, _) => "cargo is missing".to_string(),
            (_, false) => "rustc is missing".to_string(),
            _ => unreachable!(),
        };
        checks.push(DoctorCheck::warn(
            "rust-toolchain",
            format!("{missing} — `sdkt build` and source installs will not work"),
            "Install Rust via rustup: https://rustup.rs (prebuilt-release users can ignore this warning)",
        ));
    }

    // 3. WASM build target availability — required for `sdkt build`.
    if !cargo {
        checks.push(DoctorCheck::warn(
            "wasm-target",
            "skipped: cargo/rustup not available",
            "Install Rust first; then run `rustup target add wasm32-unknown-unknown`",
        ));
    } else {
        match wasm_target_installed() {
            Some(true) => {
                checks.push(DoctorCheck::ok(
                    "wasm-target",
                    "a WASM build target is installed",
                ));
            }
            Some(false) => {
                checks.push(DoctorCheck::err(
                    "wasm-target",
                    "no WASM build target installed — `sdkt build` will fail",
                    "Run: rustup target add wasm32-unknown-unknown",
                ));
            }
            None => {
                checks.push(DoctorCheck::warn(
                    "wasm-target",
                    "could not verify WASM target (rustup not available or not managing the toolchain)",
                    "Verify with: rustup target list --installed",
                ));
            }
        }
    }

    // 4. Project/config validity — only when a `.sdkt.toml` is present.
    let config_path = std::path::Path::new(".sdkt.toml");
    if !config_path.exists() {
        checks.push(DoctorCheck::warn(
            "project-config",
            "no .sdkt.toml in the current directory (not inside an sdkt project)",
            "Run `sdkt init <name>` to create a project, or cd into one",
        ));
    } else {
        match DevKitConfig::from_file(config_path) {
            Ok(config) => {
                // Reuse the shared project graph resolver as the validity oracle.
                match sdkt_core::project::validate_project(&config) {
                    Ok(()) => {
                        let mut sections = Vec::new();
                        if config.decode.max_depth != DevKitConfig::default().decode.max_depth
                            || config.decode.allow_fallback_hex
                                != DevKitConfig::default().decode.allow_fallback_hex
                        {
                            sections.push(format!(
                                "decode: max_depth={}, allow_fallback_hex={}",
                                config.decode.max_depth, config.decode.allow_fallback_hex
                            ));
                        }
                        if config.storage.max_entries != DevKitConfig::default().storage.max_entries
                            || config.storage.ttl_warning_days
                                != DevKitConfig::default().storage.ttl_warning_days
                        {
                            sections.push(format!(
                                "storage: max_entries={}, ttl_warning_days={}",
                                config.storage.max_entries, config.storage.ttl_warning_days
                            ));
                        }
                        let detail = if sections.is_empty() {
                            String::new()
                        } else {
                            format!("; custom {}", sections.join("; "))
                        };
                        checks.push(DoctorCheck::ok(
                            "project-config",
                            format!(
                                ".sdkt.toml is valid ({} contract(s) configured){}",
                                config.contracts.len(),
                                detail
                            ),
                        ));
                    }
                    Err(e) => {
                        checks.push(DoctorCheck::err(
                            "project-config",
                            format!(".sdkt.toml is invalid: {e}"),
                            "Fix the [contracts] dependency graph errors reported above",
                        ));
                    }
                }
            }
            Err(e) => {
                checks.push(DoctorCheck::err(
                    "project-config",
                    format!(".sdkt.toml failed to parse: {e}"),
                    "Fix the TOML syntax errors reported above",
                ));
            }
        }
    }

    checks
}

/// Pretty-print the doctor report (human-readable output).
fn print_doctor_pretty(report: &DoctorReport) {
    println!("sdkt doctor");
    println!("===========");
    for check in &report.checks {
        let icon = match check.status {
            CheckStatus::Ok => "✓",
            CheckStatus::Warning => "!",
            CheckStatus::Error => "✗",
        };
        println!("  [{icon}] {}: {}", check.id, check.message);
        if let Some(rem) = &check.remediation {
            println!("        fix: {rem}");
        }
    }
    println!();
    if report.healthy {
        println!("Result: HEALTHY (no errors; warnings are non-fatal)");
    } else {
        println!("Result: UNHEALTHY (one or more checks failed)");
    }
}

/// Execute `sdkt doctor`. Exit code: 0 healthy/warnings, 1 any error.
fn run_doctor(fmt: OutputFormat) {
    let report = DoctorReport::from_checks(collect_doctor_checks());
    match fmt {
        OutputFormat::Json => {
            // Machine-readable; contains no secret material by construction —
            // messages are built from fixed strings + version/counts only.
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("doctor report serializes")
            );
        }
        OutputFormat::Pretty => print_doctor_pretty(&report),
    }
    if !report.healthy {
        process::exit(1);
    }
}

/// Result of decoding an XDR payload when an optional ABI [`sdkt_wasm::ContractSpec`] is supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AbiDecodeResult {
    /// Formatted output string (pretty or compact JSON).
    output: String,
    /// Optional advisory note (e.g. when no custom type in the ABI matched).
    note: Option<String>,
}

fn decode_payload_with_optional_abi(
    input: &str,
    type_hint: Option<&str>,
    fmt: OutputFormat,
    max_depth: u32,
    allow_fallback_hex: bool,
    contract_spec: Option<&sdkt_wasm::ContractSpec>,
) -> Result<AbiDecodeResult, String> {
    let generic_json =
        match decode_with_config(input, type_hint, fmt, max_depth, allow_fallback_hex) {
            Ok(j) => j,
            Err(e) => {
                return if contract_spec.is_some() {
                    Err(format!(
                        "Failed to decode XDR input '{}': {}",
                        input.trim(),
                        e
                    ))
                } else {
                    Err(e.to_string())
                };
            }
        };

    let Some(spec) = contract_spec else {
        return Ok(AbiDecodeResult {
            output: generic_json,
            note: None,
        });
    };

    let is_scval_compatible = matches!(
        type_hint.map(|t| t.to_ascii_lowercase()).as_deref(),
        None | Some("auto") | Some("scval")
    );
    let scval = if is_scval_compatible {
        sdkt_xdr::scval_from_base64(input)
            .or_else(|| serde_json::from_str::<stellar_xdr::ScVal>(&generic_json).ok())
    } else {
        None
    };

    if let Some(scval) = scval {
        let decoded = sdkt_xdr::abi_decode::decode_with_abi(spec, &scval, None);
        if let Some(matched_type) = &decoded.matched_type {
            let type_name = matched_type.strip_prefix("udt:").unwrap_or(matched_type);
            let named_fields: serde_json::Map<String, serde_json::Value> = decoded
                .fields
                .as_ref()
                .map(|fields| {
                    fields
                        .iter()
                        .map(|(k, v)| {
                            let clean_key = k
                                .trim_matches('"')
                                .trim_start_matches("sym(\"")
                                .trim_end_matches("\")")
                                .to_string();
                            (clean_key, serde_json::Value::String(v.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let clean_label = if !named_fields.is_empty() {
                format!(
                    "{} {{ {} }}",
                    type_name,
                    named_fields
                        .iter()
                        .map(|(k, v)| format!("{}: {}", k, v.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                decoded.label.clone()
            };
            let abi_json_val = serde_json::json!({
                "type": type_name,
                "matched_type": matched_type,
                "label": clean_label,
                "fields": named_fields,
                "raw": decoded.raw,
            });
            let formatted = sdkt_xdr::format_json(&abi_json_val, fmt).map_err(|e| e.to_string())?;
            return Ok(AbiDecodeResult {
                output: formatted,
                note: None,
            });
        }
    }

    Ok(AbiDecodeResult {
        output: generic_json,
        note: Some(
            "Note: no custom type in ABI matched the decoded value; showing generic decoding."
                .to_string(),
        ),
    })
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Decode {
            payload,
            r#type,
            format,
            file,
            abi,
            abi_contract,
            net,
        } => {
            if let Err(e) =
                commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
            {
                eprintln!("Error: {e}");
                process::exit(1);
            }

            let json_mode = parse_format_str(&format) == OutputFormat::Json;
            let contract_spec: Option<sdkt_wasm::ContractSpec> = if abi.is_some()
                || abi_contract.is_some()
            {
                let client = resolve_rpc_client(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );
                match commands::abi::resolve_abi_spec(abi.as_ref(), abi_contract.as_ref(), &client)
                    .await
                {
                    Ok(spec) => spec,
                    Err(e) => {
                        let msg = match abi.as_deref() {
                            Some(path) if !e.contains(path) => format!("Error: {path}: {e}"),
                            _ => format!("Error: {e}"),
                        };
                        fail_cli(msg, json_mode);
                    }
                }
            } else {
                None
            };

            let input = match (file, payload) {
                (Some(path), _) => fs::read_to_string(&path).unwrap_or_else(|e| {
                    fail_cli(
                        format!("Failed to read input file '{}': {}", path, e),
                        json_mode,
                    )
                }),
                (None, Some(p)) => p,
                (None, None) => fail_cli(
                    "no input provided: pass XDR as an argument or use --file",
                    json_mode,
                ),
            };

            let fmt = parse_format_str(&format);
            let cfg = load_config();
            if let Err(problems) = cfg.validate(Path::new(".")) {
                let msg = problems
                    .iter()
                    .map(|p| format!("{}.{}: {}", p.section, p.key, p.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                fail_cli(msg, json_mode);
            }
            let decoded = match decode_payload_with_optional_abi(
                &input,
                r#type.as_deref(),
                fmt,
                cfg.decode.max_depth,
                cfg.decode.allow_fallback_hex,
                contract_spec.as_ref(),
            ) {
                Ok(d) => d,
                Err(e) => fail_cli(e, json_mode),
            };
            if let Some(note) = decoded.note {
                eprintln!("{note}");
            }
            println!("{}", decoded.output);
        }
        Commands::Encode { values } => match run_encode(&values) {
            Ok(b64) => println!("{}", b64),
            Err(e) => {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
        },
        Commands::Storage {
            action,
            abi,
            abi_contract,
            net,
        } => {
            // Storage estimate is completely offline and self-contained; dispatch
            // before shared storage RPC client setup or on-chain ABI resolution.
            if let StorageAction::Estimate {
                wasm,
                ledgers,
                format,
            } = &action
            {
                if abi.is_some() || abi_contract.is_some() {
                    eprintln!(
                        "Error: --abi and --abi-contract options do not apply to 'storage estimate'"
                    );
                    process::exit(1);
                }

                let fmt = parse_format_str(format);
                let wasm_bytes = match fs::read(wasm) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("Error: cannot read WASM '{}': {}", wasm, e);
                        process::exit(1);
                    }
                };

                let spec = match parse_contract_spec(&wasm_bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}: {}", wasm, e);
                        process::exit(1);
                    }
                };

                let estimate = sdkt_storage::estimate_storage_from_spec(&spec, wasm, *ledgers);

                match fmt {
                    OutputFormat::Json => {
                        let json_str = serde_json::to_string_pretty(&estimate)
                            .expect("storage cost estimate serializes");
                        println!("{}", json_str);
                    }
                    _ => {
                        print!("{}", estimate);
                    }
                }
                return Ok(());
            }

            // Storage storage-diff is completely offline and self-contained; dispatch
            // before shared storage RPC client setup or on-chain ABI resolution.
            if let StorageAction::StorageDiff {
                old,
                new,
                extend_plan,
                format,
            } = &action
            {
                if let Err(e) =
                    commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
                {
                    eprintln!("Error: {e}");
                    process::exit(1);
                }

                let fmt = parse_format_str(format);
                // Resolve the RPC client lazily: only `--abi-contract` needs the
                // network. The local `--abi` and no-ABI paths are fully offline
                // so an unavailable or unconfigured network profile must not
                // cause the command to fail before either snapshot is read.
                let contract_spec = if let Some(id) = abi_contract.as_ref() {
                    let diff_client = resolve_rpc_client(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    );
                    commands::abi::resolve_abi_spec(None, Some(id), &diff_client).await?
                } else if let Some(wasm_path) = abi.as_ref() {
                    Some(commands::abi::load_local_abi(wasm_path)?)
                } else {
                    None
                };

                // Load old snapshot JSON (output of `sdkt storage analyze --format json`).
                let old_bytes = match fs::read(old) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("Failed to read --old snapshot '{old}': {e}");
                        process::exit(1);
                    }
                };
                let old_report: sdkt_storage::StorageReport =
                    match serde_json::from_slice(&old_bytes) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("Failed to parse --old snapshot '{old}': {e}");
                            process::exit(1);
                        }
                    };

                // Load new snapshot JSON.
                let new_bytes = match fs::read(new) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("Failed to read --new snapshot '{new}': {e}");
                        process::exit(1);
                    }
                };
                let new_report: sdkt_storage::StorageReport =
                    match serde_json::from_slice(&new_bytes) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("Failed to parse --new snapshot '{new}': {e}");
                            process::exit(1);
                        }
                    };

                let mut old_snap = match sdkt_storage::StorageSnapshot::from_report(&old_report) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Failed to load --old snapshot '{old}': {e}");
                        process::exit(1);
                    }
                };
                let mut new_snap = match sdkt_storage::StorageSnapshot::from_report(&new_report) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Failed to load --new snapshot '{new}': {e}");
                        process::exit(1);
                    }
                };
                if let Some(spec) = contract_spec.as_ref() {
                    for entry in old_snap
                        .entries
                        .iter_mut()
                        .chain(new_snap.entries.iter_mut())
                    {
                        entry.label = Some(storage_key_label(&entry.key, spec));
                    }
                }
                let diff = match sdkt_storage::diff_snapshots(&old_snap, &new_snap) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(1);
                    }
                };

                if *extend_plan {
                    let plan = sdkt_storage::derive_extend_plan(&diff);
                    if fmt == OutputFormat::Json {
                        let out = serde_json::json!({
                            "diff": &diff,
                            "extend_plan": &plan,
                        });
                        println!("{}", serde_json::to_string(&out)?);
                    } else {
                        print_diff_pretty(&diff);
                        println!();
                        println!("Extension Plan");
                        println!("  Contract:            {}", plan.contract_id);
                        if plan.keys.is_empty() {
                            println!("  Keys:                (none — nothing to remediate)");
                        } else {
                            println!("  Keys ({}):", plan.keys.len());
                            for (i, k) in plan.keys.iter().enumerate() {
                                println!("    #{} {}", i + 1, k);
                            }
                        }
                        println!("  Suggested --ledgers: {}", plan.suggested_ledgers);
                        println!("  Reason:              {}", plan.suggested_ledgers_reason);
                        // Issue #377: the ready-to-run extend command covers
                        // ONLY the extendable (expiring-soon) keys. Removed
                        // keys are gone from the ledger — `ExtendFootprintTtl`
                        // cannot bring them back — so they are never listed
                        // in an extend command. When there are no extendable
                        // keys, no extend command is printed at all.
                        if !plan.extendable_keys.is_empty() {
                            println!();
                            println!("  Ready-to-run:");
                            let mut net_args = String::new();
                            if let Some(ref p) = net.network_profile {
                                net_args
                                    .push_str(&format!(" --network-profile {}", shell_quote(p)));
                            }
                            if let Some(ref u) = net.rpc_url {
                                net_args.push_str(&format!(" --rpc-url {}", shell_quote(u)));
                            }
                            if let Some(ref pass) = net.network_passphrase {
                                net_args.push_str(&format!(
                                    " --network-passphrase {}",
                                    shell_quote(pass)
                                ));
                            }

                            let key_args: String = plan
                                .extendable_keys
                                .iter()
                                .map(|k| format!(" --key {}", shell_quote(k)))
                                .collect::<Vec<_>>()
                                .join("");
                            println!(
                                "    sdkt storage extend --contract {} --ledgers {}{}{}",
                                shell_quote(&plan.contract_id),
                                plan.suggested_ledgers,
                                net_args,
                                key_args
                            );
                        }
                        if !plan.removed_keys.is_empty() {
                            println!();
                            println!(
                                "  Removed keys ({}) cannot be extended — they are gone from",
                                plan.removed_keys.len()
                            );
                            println!("  the ledger. Restore them with:");
                            println!(
                                "    sdkt storage restore --contract {} --envelope <ENVELOPE>",
                                shell_quote(&plan.contract_id)
                            );
                            println!("  where <ENVELOPE> is the invocation envelope that failed");
                            println!("  on archived state for these keys:");
                            for (i, k) in plan.removed_keys.iter().enumerate() {
                                println!("    #{} {}", i + 1, k);
                            }
                        }
                    }
                } else if fmt == OutputFormat::Json {
                    println!("{}", serde_json::to_string(&diff)?);
                } else {
                    print_diff_pretty(&diff);
                }
                return Ok(());
            }

            if let Err(e) =
                commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
            {
                eprintln!("Error: {e}");
                process::exit(1);
            }

            let analyze_extra_keys = if let StorageAction::Analyze {
                contract_id,
                key_xdr,
                map_key,
                key_arg,
                durability,
                ..
            } = &action
            {
                match resolve_storage_analyze_keys(
                    contract_id,
                    key_xdr,
                    map_key.as_deref(),
                    key_arg,
                    durability,
                ) {
                    Ok(k) => Some(k),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(1);
                    }
                }
            } else {
                None
            };

            let client = resolve_rpc_client(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            );

            // Load ABI spec if provided. Two mutually exclusive sources:
            // a local WASM file (`--abi`) or a deployed contract's on-chain WASM
            // fetched via the path (`--abi-contract`).
            let contract_spec: Option<sdkt_wasm::ContractSpec> =
                commands::abi::resolve_abi_spec(abi.as_ref(), abi_contract.as_ref(), &client)
                    .await?;

            match action {
                StorageAction::Check {
                    contract_id,
                    key_xdr,
                    format,
                } => {
                    let fmt = parse_format_str(&format);
                    let client = resolve_rpc_client(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    );

                    // Load ABI spec if provided for storage decoding.
                    // Issue #375: honour [storage] config instead of the
                    // hardcoded defaults inside get_ttl_info().
                    let cfg = load_config();
                    // Repeatable --key-xdr: validate as XDR LedgerKeys so the
                    // configured max_entries batch size has something to chunk.
                    // (Without them the check fetches only the instance entry.)
                    let mut extra_keys: Vec<String> = Vec::new();
                    for raw in &key_xdr {
                        if let Err(e) = sdkt_xdr::decode_ledger_key(raw) {
                            fail_cli(format!("invalid LedgerKey: {e}"), fmt == OutputFormat::Json);
                        }
                        extra_keys.push(raw.clone());
                    }
                    match get_ttl_info_for_keys(
                        &client,
                        &contract_id,
                        &extra_keys,
                        cfg.storage.max_entries,
                        cfg.storage.ttl_warning_days.saturating_mul(17_280),
                    )
                    .await
                    {
                        Ok(ttl_info) => {
                            if fmt == OutputFormat::Json {
                                let mut output = serde_json::to_value(&ttl_info)?;
                                if let Some(spec) = contract_spec.as_ref() {
                                    output["abi"] = serde_json::json!({
                                            "functions": spec.functions.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
                                            "events": spec.events.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
                                            "custom_types": spec.custom_types.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
                                    });
                                }
                                println!("{}", serde_json::to_string(&output)?);
                            } else {
                                println!("Storage Check for Contract ID: {}", contract_id);
                                println!("Total Entries: {}", ttl_info.entries.len());
                                for (i, entry) in ttl_info.entries.iter().enumerate() {
                                    println!("\nEntry #{}", i + 1);
                                    println!("  Key: {}", entry.key);
                                    println!("  Current TTL: {} ledgers", entry.current_ttl);
                                    println!("  Remaining: {}", entry.expiration_time);
                                    println!(
                                        "  Est. Extension Cost: {} stroops",
                                        entry.extension_cost_stroops
                                    );
                                }

                                if let Some(spec) = contract_spec {
                                    println!("\nABI Functions:");
                                    for f in &spec.functions {
                                        println!("  - {} ({})", f.name, f.doc);
                                    }
                                    println!("\nABI Events:");
                                    for e in &spec.events {
                                        println!("  - {}", e.name);
                                    }
                                    if !spec.custom_types.is_empty() {
                                        println!("\nABI Custom Types:");
                                        for t in &spec.custom_types {
                                            println!("  - {} ({})", t.name, t.kind);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Error fetching storage TTL: {}", e);
                            process::exit(1);
                        }
                    }
                }
                StorageAction::Estimate { .. } => unreachable!(),
                StorageAction::Analyze {
                    contract_id,
                    format,
                    ..
                } => {
                    let fmt = parse_format_str(&format);
                    let extra_keys = analyze_extra_keys.expect("resolved for Analyze");

                    let target_net = commands::network::resolve_target_network(None, &net).ok();
                    let (client, network_name) = match target_net {
                        Some(tn) => (tn.client, Some(tn.network_name)),
                        None => (
                            resolve_rpc_client(
                                net.rpc_url.clone(),
                                net.network_passphrase.clone(),
                                net.network_profile.clone(),
                            ),
                            None,
                        ),
                    };
                    let cfg = load_config();
                    let mut analyzer = sdkt_storage::StorageAnalyzer::with_config(
                        client,
                        cfg.storage.max_entries,
                        cfg.storage.ttl_warning_days,
                    );
                    if let Some(net_name) = network_name {
                        analyzer = analyzer.with_network(net_name);
                    }

                    match analyzer
                        .inspect_contract_storage_keys(&contract_id, &extra_keys)
                        .await
                    {
                        Ok(mut report) => {
                            if let Some(spec) = contract_spec.as_ref() {
                                for entry in &mut report.entries {
                                    entry.label = Some(storage_key_label(&entry.key, spec));
                                }
                            }
                            if fmt == OutputFormat::Json {
                                println!("{}", serde_json::to_string(&report)?);
                            } else {
                                println!("Storage Analysis for Contract: {}", report.contract_id);
                                if let Some(ledger) = report.latest_ledger {
                                    println!("Latest Ledger: {}", ledger);
                                }
                                if let Some(ref net) = report.network {
                                    println!("Network:       {}", net);
                                }
                                println!("Total Entries: {}", report.total_entries);
                                println!("  Instance:    {}", report.instance_entries);
                                println!("  Persistent: {}", report.persistent_entries);
                                println!("  Temporary:   {}", report.temporary_entries);
                                if report.other_entries > 0 {
                                    println!("  Other:      {}", report.other_entries);
                                }
                                if let Some(summary) = &report.ttl_summary {
                                    println!("\nTTL Summary:");
                                    println!("  Min TTL:        {}", summary.minimum_ttl);
                                    println!("  Max TTL:        {}", summary.maximum_ttl);
                                    println!("  Average TTL:    {}", summary.average_ttl);
                                    println!(
                                        "  Expiring Soon:  {}",
                                        summary.expiring_entries_count
                                    );
                                    if let Some(cost) = summary.estimated_rent_cost {
                                        println!("  Est. Rent Cost: {} stroops", cost);
                                    }
                                }
                                if !report.entries.is_empty() {
                                    println!("\nEntries:");
                                    for (i, entry) in report.entries.iter().enumerate() {
                                        println!(
                                            "  #{:<3} [{}] ttl={} (~{}d) cost={} stroops",
                                            i + 1,
                                            entry.class.label(),
                                            entry.current_ttl,
                                            entry.days_remaining,
                                            entry.extension_cost_stroops
                                        );
                                        if let Some(label) = &entry.label {
                                            println!("        key={} label={}", entry.key, label);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Error analyzing storage: {}", e);
                            process::exit(1);
                        }
                    }
                }
                StorageAction::Extend {
                    contract,
                    ledgers,
                    key,
                    identity,
                    timeout,
                    interval,
                    format,
                } => {
                    let fmt = parse_format_str(&format);
                    if let Err(msg) = validate_poll_pair(timeout, interval) {
                        eprintln!("Error: {msg}");
                        process::exit(2);
                    }

                    if contract.trim().is_empty() {
                        eprintln!("Error: --contract / contract id must not be empty");
                        process::exit(1);
                    }
                    if ledgers == 0 {
                        eprintln!("Error: --ledgers must be greater than 0");
                        process::exit(1);
                    }
                    if let Err(e) = sdkt_rpc::collect_extend_keys(&contract, &key) {
                        let err_str = e.to_string();
                        let msg = match &e {
                            sdkt_rpc::RpcError::Rpc(inner) => inner.as_str(),
                            _ => err_str.strip_prefix("RPC error: ").unwrap_or(&err_str),
                        };
                        eprintln!("Error: {msg}");
                        process::exit(1);
                    }

                    let network_config = resolve_network_config(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    )?;
                    let network = match network_config.passphrase.as_str() {
                        "Test SDF Network ; September 2015" => sdkt_xdr::sign::Network::Testnet,
                        "Public Global Stellar Network ; September 2015" => {
                            sdkt_xdr::sign::Network::Mainnet
                        }
                        "Test SDF Future Network ; October 2022" => {
                            sdkt_xdr::sign::Network::Futurenet
                        }
                        other => sdkt_xdr::sign::Network::Custom(other.to_string()),
                    };
                    let network_is_explicit = net.rpc_url.is_some()
                        || net.network_passphrase.is_some()
                        || net.network_profile.is_some();
                    if let Err(e) =
                        sdkt_core::guard_mutating_network(&network_config, network_is_explicit)
                    {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }

                    let identity_store = sdkt_storage::IdentityStore::new()
                        .map_err(|e| format!("Failed to access identity store: {}", e))?;
                    // `--identity` defaults to the reserved "default" sentinel;
                    // resolve it to the configured default identity, if any.
                    let identity_obj = identity_store
                        .resolve_signing_identity(&identity)
                        .map_err(|e| format!("Failed to resolve signing identity: {}", e))?;
                    let signing_key = identity_store
                        .load_signing_key(&identity_obj.name)
                        .map_err(|e| {
                            format!(
                                "Failed to load signing key for '{}': {}",
                                identity_obj.name, e
                            )
                        })?;
                    let signer = sdkt_xdr::sign::Ed25519Signer::from_seed(&signing_key.to_bytes());
                    let source_account = identity_obj.public_key.clone();
                    let poll_cfg = sdkt_rpc::PollConfig {
                        timeout: Duration::from_secs(timeout),
                        interval: Duration::from_secs(interval),
                    };
                    let client = SorobanRpcClient::from_config(&network_config);

                    match extend_footprint(
                        &client,
                        &contract,
                        &key,
                        ledgers,
                        &source_account,
                        &signer,
                        network,
                        &poll_cfg,
                    )
                    .await
                    {
                        Ok(res) => {
                            if fmt == OutputFormat::Json {
                                println!("{}", serde_json::to_string(&res)?);
                            } else {
                                println!("Storage TTL Extend");
                                println!("  Contract:       {}", res.contract_id);
                                println!("  Extend To:      {} (ledger)", res.extend_to);
                                println!("  Footprint Keys: {}", res.footprint_keys.len());
                                for (i, k) in res.footprint_keys.iter().enumerate() {
                                    println!("    #{} {}", i + 1, k);
                                }
                                println!("  TX Hash:        {}", res.hash);
                                println!("  Fee:            {} stroops", res.fee);
                                println!("  Status:         {}", res.status);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error extending storage TTL: {}", e);
                            process::exit(1);
                        }
                    }
                }
                StorageAction::Restore {
                    contract,
                    envelope,
                    identity,
                    dry_run,
                    timeout,
                    interval,
                    format,
                } => {
                    let fmt = parse_format_str(&format);
                    if let Err(msg) = validate_poll_pair(timeout, interval) {
                        eprintln!("Error: {msg}");
                        process::exit(2);
                    }

                    if contract.trim().is_empty() {
                        eprintln!("Error: --contract / contract id must not be empty");
                        process::exit(1);
                    }
                    if let Err(e) = sdkt_xdr::decode_contract_id(contract.trim()) {
                        eprintln!("Error: invalid --contract '{}': {}", contract, e);
                        process::exit(1);
                    }
                    if envelope.trim().is_empty() {
                        eprintln!("Error: --envelope must not be empty");
                        process::exit(1);
                    }
                    if let Err(e) =
                        sdkt_xdr::decode(envelope.trim(), Some("TransactionEnvelope"), fmt)
                    {
                        eprintln!(
                            "Error: --envelope is not a base64 XDR TransactionEnvelope: {}",
                            e
                        );
                        process::exit(1);
                    }

                    let network_config = resolve_network_config(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    )?;
                    let network = match network_config.passphrase.as_str() {
                        "Test SDF Network ; September 2015" => sdkt_xdr::sign::Network::Testnet,
                        "Public Global Stellar Network ; September 2015" => {
                            sdkt_xdr::sign::Network::Mainnet
                        }
                        "Test SDF Future Network ; October 2022" => {
                            sdkt_xdr::sign::Network::Futurenet
                        }
                        other => sdkt_xdr::sign::Network::Custom(other.to_string()),
                    };
                    let network_is_explicit = net.rpc_url.is_some()
                        || net.network_passphrase.is_some()
                        || net.network_profile.is_some();
                    if let Err(e) =
                        sdkt_core::guard_mutating_network(&network_config, network_is_explicit)
                    {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }

                    let identity_store = sdkt_storage::IdentityStore::new()
                        .map_err(|e| format!("Failed to access identity store: {}", e))?;
                    // `--identity` defaults to the reserved "default" sentinel;
                    // resolve it to the configured default identity, if any.
                    let identity_obj = identity_store
                        .resolve_signing_identity(&identity)
                        .map_err(|e| format!("Failed to resolve signing identity: {}", e))?;
                    let signing_key = identity_store
                        .load_signing_key(&identity_obj.name)
                        .map_err(|e| {
                            format!(
                                "Failed to load signing key for '{}': {}",
                                identity_obj.name, e
                            )
                        })?;
                    let signer = sdkt_xdr::sign::Ed25519Signer::from_seed(&signing_key.to_bytes());
                    let source_account = identity_obj.public_key.clone();
                    let poll_cfg = sdkt_rpc::PollConfig {
                        timeout: Duration::from_secs(timeout),
                        interval: Duration::from_secs(interval),
                    };
                    let client = SorobanRpcClient::from_config(&network_config);

                    match restore_footprint(
                        &client,
                        contract.trim(),
                        envelope.trim(),
                        &source_account,
                        &signer,
                        network,
                        dry_run,
                        &poll_cfg,
                    )
                    .await
                    {
                        Ok(res) => {
                            if fmt == OutputFormat::Json {
                                println!("{}", serde_json::to_string(&res)?);
                            } else {
                                if dry_run {
                                    println!("Storage Restore (dry run, not submitted)");
                                } else {
                                    println!("Storage Restore");
                                }
                                println!("  Contract:       {}", res.contract_id);
                                println!("  Restored Keys:  {}", res.restored_keys);
                                for (i, k) in res.footprint_keys.iter().enumerate() {
                                    println!("    #{} {}", i + 1, k);
                                }
                                println!(
                                    "  TX Hash:        {}",
                                    res.hash.as_deref().unwrap_or("(not submitted)")
                                );
                                println!(
                                    "  Fee:            {} stroops (min resource fee {})",
                                    res.fee, res.min_resource_fee
                                );
                                println!("  Status:         {}", res.status);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error restoring storage: {}", e);
                            process::exit(1);
                        }
                    }
                }
                StorageAction::Read {
                    contract,
                    key_xdr,
                    map_key,
                    key_arg,
                    instance,
                    durability,
                    format,
                } => {
                    let fmt = parse_format_str(&format);

                    if contract.trim().is_empty() {
                        eprintln!("Error: --contract must not be empty");
                        process::exit(1);
                    }

                    // Resolve the LedgerKey from exactly one source: the raw
                    // `--key-xdr` escape hatch, a typed `--map-key` spec, or
                    // `--instance`.
                    let key_xdr = match resolve_storage_read_key(
                        &contract,
                        key_xdr.as_deref(),
                        map_key.as_deref(),
                        &key_arg,
                        instance,
                        &durability,
                    ) {
                        Ok(k) => k,
                        Err(e) => {
                            eprintln!("Error: {e}");
                            process::exit(1);
                        }
                    };

                    let network_config = resolve_network_config(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    )?;
                    let client = SorobanRpcClient::from_config(&network_config);

                    let contract_spec: Option<sdkt_wasm::ContractSpec> =
                        commands::abi::resolve_abi_spec(
                            abi.as_ref(),
                            abi_contract.as_ref(),
                            &client,
                        )
                        .await?;

                    match read_contract_state(&client, &contract, &key_xdr, contract_spec.as_ref())
                        .await
                    {
                        Ok(res) => {
                            // TTL context is optional enrichment. If fetching
                            // the current ledger fails, keep the absolute TTL
                            // display and existing JSON shape.
                            let ttl_context = if let Some(live_until) = res.live_until_ledger {
                                client.get_ledger().await.ok().map(|ledger| {
                                    let remaining = live_until.saturating_sub(ledger.sequence);
                                    (remaining, remaining <= EXPIRING_SOON_LEDGERS)
                                })
                            } else {
                                None
                            };

                            if fmt == OutputFormat::Json {
                                let mut output = serde_json::to_value(&res)?;
                                if let Some((remaining, expiring_soon)) = ttl_context {
                                    output["ledgers_remaining"] = serde_json::json!(remaining);
                                    output["expiring_soon"] = serde_json::json!(expiring_soon);
                                }
                                println!("{}", serde_json::to_string(&output)?);
                            } else {
                                println!("Contract State Read");
                                println!("  Contract:       {}", res.contract_id);
                                println!("  Key:            {}", res.key);
                                println!("  Entry Type:     {}", res.entry_type);
                                if let Some(dur) = &res.durability {
                                    println!("  Durability:     {dur}");
                                }
                                if let Some(ttl) = res.live_until_ledger {
                                    if let Some((remaining, expiring_soon)) = ttl_context {
                                        let approx_days = remaining as f64 * 5.0 / 86_400.0;
                                        println!(
                                            "  Live Until:     {ttl} (ledger; {remaining} ledgers remaining, ~{approx_days:.2} days at 5s/ledger)"
                                        );
                                        if expiring_soon {
                                            println!(
                                                "  Caution:        Entry is expiring soon. Extend it with: sdkt storage extend --contract {} --key {} --ledgers {}",
                                                res.contract_id,
                                                res.key,
                                                DEFAULT_SUGGESTED_LEDGERS
                                            );
                                        }
                                    } else {
                                        println!("  Live Until:     {ttl} (ledger)");
                                    }
                                }
                                println!(
                                    "  Value:          {}",
                                    serde_json::to_string(&res.value)?
                                );
                            }
                        }
                        Err(e) => {
                            eprintln!("Error reading contract state: {e}");
                            process::exit(1);
                        }
                    }
                }
                StorageAction::StorageDiff { .. } => unreachable!(),
            }
        }
        Commands::Inspect {
            contract_id,
            format,
            interface,
            abi,
            abi_contract,
            net,
        } => {
            if abi.is_some() && abi_contract.is_some() {
                return Err("specify only one of --abi or --abi-contract".into());
            }
            let markdown = format.eq_ignore_ascii_case("markdown");
            let fmt = if markdown {
                OutputFormat::Pretty
            } else {
                parse_format_str(&format)
            };
            let network_config = match resolve_network_config(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            ) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
            };
            let network_key = deployment_network_key(&net, &network_config.passphrase);
            let resolved_contract = resolve_contract_ref(&contract_id, &network_key)?;
            let client = SorobanRpcClient::from_config(&network_config);

            // Load ABI spec if provided for storage decoding
            let contract_spec = if let Some(wasm_path) = abi.as_ref() {
                let wasm_bytes =
                    fs::read(wasm_path).map_err(|e| format!("Failed to read WASM: {}", e))?;
                Some(
                    parse_contract_spec(&wasm_bytes)
                        .map_err(|e| format!("Failed to parse ABI: {}", e))?,
                )
            } else if let Some(id) = abi_contract.as_ref() {
                let inspection = inspect_contract(&client, id)
                    .await
                    .map_err(|e| format!("Failed to inspect ABI contract {}: {}", id, e))?;
                let deployed = get_wasm_bytecode(&client, &inspection.wasm_hash)
                    .await
                    .map_err(|e| format!("Failed to fetch ABI contract {}: {}", id, e))?;
                Some(
                    parse_contract_spec(&deployed)
                        .map_err(|e| format!("Failed to parse ABI: {}", e))?,
                )
            } else {
                None
            };

            match inspect_contract(&client, &resolved_contract.contract_id).await {
                Ok(inspection) => {
                    if fmt == OutputFormat::Json {
                        let mut output = serde_json::to_value(&inspection)?;
                        if let Some(alias) = &resolved_contract.alias {
                            output["alias"] = serde_json::json!(alias);
                        }
                        if let Some(spec) = contract_spec.as_ref() {
                            output["abi_spec"] = serde_json::to_value(spec)?;
                        }
                        println!("{}", serde_json::to_string(&output)?);
                    } else {
                        if interface {
                            if let Some(spec) = contract_spec.as_ref() {
                                println!("{}", render_contract_interface(spec, markdown));
                                return Ok(());
                            }
                            return Err(
                                "--interface requires --abi or --abi-contract so the contract spec can be rendered"
                                    .into(),
                            );
                        }
                        println!("Contract Inspection");
                        println!(
                            "Contract ID: {}",
                            format_contract_display(
                                &inspection.contract_id,
                                resolved_contract.alias.as_deref()
                            )
                        );
                        println!("WASM Hash: {}", inspection.wasm_hash);
                        println!("Storage Keys: {}", inspection.storage_keys.len());

                        if let Some(spec) = contract_spec {
                            println!("\nABI Functions:");
                            for f in &spec.functions {
                                println!("  - {} ({})", f.name, f.doc);
                            }
                            println!("\nABI Events:");
                            for e in &spec.events {
                                println!("  - {}", e.name);
                            }
                            if !spec.custom_types.is_empty() {
                                println!("\nABI Custom Types:");
                                for t in &spec.custom_types {
                                    println!("  - {} ({})", t.name, t.kind);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Error inspecting contract: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Verify {
            contract,
            wasm,
            network,
            format,
            upgrade_safety,
            net,
        } => {
            let fmt = parse_format_str(&format);
            let target = match resolve_target_network(network.as_deref(), &net) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
            };
            let network_key = deployment_network_key(&net, &target.config.passphrase);
            let resolved_contract = resolve_contract_ref(&contract, &network_key)?;
            let client = target.client;
            let network = target.network_name;

            // On-chain upgrade-safety verification: compare the live deployed
            // contract's interface against a local candidate WASM.
            if upgrade_safety {
                match wasm.as_ref() {
                    None => {
                        eprintln!("Error: --upgrade-safety requires --wasm <candidate.wasm>");
                        process::exit(1);
                    }
                    Some(path) => {
                        let candidate_bytes = fs::read(path).unwrap_or_else(|e| {
                            eprintln!("Error reading WASM file {}: {}", path, e);
                            process::exit(1);
                        });
                        match run_upgrade_safety(
                            &client,
                            &resolved_contract.contract_id,
                            resolved_contract.alias.as_deref(),
                            &candidate_bytes,
                            &network,
                            fmt,
                        )
                        .await
                        {
                            Ok(()) => return Ok(()),
                            Err(e) => {
                                eprintln!("Error verifying upgrade safety: {}", e);
                                process::exit(1);
                            }
                        }
                    }
                }
            }

            // Read + hash the local WASM fully offline (no RPC).
            let local_bytes = match wasm.as_ref() {
                Some(path) => {
                    let bytes = fs::read(path).unwrap_or_else(|e| {
                        eprintln!("Error reading WASM file {}: {}", path, e);
                        process::exit(1);
                    });
                    Some(bytes)
                }
                None => None,
            };

            match verify_contract(
                &client,
                &resolved_contract.contract_id,
                local_bytes.as_deref(),
                &network,
            )
            .await
            {
                Ok(report) => {
                    if fmt == OutputFormat::Json {
                        let json_str = if let Some(alias) = &resolved_contract.alias {
                            let mut output = serde_json::to_value(&report).unwrap_or_else(|e| {
                                eprintln!("Error serializing report: {}", e);
                                process::exit(1);
                            });
                            output["alias"] = serde_json::json!(alias);
                            serde_json::to_string_pretty(&output)
                        } else {
                            serde_json::to_string_pretty(&report)
                        }
                        .unwrap_or_else(|e| {
                            eprintln!("Error serializing report: {}", e);
                            process::exit(1);
                        });
                        println!("{json_str}");
                    } else {
                        println!("Contract Verification Report");
                        println!("============================");
                        println!(
                            "Contract ID : {}",
                            format_contract_display(
                                &report.contract_id,
                                resolved_contract.alias.as_deref()
                            )
                        );
                        println!("Network     : {}", report.network);
                        println!("On-chain WASM: {}", report.on_chain_wasm_hash);
                        if let (Some(lh), Some(sz)) =
                            (&report.local_wasm_hash, &report.local_wasm_size_bytes)
                        {
                            println!("Local WASM   : {}   ({} bytes)", lh, sz);
                        }
                        let match_str = match report.matches {
                            Some(true) => "YES".to_string(),
                            Some(false) => "NO".to_string(),
                            None => "N/A (no local WASM provided)".to_string(),
                        };
                        println!("Match        : {}", match_str);
                        println!("Status       : {}", report.verification_status);
                        if !report.explanation.is_empty() {
                            println!();
                            println!("{}", report.explanation);
                        }
                    }
                    // Exit-code contract: a reported Mismatch is a failed
                    // verification and must fail a caller/CI step. `Verified`
                    // and `OnChainOnly` keep exiting 0; genuine RPC/IO errors
                    // keep exiting non-zero via the `Err` arm below. Mirrors
                    // `release-assurance`, which already fails on mismatch.
                    if report.matches == Some(false) {
                        eprintln!("Error: local WASM does NOT match the deployed contract code");
                        process::exit(1);
                    }
                }
                Err(e) => {
                    // Surface actionable messages per _PLAN.md §9.
                    if let Some(path) = wasm.as_ref() {
                        if e.contains("WASM parse error") {
                            eprintln!("Error: {} is not valid WASM", path);
                            process::exit(1);
                        }
                        if e.contains("Empty") {
                            eprintln!("Error: {} is empty", path);
                            process::exit(1);
                        }
                    }
                    eprintln!("Error verifying contract: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Health {
            contract,
            wasm,
            network,
            format,
            net,
        } => {
            let fmt = parse_format_str(&format);
            let target = match resolve_target_network(network.as_deref(), &net) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
            };
            let network_key = deployment_network_key(&net, &target.config.passphrase);
            let resolved_contract = resolve_contract_ref(&contract, &network_key)?;
            let client = target.client;
            let network = target.network_name;

            // Read + hash the local WASM fully offline (no RPC).
            let local_bytes = match wasm.as_ref() {
                Some(path) => {
                    let bytes = fs::read(path).unwrap_or_else(|e| {
                        eprintln!("Error reading WASM file {}: {}", path, e);
                        process::exit(1);
                    });
                    Some(bytes)
                }
                None => None,
            };

            match contract_health(
                &client,
                &resolved_contract.contract_id,
                local_bytes.as_deref(),
                &network,
            )
            .await
            {
                Ok(report) => {
                    if fmt == OutputFormat::Json {
                        let json_str = if let Some(alias) = &resolved_contract.alias {
                            let mut output = serde_json::to_value(&report).unwrap_or_else(|e| {
                                eprintln!("Error serializing report: {}", e);
                                process::exit(1);
                            });
                            output["alias"] = serde_json::json!(alias);
                            serde_json::to_string_pretty(&output)
                        } else {
                            serde_json::to_string_pretty(&report)
                        }
                        .unwrap_or_else(|e| {
                            eprintln!("Error serializing report: {}", e);
                            process::exit(1);
                        });
                        println!("{json_str}");
                    } else {
                        println!("Contract Health Report");
                        println!("=======================");
                        println!(
                            "Contract ID : {}",
                            format_contract_display(
                                &report.contract_id,
                                resolved_contract.alias.as_deref()
                            )
                        );
                        println!("Network     : {}", report.network);
                        println!("Health      : {}", report.health.to_uppercase());
                        if let Some(v) = report.verified {
                            let local_str = report.local_wasm_hash.as_deref().unwrap_or("");
                            println!(
                                "On-chain WASM : {} (verified against local: {})",
                                report.on_chain_wasm_hash,
                                if v { "YES" } else { "NO — MISMATCH" }
                            );
                            if !local_str.is_empty() {
                                println!("Local WASM   : {}", local_str);
                            }
                        } else {
                            println!("On-chain WASM : {}", report.on_chain_wasm_hash);
                        }
                        println!("Storage:");
                        println!("  Total Entries: {}", report.storage.total_entries);
                        println!("    Instance:    {}", report.storage.instance_entries);
                        println!("    Persistent: {}", report.storage.persistent_entries);
                        println!("    Temporary:   {}", report.storage.temporary_entries);
                        if report.storage.other_entries > 0 {
                            println!("    Other:      {}", report.storage.other_entries);
                        }
                        if let Some(ttl) = &report.storage.ttl {
                            println!("TTL:");
                            println!("  Min TTL:       {}", ttl.minimum_ttl);
                            println!("  Max TTL:       {}", ttl.maximum_ttl);
                            println!("  Average TTL:   {}", ttl.average_ttl);
                            println!("  Expiring Soon: {}", ttl.expiring_entries_count);
                            if let Some(cost) = ttl.estimated_rent_cost {
                                println!("  Est. Rent Cost: {} stroops", cost);
                            }
                        }
                        if !report.reasons.is_empty() {
                            println!();
                            println!("Verdict: {}", report.reasons.join(" "));
                        } else {
                            println!();
                            let verified_note = match report.verified {
                                Some(true) => "WASM verified, ",
                                Some(false) => "MISMATCH; ",
                                None => "No local WASM supplied; verification skipped. ",
                            };
                            println!(
                                "Verdict: Contract posture is healthy. {}no entries expiring soon.",
                                verified_note
                            );
                        }
                    }
                    // A `critical` verdict (mismatched deployed WASM, per
                    // `derive_verdict`) is a real failure and must be
                    // observable from the exit code alone, so CI and agents
                    // cannot read a green run over a mismatched artifact.
                    // `at_risk` keeps its existing non-blocking meaning, and
                    // `release-assurance` treats both the same way via
                    // `health_status()` (Fail vs Review).
                    if health_status(&report.health) == RaStatus::Fail {
                        process::exit(1);
                    }
                }
                Err(e) => {
                    // Surface actionable messages per _PLAN.md §11.
                    if let Some(path) = wasm.as_ref() {
                        if e.contains("WASM parse error") {
                            eprintln!("Error: {} is not valid WASM", path);
                            process::exit(1);
                        }
                        if e.contains("Empty") {
                            eprintln!("Error: {} is empty", path);
                            process::exit(1);
                        }
                    }
                    if e.contains("not found on") {
                        eprintln!("Error: contract {} not found on {}", contract, network);
                        process::exit(1);
                    }
                    eprintln!("Error fetching contract: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Tx { action, net } => match action {
            TxAction::Inspect { hash, format } => {
                let fmt = parse_format_str(&format);
                let client = resolve_rpc_client(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );

                match inspect_transaction(&client, &hash).await {
                    Ok(tx_info) => {
                        if fmt == OutputFormat::Json {
                            let json_str = serde_json::to_string(&tx_info)?;
                            println!("{}", json_str);
                        } else {
                            println!("Transaction:");
                            println!();
                            println!("Hash: {}", tx_info.hash);
                            println!("Status: {}", tx_info.status.as_deref().unwrap_or("Unknown"));
                            println!(
                                "Ledger: {}",
                                tx_info.ledger.map_or("N/A".to_string(), |v| v.to_string())
                            );
                            println!(
                                "Fee: {}",
                                tx_info
                                    .fee_charged
                                    .map_or("N/A".to_string(), |v| format!("{v} stroops"))
                            );
                            println!(
                                "Operations: {}",
                                tx_info
                                    .operation_count
                                    .map_or("N/A".to_string(), |v| v.to_string())
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("Error inspecting transaction: {}", e);
                        process::exit(1);
                    }
                }
            }
            TxAction::Wrap {
                envelope,
                fee_source,
                fee,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let env_data = match resolve_tx_input(&envelope) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let fee_source = match resolve_fee_source_public_key(&fee_source) {
                    Ok(public_key) => public_key,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let result = match sdkt_xdr::wrap_fee_bump(&sdkt_xdr::FeeBumpWrapParams {
                    envelope: env_data,
                    fee_source,
                    fee,
                }) {
                    Ok(result) => result,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                if fmt == OutputFormat::Json {
                    println!("{}", serde_json::to_string(&result)?);
                } else {
                    println!("Fee-bump envelope:");
                    println!("  Fee source:      {}", result.fee_source);
                    println!("  Inner fee: {} stroops", result.inner_fee);
                    println!("  Minimum fee: {} stroops", result.minimum_fee);
                    println!("  Fee-bump total: {} stroops", result.fee);
                    println!("  Envelope:        {}", result.envelope);
                }
            }
            TxAction::Validate {
                envelope,
                verify_signatures,
                signer,
                network,
                format,
            } => {
                let fmt = parse_format_str(&format);

                // Usage errors (exit 2) before any work: verification needs
                // at least one named signer, and every signer must parse as
                // a G... public key (an S... secret is rejected). A --signer
                // without --verify-signatures is also a usage error, so a
                // script cannot mistake a structural-only exit 0 for a
                // verified signer.
                if !verify_signatures && !signer.is_empty() {
                    eprintln!("Error: --signer requires --verify-signatures");
                    process::exit(2);
                }
                let mut distinct_signers: Vec<String> = Vec::new();
                if verify_signatures {
                    if signer.is_empty() {
                        eprintln!("Error: --verify-signatures requires at least one --signer");
                        process::exit(2);
                    }
                    for value in &signer {
                        if !distinct_signers.contains(value) {
                            distinct_signers.push(value.clone());
                        }
                    }
                }
                let mut signers: Vec<PublicKeySigner> = Vec::new();
                for value in &distinct_signers {
                    match PublicKeySigner::from_strkey(value) {
                        Ok(pk) => signers.push(pk),
                        Err(_) => {
                            eprintln!("Error: invalid --signer: expected a G... public key");
                            process::exit(2);
                        }
                    }
                }

                let env_data = match resolve_tx_input(&envelope) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };

                use sdkt_core::validation::validate_base64;
                let report = validate_base64(env_data.trim());

                // Signature verification runs only on a structurally valid
                // envelope; a failing structural report prints unchanged and
                // exits 1 with no signature section. The network is resolved
                // only here, so a stale --network-profile cannot block
                // structural-only validation.
                let verification: Option<(SignatureVerification, Network)> =
                    if verify_signatures && report.valid {
                        // Resolve the network (passphrase only; no RPC call
                        // is made). A missing profile still fails a requested
                        // signature check.
                        let network = match resolve_sign_network(
                            network.as_deref(),
                            net.network_profile.as_deref(),
                            net.network_passphrase.as_deref(),
                        ) {
                            Ok(n) => n,
                            Err(e) => {
                                // The structural report is complete at
                                // this point: print it in the requested
                                // format (no signature section) so a
                                // caller in JSON mode still gets output
                                // to parse, mirroring the verification
                                // error branch below.
                                eprintln!("Error: {}", e);
                                print_validation_report(&report, fmt);
                                process::exit(1);
                            }
                        };
                        match verify_signatures_for_envelope(
                            env_data.trim(),
                            &signers,
                            &distinct_signers,
                            &network,
                        ) {
                            Ok(v) => Some((v, network)),
                            Err(e) => {
                                // The envelope hash could not be computed: a
                                // structural error, no signature section.
                                eprintln!("Error: cannot verify signatures: {}", e);
                                print_validation_report(&report, fmt);
                                process::exit(1);
                            }
                        }
                    } else {
                        None
                    };

                if fmt == OutputFormat::Json {
                    let mut obj = serde_json::to_value(&report).unwrap();
                    if let (Some((v, network)), Some(map)) =
                        (verification.as_ref(), obj.as_object_mut())
                    {
                        map.insert(
                            "signatures".into(),
                            serde_json::to_value(&v.signers).unwrap(),
                        );
                        map.insert(
                            "unmatched".into(),
                            serde_json::to_value(&v.unmatched).unwrap(),
                        );
                        map.insert(
                            "network".into(),
                            serde_json::Value::String(network_display_name(network)),
                        );
                    }
                    println!("{}", serde_json::to_string(&obj).unwrap());
                } else {
                    print_validation_report(&report, fmt);
                    if let Some((v, network)) = &verification {
                        print_signature_verification(v, network);
                    }
                }

                let all_valid = verification
                    .as_ref()
                    .map(|(v, _)| v.signers.iter().all(|s| s.status == "VALID"))
                    .unwrap_or(true);
                if !report.valid || !all_valid {
                    process::exit(1);
                }
            }
            TxAction::Decode { envelope, format } => {
                let fmt = parse_format_str(&format);
                let env_data = match resolve_tx_input(&envelope) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let view = match sdkt_xdr::decode_envelope(&env_data) {
                    Ok(view) => view,
                    Err(e) => {
                        eprintln!("Error: invalid transaction envelope: {}", e);
                        process::exit(1);
                    }
                };
                if fmt == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&view)?);
                } else {
                    print_envelope_pretty(&view);
                }
            }
            TxAction::Simulate {
                envelope,
                format,
                abi,
                abi_contract,
                show_auths,
            } => {
                // `--abi` (local WASM) and `--abi-contract` (on-chain WASM) are
                // mutually exclusive sources for result decoding.
                if let Err(e) =
                    commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
                {
                    eprintln!("Error: {e}");
                    process::exit(1);
                }

                let fmt = parse_format_str(&format);
                let env_data = match resolve_tx_input(&envelope) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let client = resolve_rpc_client(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );

                match simulate_transaction(&client, env_data.trim()).await {
                    Ok(sim) => {
                        // A failed simulation reports its own error immediately.
                        // Resolving --abi / --abi-contract after a failure could
                        // mask the real simulation error with a secondary ABI
                        // lookup/fetch/parse error, so the failure path never
                        // consults the ABI sources.
                        if let Some(sim_err) = &sim.error {
                            if fmt == OutputFormat::Json {
                                let json_obj = serde_json::json!({
                                    "error": sim.error,
                                    "latestLedger": sim.latest_ledger,
                                    "minResourceFee": sim.min_resource_fee,
                                    "restorePreamble": sim.restore_preamble,
                                    "cost": sim.cost,
                                    "events": sim.events,
                                    "stateChanges": sim.state_changes,
                                    "results": sim.results,
                                });
                                println!("{}", serde_json::to_string(&json_obj)?);
                                process::exit(1);
                            } else {
                                println!("Simulation Result:");
                                println!("  Status: FAILED");
                                println!("  Error: {sim_err}");
                                process::exit(1);
                            }
                        } else {
                            // Load ABI spec from one of two sources: a local WASM
                            // file (`--abi`) or a deployed contract's on-chain WASM
                            // fetched via the path (`--abi-contract`).
                            let abi_spec = commands::abi::resolve_abi_spec(
                                abi.as_ref(),
                                abi_contract.as_ref(),
                                &client,
                            )
                            .await?;

                            // Decode primary result if ABI available
                            let decoded_result = abi_spec.as_ref().and_then(|spec| {
                                sim.results.first().and_then(|first_result| {
                                    sdkt_xdr::scval_from_base64(&first_result.xdr).map(|scval| {
                                        sdkt_xdr::abi_decode::decode_with_abi(spec, &scval, None)
                                    })
                                })
                            });

                            // Decode authorization entries if requested via --show-auths
                            let auth_summaries = if show_auths {
                                Some(match decode_sim_authorizations(&sim.results) {
                                    Ok(entries) => entries,
                                    Err(e) => {
                                        eprintln!("Error: {e}");
                                        process::exit(1);
                                    }
                                })
                            } else {
                                None
                            };

                            if fmt == OutputFormat::Json {
                                let mut json_obj = serde_json::json!({
                                    "error": sim.error,
                                    "latestLedger": sim.latest_ledger,
                                    "minResourceFee": sim.min_resource_fee,
                                    "restorePreamble": sim.restore_preamble,
                                    "cost": sim.cost,
                                    "events": sim.events,
                                    "stateChanges": sim.state_changes,
                                    "results": sim.results,
                                });

                                if let Some(decoded) = &decoded_result {
                                    json_obj["decodedResult"] = serde_json::json!({
                                        "raw": decoded.raw,
                                        "label": decoded.label,
                                        "matchedType": decoded.matched_type,
                                        "fields": decoded.fields,
                                    });
                                }

                                if let Some(auths) = &auth_summaries {
                                    json_obj["authorizations"] = serde_json::json!(auths);
                                }

                                println!("{}", serde_json::to_string(&json_obj)?);
                            } else {
                                println!("Simulation Result:");
                                println!("  Status: SUCCESS");
                                println!(
                                    "  Ledger: {}",
                                    sim.latest_ledger.as_deref().unwrap_or("N/A")
                                );
                                println!("  Min Resource Fee: {} stroops", sim.min_resource_fee);

                                if let Some(preamble) = &sim.restore_preamble {
                                    println!("  Restore Preamble Required:");
                                    println!(
                                        "    Min Resource Fee: {} stroops",
                                        preamble.min_resource_fee
                                    );
                                    println!(
                                        "    Transaction Data: ({} bytes)",
                                        preamble.transaction_data.len()
                                    );
                                }

                                if let Some(cost) = &sim.cost {
                                    println!("  Cost:");
                                    println!("    CPU Instructions: {}", cost.cpu_insns);
                                    println!("    Memory Bytes: {}", cost.mem_bytes);
                                }

                                // Show decoded result if ABI was provided
                                if let Some(decoded) = &decoded_result {
                                    println!("  Decoded Result: {}", decoded.label);
                                    if let Some(matched) = &decoded.matched_type {
                                        println!("    ABI Type: {matched}");
                                    }
                                    if let Some(fields) = &decoded.fields {
                                        if !fields.is_empty() {
                                            println!("    Fields:");
                                            for (k, v) in fields {
                                                println!("      {k}: {v}");
                                            }
                                        }
                                    }
                                }

                                if !sim.events.is_empty() {
                                    println!("  Events: {} emitted", sim.events.len());
                                }
                                if !sim.state_changes.is_empty() {
                                    println!(
                                        "  State Changes: {} entries modified",
                                        sim.state_changes.len()
                                    );
                                }
                                if !sim.results.is_empty() {
                                    println!("  Operations: {} results", sim.results.len());
                                }
                                if let Some(auths) = &auth_summaries {
                                    print!("{}", format_sim_authorizations_pretty(auths));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("Error simulating transaction: {e}");
                        process::exit(1);
                    }
                }
            }
            TxAction::Submit {
                envelope,
                wait,
                timeout,
                interval,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let env_data = match resolve_tx_input(&envelope) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let client = resolve_rpc_client_mutating(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );

                use sdkt_rpc::{submit_and_wait, TransactionStatus};

                let poll_cfg = sdkt_rpc::PollConfig {
                    timeout: Duration::from_secs(timeout),
                    interval: Duration::from_secs(interval),
                };

                match submit_and_wait(&client, env_data.trim(), wait, &poll_cfg).await {
                    Ok(res) => {
                        if fmt == OutputFormat::Json {
                            println!("{}", serde_json::to_string(&res)?);
                        } else {
                            println!("Submission Result:");
                            println!("  Hash:   {}", res.hash);
                            println!("  Status: {:?}", res.status);
                            if let Some(ledger) = &res.latest_ledger {
                                println!("  Ledger: {}", ledger);
                            }
                            if let Some(xdr) = &res.result_xdr {
                                println!("  Result XDR: {}", xdr);
                            }
                            if !res.events.is_empty() {
                                println!("  Events:");
                                for event in &res.events {
                                    println!("    {}", event);
                                }
                            }
                            if let Some(code) = &res.error_code {
                                println!("  Error:    {}", code);
                            }
                            if let Some(xdr) = &res.error_result_xdr {
                                println!("  Error Result XDR: {}", xdr);
                            }
                            if !res.diagnostic_events.is_empty() {
                                println!("  Diagnostics:");
                                for event in &res.diagnostic_events {
                                    println!("    {}", event);
                                }
                            }
                        }
                        // A settled on-chain failure must not look like a
                        // success to scripts: match `invoke`, which already
                        // exits 1 unless the status is SUCCESS (a no-wait
                        // PENDING submission still exits 0).
                        if res.status == TransactionStatus::Failed {
                            process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("Error submitting transaction: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            TxAction::Status {
                hash,
                wait,
                timeout,
                interval,
                format,
                abi,
                abi_contract,
            } => {
                // `--abi` (local WASM) and `--abi-contract` (on-chain WASM) are
                // mutually exclusive sources for result decoding. Conflicting
                // flags are a usage error (exit 2), distinct from a settled
                // FAILED transaction (exit 1).
                if let Err(e) =
                    commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
                {
                    eprintln!("Error: {e}");
                    process::exit(2);
                }

                // A malformed hash is a usage error (exit 2) and must fail
                // before any RPC call is made.
                if let Err(e) = validate_transaction_hash(&hash) {
                    eprintln!("Error: {e}");
                    process::exit(2);
                }

                // Validate the --wait poll pair before any network I/O, like
                // the other polling commands.
                if wait {
                    if let Err(msg) = validate_poll_pair(timeout, interval) {
                        eprintln!("Error: {msg}");
                        process::exit(2);
                    }
                }

                let fmt = parse_format_str(&format);
                let client = resolve_rpc_client(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );

                // Without --wait this is exactly one `getTransaction` lookup;
                // with --wait it polls until settlement via the existing
                // `poll_transaction` (same timeout/interval semantics as
                // `tx submit --wait`). The poll result already carries the
                // settling response's metadata, inclusion ledger, and
                // diagnostics — no follow-up lookup is issued, so a bounded
                // RPC history can never lose the settled result.
                let (
                    status,
                    result_xdr,
                    result_meta_xdr,
                    ledger,
                    latest_ledger,
                    error_code,
                    diagnostic_events,
                ) = if wait {
                    let poll_cfg = sdkt_rpc::PollConfig {
                        timeout: Duration::from_secs(timeout),
                        interval: Duration::from_secs(interval),
                    };
                    match sdkt_rpc::poll_transaction(&client, &hash, &poll_cfg).await {
                        Ok(res) => (
                            res.status,
                            res.result_xdr,
                            res.result_meta_xdr,
                            res.ledger,
                            res.latest_ledger,
                            res.error_code,
                            res.diagnostic_events,
                        ),
                        Err(e) => {
                            eprintln!("Error looking up transaction {hash}: {e}");
                            process::exit(2);
                        }
                    }
                } else {
                    match sdkt_rpc::get_transaction_status(&client, &hash).await {
                        Ok(res) => {
                            // A missing or unknown wire status is an
                            // unreadable response (exit 2), never a silent
                            // PENDING. An explicit PENDING still exits 0.
                            let Some(status) = res.wire_status() else {
                                eprintln!(
                                    "Error: unrecognized transaction status '{}' for transaction {hash}",
                                    res.status
                                );
                                process::exit(2);
                            };
                            // On Failed, diagnostics are the RPC's own
                            // diagnostic events (or the DiagnosticEvent
                            // entries in the metadata) — never ordinary
                            // contract events.
                            let diagnostics = if status == sdkt_rpc::TransactionStatus::Failed {
                                sdkt_rpc::response_diagnostic_events(&res)
                            } else {
                                Vec::new()
                            };
                            // On Failed, derive the failure code the same way
                            // the polling path does: prefer the RPC's own
                            // error string, otherwise decode it from the
                            // settled result XDR (e.g.
                            // `invoke_host_function_trapped`).
                            let error_code = if status == sdkt_rpc::TransactionStatus::Failed {
                                Some(sdkt_rpc::settled_error_code(&res))
                            } else {
                                res.error.and_then(|e| {
                                    let e = e.trim().to_string();
                                    if e.is_empty() {
                                        None
                                    } else {
                                        Some(e)
                                    }
                                })
                            };
                            (
                                status,
                                res.result_xdr,
                                res.result_meta_xdr,
                                res.ledger,
                                res.latest_ledger,
                                error_code,
                                diagnostics,
                            )
                        }
                        Err(e) => {
                            eprintln!("Error looking up transaction {hash}: {e}");
                            process::exit(2);
                        }
                    }
                };

                // Decode the settled result. A corrupt result_xdr is an error
                // naming the hash (exit 2), never a silent empty result.
                let decoded_result =
                    result_xdr
                        .as_ref()
                        .map(|xdr| match decode_tx_status_result(xdr, &hash) {
                            Ok(v) => v,
                            Err(e) => {
                                eprintln!("Error: {e}");
                                process::exit(2);
                            }
                        });
                let decoded_meta = result_meta_xdr.as_ref().map(|xdr| {
                    match decode_tx_status_result_meta(xdr, &hash) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("Error: {e}");
                            process::exit(2);
                        }
                    }
                });

                // ABI-aware decoding of the invoke return value reuses the
                // `tx simulate` path: resolve the spec, then decode the ScVal
                // carried by the settled result metadata (protocol 30 moved
                // the return value out of `TransactionResult` into the
                // Soroban transaction meta). Only a settled SUCCESS has a
                // return value to decode; like `tx simulate`, the failure
                // path never consults the ABI sources. The return value is
                // extracted first: when the transaction carries none, the
                // ABI sources are never loaded, so a missing `--abi` file
                // cannot fail an otherwise successful status report.
                let return_scval = if status == sdkt_rpc::TransactionStatus::Success {
                    result_meta_xdr.as_deref().and_then(invoke_return_scval)
                } else {
                    None
                };
                let decoded_return = match return_scval {
                    Some(scval) => {
                        match commands::abi::resolve_abi_spec(
                            abi.as_ref(),
                            abi_contract.as_ref(),
                            &client,
                        )
                        .await
                        {
                            Ok(Some(spec)) => {
                                Some(sdkt_xdr::abi_decode::decode_with_abi(&spec, &scval, None))
                            }
                            Ok(None) => None,
                            Err(e) => {
                                eprintln!("Error: {e}");
                                process::exit(1);
                            }
                        }
                    }
                    None => None,
                };

                let (label, exit_code) = tx_status_label_and_exit(status);

                if fmt == OutputFormat::Json {
                    let mut json_obj = serde_json::json!({
                        "hash": hash,
                        "status": label,
                    });
                    if let Some(result) = &decoded_result {
                        json_obj["result"] = result.clone();
                    }
                    if let Some(meta) = &decoded_meta {
                        json_obj["result_meta"] = meta.clone();
                    }
                    // The inclusion ledger is fixed; the RPC head keeps
                    // moving. Report them under separate keys, and omit the
                    // inclusion ledger for unsettled transactions.
                    if matches!(
                        status,
                        sdkt_rpc::TransactionStatus::Success | sdkt_rpc::TransactionStatus::Failed
                    ) {
                        if let Some(ledger) = &ledger {
                            json_obj["ledger"] = serde_json::json!(ledger);
                        }
                    }
                    if let Some(ledger) = &latest_ledger {
                        json_obj["latestLedger"] = serde_json::json!(ledger);
                    }
                    if let Some(code) = &error_code {
                        json_obj["error"] = serde_json::json!(code);
                    }
                    if !diagnostic_events.is_empty() {
                        json_obj["diagnosticEvents"] = serde_json::json!(diagnostic_events);
                    }
                    if let Some(decoded) = &decoded_return {
                        json_obj["decodedResult"] = serde_json::json!({
                            "raw": decoded.raw,
                            "label": decoded.label,
                            "matchedType": decoded.matched_type,
                            "fields": decoded.fields,
                        });
                    }
                    println!("{}", serde_json::to_string(&json_obj)?);
                } else {
                    println!("Status: {label}");
                    println!("Hash: {hash}");
                    if matches!(
                        status,
                        sdkt_rpc::TransactionStatus::Success | sdkt_rpc::TransactionStatus::Failed
                    ) {
                        if let Some(ledger) = &ledger {
                            println!("Ledger: {ledger}");
                        }
                    }
                    if let Some(ledger) = &latest_ledger {
                        println!("Latest Ledger: {ledger}");
                    }
                    if let Some(code) = &error_code {
                        println!("Error: {code}");
                    }
                    if let Some(result) = &decoded_result {
                        println!("Result:");
                        for line in serde_json::to_string_pretty(result)?.lines() {
                            println!("  {line}");
                        }
                    }
                    // Show the ABI-decoded invoke return value, same shape as
                    // `tx simulate`.
                    if let Some(decoded) = &decoded_return {
                        println!("Decoded Result: {}", decoded.label);
                        if let Some(matched) = &decoded.matched_type {
                            println!("  ABI Type: {matched}");
                        }
                        if let Some(fields) = &decoded.fields {
                            if !fields.is_empty() {
                                println!("  Fields:");
                                for (k, v) in fields {
                                    println!("    {k}: {v}");
                                }
                            }
                        }
                    }
                    if !diagnostic_events.is_empty() {
                        println!("Diagnostics:");
                        for event in &diagnostic_events {
                            println!("  {event}");
                        }
                    }
                }

                process::exit(exit_code);
            }
            TxAction::Build {
                source,
                sequence,
                fee,
                contract,
                function,
                arg,
                format,
                output,
                memo_text,
                memo_id,
            } => {
                let fmt = parse_format_str(&format);

                // `--memo-text` and `--memo-id` are mutually exclusive. Fail
                // deterministically before any network I/O (same pre-check style
                // as the `--abi` / `--abi-contract` flags elsewhere in this file).
                if memo_text.is_some() && memo_id.is_some() {
                    eprintln!("Error: specify only one of --memo-text or --memo-id");
                    process::exit(1);
                }
                let memo = match (memo_text.as_deref(), memo_id) {
                    (Some(text), _) => match sdkt_xdr::memo_text(text) {
                        Ok(memo) => Some(memo),
                        Err(e) => {
                            eprintln!("Error: {e}");
                            process::exit(1);
                        }
                    },
                    (None, Some(id)) => Some(sdkt_xdr::memo_id(id)),
                    (None, None) => None,
                };

                // If source doesn't start with 'G' and isn't 56 chars, try to load it as an identity
                let mut source_account = source.clone();
                if !source_account.starts_with('G') || source_account.len() != 56 {
                    use sdkt_storage::IdentityStore;
                    if let Ok(store) = IdentityStore::new() {
                        if let Ok(identity) = store.get(&source_account) {
                            source_account = identity.public_key;
                        }
                    }
                }

                let parsed_args = parse_typed_args(&arg, false)?;

                // A build only stays fully offline when the caller pinned the
                // sequence *and* named no network: resolving the sequence from
                // the account is itself an RPC round trip, so once that happens
                // there is a reachable network to price against too. `client`
                // is `Some` exactly when this build may talk to one.
                let client = if sequence.is_none()
                    || network_is_explicit(
                        &net.rpc_url,
                        &net.network_passphrase,
                        &net.network_profile,
                    ) {
                    Some(resolve_rpc_client(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    ))
                } else {
                    None
                };

                // Resolve the sequence: use the explicit `--sequence` override
                // verbatim, otherwise fetch the account's next sequence from the
                // network (same mechanism the deploy path already uses).
                let sequence = match (sequence, client.as_ref()) {
                    (Some(explicit), _) => explicit,
                    (None, Some(client)) => {
                        match get_next_sequence(client, &source_account).await {
                            Ok(seq) => seq,
                            Err(e) => {
                                eprintln!("Error resolving sequence for {source_account}: {e}");
                                process::exit(1);
                            }
                        }
                    }
                    // Unreachable: `client` is built whenever `sequence` is None.
                    (None, None) => unreachable!("sequence lookup requires an RPC client"),
                };

                let params = InvokeTransactionParams {
                    source_account,
                    sequence,
                    fee: fee.unwrap_or(sdkt_rpc::INCLUSION_FEE),
                    contract_id: contract.clone(),
                    function: function.clone(),
                    args: parsed_args,
                    memo,
                };

                // Fee precedence:
                //   1. an explicit --fee wins outright, online or not, and
                //      costs no extra round trip;
                //   2. otherwise, when this build already has a network to
                //      talk to, simulate and adopt the resource fee and
                //      footprint it reports, mirroring `invoke`;
                //   3. otherwise stay fully offline and warn, because the base
                //      inclusion fee alone will be rejected on submission.
                //
                // A simulation that cannot reach the network degrades to (3)
                // rather than failing the build.
                let built = match (fee, client.as_ref()) {
                    (None, Some(client)) => {
                        match sdkt_rpc::simulate_invoke(client, &params).await {
                            Ok(sim) => {
                                let priced = InvokeTransactionParams {
                                    fee: sim.total_fee,
                                    ..params.clone()
                                };
                                if fmt != OutputFormat::Json {
                                    eprintln!(
                                    "Fee from simulation: {} inclusion + {} resource = {} stroops",
                                    sdkt_rpc::INCLUSION_FEE,
                                    sim.min_resource_fee,
                                    sim.total_fee
                                );
                                }
                                sdkt_xdr::build_invoke_transaction_with_data(
                                    &priced,
                                    sim.soroban_data,
                                    sim.auth_entries,
                                )
                                .map_err(|e| e.to_string())
                            }
                            // The operator named a network but we could not
                            // reach it. Refusing here would turn a build that
                            // used to succeed offline into a failure, so fall
                            // back to the offline envelope and say plainly
                            // that it is not priced for submission.
                            Err(e) => {
                                eprintln!(
                                    "Warning: could not derive the fee from simulation \
                                     ({e}); falling back to the base inclusion fee ({} \
                                     stroops), which does not cover the Soroban resource \
                                     fee. Pass --fee to set it explicitly.",
                                    sdkt_rpc::INCLUSION_FEE
                                );
                                build_invoke_transaction(&params).map_err(|e| e.to_string())
                            }
                        }
                    }
                    // An explicit --fee, or nothing to simulate against: build
                    // offline and only warn when the fee was not chosen.
                    (explicit, _) => {
                        if explicit.is_none() {
                            eprintln!(
                                "Warning: fee is the base inclusion fee ({} stroops) only and \
                                 does not cover the Soroban resource fee. Re-run with \
                                 --network-profile or --rpc-url to derive it from simulation, \
                                 or pass --fee explicitly.",
                                sdkt_rpc::INCLUSION_FEE
                            );
                        }
                        build_invoke_transaction(&params).map_err(|e| e.to_string())
                    }
                };

                match built {
                    Ok(env) => {
                        if let Some(ref path) = output {
                            if let Err(e) = fs::write(path, &env) {
                                eprintln!("Error writing to file: {}", e);
                                process::exit(1);
                            }
                            if fmt != OutputFormat::Json {
                                println!("Transaction envelope written to {}", path);
                            }
                        }

                        if fmt == OutputFormat::Json {
                            println!(r#"{{"envelope": "{}"}}"#, env);
                        } else if output.is_none() {
                            println!("Transaction Envelope (Base64):");
                            println!("{}", env);
                        }
                    }
                    Err(e) => {
                        eprintln!("Error building transaction: {}", e);
                        process::exit(1);
                    }
                }
            }
            TxAction::Sign {
                input,
                output,
                identity,
                network,
                format,
            } => {
                let fmt = parse_format_str(&format);

                // --- Network resolution (strict; reject unknown labels / profiles) ---
                let network = match resolve_sign_network(
                    network.as_deref(),
                    net.network_profile.as_deref(),
                    net.network_passphrase.as_deref(),
                ) {
                    Ok(n) => n,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };

                // --- Input resolution (file or inline base64) ---
                let env_data = match resolve_tx_input(&input) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };

                // --- Identity resolution (keystore) ---
                if identity.trim().is_empty() {
                    eprintln!("Error: missing identity (use --identity <name>)");
                    process::exit(1);
                }
                use sdkt_storage::IdentityStore;
                let store = match IdentityStore::new() {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Error: cannot open identity store: {}", e);
                        process::exit(1);
                    }
                };
                // The flag defaults to the reserved "default" sentinel, which
                // resolves to the configured default identity; an explicit name
                // is looked up verbatim.
                let identity_obj = match store.resolve_signing_identity(&identity) {
                    Ok(obj) => obj,
                    Err(e) => {
                        if identity == sdkt_storage::DEFAULT_IDENTITY_NAME {
                            eprintln!("Error: {}", e);
                        } else {
                            eprintln!("Error: unknown identity '{}'", identity);
                        }
                        process::exit(1);
                    }
                };
                let signing_key = match store.load_signing_key(&identity_obj.name) {
                    Ok(k) => k,
                    Err(e) => {
                        eprintln!("Error: cannot load identity '{}': {}", identity_obj.name, e);
                        process::exit(1);
                    }
                };
                let signer = Ed25519Signer::from_seed(&signing_key.to_bytes());

                let opts = SigningOptions::with(network);
                match sign_transaction(env_data.trim(), &signer, &opts) {
                    Ok(signed) => {
                        if let Some(path) = &output {
                            if let Err(e) = fs::write(path, &signed) {
                                eprintln!("Error: cannot write output to '{}': {}", path, e);
                                process::exit(1);
                            }
                            if fmt != OutputFormat::Json {
                                println!("Signed transaction envelope written to {}", path);
                            }
                        }
                        if fmt == OutputFormat::Json {
                            println!(r#"{{"envelope": "{}"}}"#, signed);
                        } else if output.is_none() {
                            println!("Signed Transaction Envelope (Base64):");
                            println!("{}", signed);
                        }
                    }
                    Err(e) => {
                        let msg = match e {
                            SigningError::Base64(_) => "invalid base64 input".to_string(),
                            SigningError::Xdr(_) => {
                                "invalid envelope: does not parse as a transaction envelope"
                                    .to_string()
                            }
                            SigningError::EmptyEnvelope => {
                                "invalid envelope: input is empty".to_string()
                            }
                            SigningError::InvalidKeyLength(_)
                            | SigningError::InvalidSecretKey(_)
                            | SigningError::InvalidPublicKey(_)
                            | SigningError::Sign(_) => "internal signing error".to_string(),
                        };
                        eprintln!("Error signing transaction: {}", msg);
                        process::exit(1);
                    }
                }
            }
        },
        Commands::Events {
            contract_id,
            format,
            start_ledger,
            end_ledger,
            abi,
            abi_contract,
            topic,
            limit,
            cursor,
            all_pages,
            net,
        } => {
            let fmt = parse_format_str(&format);
            let client = resolve_rpc_client(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            );

            // Reject inverted ranges before making RPC calls
            if let (Some(start), Some(end)) = (start_ledger, end_ledger) {
                if start > end {
                    eprintln!(
                        "Error: start ledger ({start}) cannot be greater than end ledger ({end})"
                    );
                    process::exit(1);
                }
            }

            // Encode `--topic` before any RPC call so an invalid symbol fails fast.
            let topic_filters = match topic.as_deref() {
                Some(symbol) => match sdkt_xdr::symbol_topic_base64(symbol) {
                    Ok(b64) => Some(vec![first_topic_filter(b64)]),
                    Err(e) => {
                        eprintln!("Error: --topic: {e}");
                        process::exit(1);
                    }
                },
                None => None,
            };

            // Validate the pagination flags before resolving the ABI: a
            // rejected combination must fail fast without waiting on the
            // ABI fetch (notably `--abi-contract`, which hits the network)
            // and without issuing any RPC request. A cursor positions the
            // query on its own, so it cannot be combined with
            // `--start-ledger`; an `--end-ledger` is allowed alongside a
            // cursor as a client-side-only bound (it is never sent on the
            // wire). A page size / page cap of 0 is rejected the same way.
            if cursor.is_some() && start_ledger.is_some() {
                eprintln!(
                    "Error: --cursor cannot be combined with --start-ledger: \
                     resume with the cursor alone (a request carrying a cursor must omit \
                     --start-ledger; an --end-ledger bound may still be given, it is \
                     enforced client-side)"
                );
                process::exit(1);
            }
            if let Some(0) = limit {
                eprintln!("Error: --limit must be at least 1");
                process::exit(1);
            }
            if let Some(0) = all_pages {
                eprintln!("Error: --all-pages must be at least 1");
                process::exit(1);
            }

            // Resolve the ABI ContractSpec from one of two sources (mutually
            // exclusive): a local WASM file (`--abi`) or a deployed contract's
            // on-chain WASM fetched via the path (`--abi-contract`).
            if let Err(e) =
                commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
            {
                eprintln!("Error: {e}");
                process::exit(1);
            }

            let contract_spec: Option<sdkt_wasm::ContractSpec> =
                commands::abi::resolve_abi_spec(abi.as_ref(), abi_contract.as_ref(), &client)
                    .await?;

            if let (Some(spec), Some(symbol)) = (contract_spec.as_ref(), topic.as_deref()) {
                if let Some(warning) = unknown_event_topic_warning(spec, symbol) {
                    eprintln!("{warning}");
                }
            }

            // Rebuild the invocation for the resume notices below: the
            // same network, topic, limit, ABI and output options as this
            // run, plus the new cursor. The start ledger is deliberately
            // omitted — a cursor-only request resumes from the token — but
            // the end ledger is carried: it is a client-side-only bound
            // that keeps a resumed bounded query inside its original end.
            // Every value is shell-quoted so the notice is safe to paste
            // back into a shell.
            let mut resume_url_note = "";
            let mut resume_cmd = format!("sdkt events {}", shell_quote(&contract_id));
            if let Some(profile) = &net.network_profile {
                resume_cmd.push_str(&format!(" --network-profile {}", shell_quote(profile)));
            }
            if let Some(url) = &net.rpc_url {
                // A credential-bearing --rpc-url (an API token in the
                // query string, or userinfo) must never be printed: the
                // resume notice goes to stderr in JSON mode and stdout
                // in pretty mode, so the token would land in logs.
                // Omit it and tell the user to add it back (or use
                // --network-profile) instead.
                if rpc_url_may_contain_credentials(url) {
                    resume_url_note = " Note: --rpc-url was omitted from the resume command because it may contain credentials; add it back when resuming, or use --network-profile.";
                } else {
                    resume_cmd.push_str(&format!(" --rpc-url {}", shell_quote(url)));
                }
            }
            if let Some(passphrase) = &net.network_passphrase {
                resume_cmd.push_str(&format!(
                    " --network-passphrase {}",
                    shell_quote(passphrase)
                ));
            }
            if let Some(symbol) = &topic {
                resume_cmd.push_str(&format!(" --topic {}", shell_quote(symbol)));
            }
            if let Some(n) = limit {
                resume_cmd.push_str(&format!(" --limit {n}"));
            }
            if let Some(end) = end_ledger {
                resume_cmd.push_str(&format!(" --end-ledger {end}"));
            }
            if let Some(path) = &abi {
                resume_cmd.push_str(&format!(" --abi {}", shell_quote(path)));
            }
            if let Some(id) = &abi_contract {
                resume_cmd.push_str(&format!(" --abi-contract {}", shell_quote(id)));
            }
            if format != "pretty" {
                resume_cmd.push_str(&format!(" --format {}", shell_quote(&format)));
            }

            // Fetch the events, then render them below. The default path
            // fetches exactly one page (the historical behaviour) and
            // reports the continuation cursor as a page-boundary notice;
            // --all-pages follows the cursor up to its explicit cap.
            let (events, page_notice) = if let Some(max_pages) = all_pages {
                match get_contract_events_paginated(
                    &client,
                    &contract_id,
                    start_ledger,
                    end_ledger,
                    topic_filters,
                    PaginationOptions {
                        cursor: cursor.clone(),
                        limit,
                        max_pages,
                    },
                )
                .await
                {
                    Ok(paged) => {
                        let notice = paged.next_cursor.as_ref().map(|next_cursor| {
                            if paged.pages_fetched >= max_pages {
                                format!(
                                    "Stopped after {} page(s): the page cap was reached. Resume with: {} --cursor {} --all-pages {}{}",
                                    paged.pages_fetched, resume_cmd, shell_quote(next_cursor), max_pages, resume_url_note
                                )
                            } else {
                                format!(
                                    "Stopped after {} page(s): the latest ledger was passed. Resume with: {} --cursor {}{}",
                                    paged.pages_fetched, resume_cmd, shell_quote(next_cursor), resume_url_note
                                )
                            }
                        });
                        (paged.events, notice)
                    }
                    Err(e) => {
                        eprintln!("Error fetching events: {e}");
                        process::exit(1);
                    }
                }
            } else {
                let pagination = if cursor.is_some() || limit.is_some() {
                    Some(GetEventsPagination {
                        cursor: cursor.clone(),
                        limit,
                    })
                } else {
                    None
                };
                match get_contract_events_page(
                    &client,
                    &contract_id,
                    start_ledger,
                    end_ledger,
                    topic_filters,
                    pagination,
                )
                .await
                {
                    Ok(paged) => {
                        // A returned cursor on its own does not prove more
                        // events exist: the RPC may return a cursor for a
                        // page that reached the scan tip without filling
                        // up. Only an explicit limit that was reached
                        // proves the page stopped at the requested size —
                        // and even then the next page may hold no further
                        // match, so the notice reports the limit without
                        // promising more events. Without an explicit limit
                        // there is no known page size to compare against
                        // (the RPC applies its own default cap), so the
                        // cursor is only a scan checkpoint.
                        let notice = paged.next_cursor.as_ref().map(|next_cursor| {
                            match limit.filter(|n| paged.events.len() == *n as usize) {
                                Some(n) => format!(
                                    "Page limit of {n} reached. Continue with: {} --cursor {}{}",
                                    resume_cmd,
                                    shell_quote(next_cursor),
                                    resume_url_note
                                ),
                                None => format!(
                                    "Scan checkpoint reached (page not full; more events may or may not exist). Continue with: {} --cursor {}{}",
                                    resume_cmd,
                                    shell_quote(next_cursor),
                                    resume_url_note
                                ),
                            }
                        });
                        (paged.events, notice)
                    }
                    Err(e) => {
                        eprintln!("Error fetching events: {e}");
                        process::exit(1);
                    }
                }
            };

            if let Some(spec) = contract_spec {
                // ABI-aware decoding: topics[0] is the event symbol,
                // remaining topics + the data value carry the payload.
                if fmt == OutputFormat::Json {
                    let decoded_events: Vec<serde_json::Value> = events
                        .iter()
                        .map(|ev| {
                            let topic_scvals: Vec<stellar_xdr::ScVal> = ev
                                .topics
                                .iter()
                                .filter_map(|t| sdkt_xdr::scval_from_base64(t))
                                .collect();
                            let data_scvals: Vec<stellar_xdr::ScVal> = ev
                                .value
                                .as_deref()
                                .and_then(sdkt_xdr::scval_from_base64)
                                .into_iter()
                                .collect();
                            let decoded = decode_event_topics(&spec, &topic_scvals, &data_scvals);
                            // Serialize the event itself so this path reports
                            // exactly the fields the raw JSON path does
                            // (including id/tx_hash when the RPC sent them),
                            // then attach the ABI decoding alongside.
                            let mut event_json =
                                serde_json::to_value(ev).unwrap_or_else(|_| serde_json::json!({}));
                            if let Some(obj) = event_json.as_object_mut() {
                                obj.insert(
                                    "decoded".to_string(),
                                    serde_json::json!(decoded
                                        .iter()
                                        .map(|d| serde_json::json!({
                                            "raw": d.raw,
                                            "label": d.label,
                                            "matched_type": d.matched_type,
                                            "fields": d.fields
                                        }))
                                        .collect::<Vec<_>>()),
                                );
                            }
                            event_json
                        })
                        .collect();
                    let json_str = serde_json::to_string(&decoded_events)?;
                    println!("{}", json_str);
                } else {
                    println!("Contract Events (ABI-decoded):");
                    if events.is_empty() {
                        println!("No events found.");
                    } else {
                        for (i, ev) in events.iter().enumerate() {
                            println!("\nEvent #{}", i + 1);
                            println!(
                                "Ledger: {}",
                                ev.ledger.map_or("Unknown".to_string(), |v| v.to_string())
                            );
                            println!("Topics: {:?}", ev.topics);
                            println!("Value: {}", ev.value.as_deref().unwrap_or("N/A"));

                            // Decode with ABI using the real topics/value
                            let topic_scvals: Vec<stellar_xdr::ScVal> = ev
                                .topics
                                .iter()
                                .filter_map(|t| sdkt_xdr::scval_from_base64(t))
                                .collect();
                            let data_scvals: Vec<stellar_xdr::ScVal> = ev
                                .value
                                .as_deref()
                                .and_then(sdkt_xdr::scval_from_base64)
                                .into_iter()
                                .collect();
                            let decoded = decode_event_topics(&spec, &topic_scvals, &data_scvals);
                            for d in decoded {
                                println!("  Decoded: {}", d.label);
                                if let Some(fields) = d.fields {
                                    for (k, v) in fields {
                                        println!("    {}: {}", k, v);
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Original raw output
                if fmt == OutputFormat::Json {
                    let json_str = serde_json::to_string(&events)?;
                    println!("{}", json_str);
                } else {
                    println!("Contract Events:");
                    if events.is_empty() {
                        println!("No events found.");
                    } else {
                        for (i, ev) in events.iter().enumerate() {
                            println!("\nEvent #{}", i + 1);
                            println!(
                                "Ledger: {}",
                                ev.ledger.map_or("Unknown".to_string(), |v| v.to_string())
                            );
                            println!("Topics: {:?}", ev.topics);
                            println!("Value: {}", ev.value.as_deref().unwrap_or("N/A"));
                        }
                    }
                }
            }
            // The page-boundary notice goes to stderr for JSON output
            // so stdout stays parseable, and to stdout otherwise.
            if let Some(notice) = page_notice {
                if fmt == OutputFormat::Json {
                    eprintln!("{notice}");
                } else {
                    println!("{notice}");
                }
            }
        }
        Commands::Account {
            address,
            format,
            action,
            net,
        } => {
            if let Some(AccountAction::Transactions {
                address: tx_address,
                start_ledger,
                limit,
                cursor,
                max_matches,
                max_pages,
                format: tx_format,
                net: tx_net,
            }) = action
            {
                run_account_transactions(
                    tx_address,
                    start_ledger,
                    limit,
                    cursor,
                    max_matches,
                    max_pages,
                    tx_format,
                    tx_net,
                )
                .await;
                return Ok(());
            }
            let Some(address) = address else {
                eprintln!(
                    "Missing account address. Usage: sdkt account <ADDRESS> or sdkt account transactions <ADDRESS>"
                );
                process::exit(2);
            };
            let fmt = parse_format_str(&format);
            let client = resolve_rpc_client(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            );

            match inspect_account(&client, &address).await {
                Ok(account) => {
                    if fmt == OutputFormat::Json {
                        let json_str = serde_json::to_string(&account)?;
                        println!("{}", json_str);
                    } else {
                        println!("Account:");
                        println!();
                        println!("Address: {}", account.address);
                        println!(
                            "Sequence: {}",
                            account.sequence.as_deref().unwrap_or("Unknown")
                        );
                        println!("\nBalances:");
                        if account.balances.is_empty() {
                            println!("  (none)");
                        } else {
                            for b in account.balances {
                                if let (Some(code), Some(issuer)) = (&b.asset_code, &b.asset_issuer)
                                {
                                    println!("  Asset: {}:{} ({})", code, issuer, b.asset_type);
                                } else if let Some(code) = &b.asset_code {
                                    println!("  Asset: {} ({})", code, b.asset_type);
                                } else {
                                    println!("  Asset: {}", b.asset_type);
                                }
                                println!("  Balance: {}", b.balance);
                            }
                        }
                        println!("\nSigners:");
                        if account.signers.is_empty() {
                            println!("  (none)");
                        } else {
                            for s in account.signers {
                                println!("  Type: {}", s.key_type);
                                println!("  Key: {}", s.key);
                                println!(
                                    "  Weight: {}",
                                    s.weight.map_or("Unknown".to_string(), |w| w.to_string())
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Error inspecting account: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Fee { action, net } => match action {
            FeeAction::Estimate {
                network,
                base_fees,
                rpc,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let network_kind = match network.parse::<NetworkKind>() {
                    Ok(nk) => nk,
                    Err(e) => {
                        eprintln!("Invalid network: {}", e);
                        std::process::exit(1);
                    }
                };
                let fee_config = FeeConfig {
                    network: network_kind,
                    multiplier_override: None,
                };

                let mut fee_stats = None;
                let (stroops, xlm) = if rpc {
                    let client = resolve_rpc_client(
                        net.rpc_url.clone(),
                        net.network_passphrase.clone(),
                        net.network_profile.clone(),
                    );
                    match estimate_dynamic_fee_with_stats(&client, fee_config).await {
                        Ok((stroops, xlm, stats)) => {
                            fee_stats = Some(stats);
                            (stroops, xlm)
                        }
                        Err(e) => {
                            eprintln!("Error fetching RPC fee stats: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    let base_fees_str = match base_fees {
                        Some(bf) => bf,
                        None => {
                            eprintln!("--base-fees is required when not using --rpc");
                            std::process::exit(1);
                        }
                    };
                    let samples: Result<Vec<LedgerFeeSample>, _> = base_fees_str
                        .split(',')
                        .map(|s| {
                            s.trim()
                                .parse::<u32>()
                                .map(|base_fee| LedgerFeeSample { base_fee })
                        })
                        .collect();
                    let samples = match samples {
                        Ok(s) => s,
                        Err(_) => {
                            eprintln!("Invalid base_fees. Must be comma-separated integers.");
                            std::process::exit(1);
                        }
                    };
                    let estimator = FeeEstimator::new(fee_config);
                    match estimator.estimate(&samples) {
                        Ok(result) => result,
                        Err(e) => {
                            eprintln!("Error estimating fee: {}", e);
                            std::process::exit(1);
                        }
                    }
                };

                if fmt == OutputFormat::Json {
                    match &fee_stats {
                        Some(stats) => {
                            let sample = |d: &sdkt_rpc::FeeDistribution| {
                                serde_json::json!({
                                    "transactionCount": d.transaction_count,
                                    "ledgerCount": d.ledger_count,
                                })
                            };
                            println!(
                                "{}",
                                serde_json::json!({
                                    "stroops": stroops,
                                    "xlm": xlm,
                                    "sampleSize": {
                                        "sorobanInclusionFee": sample(&stats.soroban_inclusion_fee),
                                        "inclusionFee": sample(&stats.inclusion_fee),
                                    },
                                })
                            );
                        }
                        None => {
                            println!("{{\"stroops\":{},\"xlm\":\"{}\"}}", stroops, xlm);
                        }
                    }
                } else {
                    println!("Fee Estimate ({}):", network_kind);
                    if rpc {
                        println!("Source: RPC");
                    }
                    println!("Stroops: {}", stroops);
                    println!("XLM: {}", xlm);
                    if let Some(stats) = &fee_stats {
                        for (name, d) in [
                            ("sorobanInclusionFee", &stats.soroban_inclusion_fee),
                            ("inclusionFee", &stats.inclusion_fee),
                        ] {
                            if d.transaction_count.is_some() || d.ledger_count.is_some() {
                                let tx = d.transaction_count.as_deref().unwrap_or("unknown");
                                let ledgers = d
                                    .ledger_count
                                    .map(|n| n.to_string())
                                    .unwrap_or_else(|| "unknown".to_string());
                                println!(
                                    "Sample size ({name}): {tx} transactions over {ledgers} ledgers"
                                );
                            }
                        }
                    }
                }
            }
        },
        Commands::Diff {
            old_wasm,
            new_wasm,
            old_contract,
            new_contract,
            format,
            upgrade_safety,
            max_growth_pct,
            max_size_bytes,
            network,
            net,
        } => {
            let fmt = parse_format_str(&format);
            let json_mode = fmt == OutputFormat::Json;
            // Size policy is evaluated only in diff output mode: mixing it
            // into --upgrade-safety would conflate size budget with ABI
            // compatibility, so the combination is rejected explicitly.
            if upgrade_safety && (max_size_bytes.is_some() || max_growth_pct.is_some()) {
                fail_cli(
                    "size policy cannot be combined with --upgrade-safety",
                    json_mode,
                );
            }
            if let Err(e) = validate_size_threshold_bytes(max_size_bytes, "--max-size-bytes") {
                fail_cli(e, json_mode);
            }
            if let Err(e) = validate_size_threshold_pct(max_growth_pct, "--max-growth-pct") {
                fail_cli(e, json_mode);
            }
            // Each side needs exactly one source. Clap already rejects both
            // sources on the same side (--old-contract vs --old-wasm); a side
            // with neither is a usage error (exit 2).
            if old_wasm.is_none() && old_contract.is_none() {
                eprintln!(
                    "Error: the old side needs a source: pass --old-wasm <WASM> or --old-contract <CONTRACT_ID>"
                );
                process::exit(2);
            }
            if new_wasm.is_none() && new_contract.is_none() {
                eprintln!(
                    "Error: the new side needs a source: pass --new-wasm <WASM> or --new-contract <CONTRACT_ID>"
                );
                process::exit(2);
            }
            // Contract-ID sides need an explicitly selected network. The
            // fetch must not silently fall back to the built-in testnet
            // default: a `.sdkt.toml` default does not count — the operator
            // must name the network on the command line. A blank --network
            // value is not a selection either: it would satisfy the
            // presence check and then resolve to the default network.
            let needs_network = old_contract.is_some() || new_contract.is_some();
            if needs_network {
                if let Some(name) = network.as_deref() {
                    if name.trim().is_empty() {
                        eprintln!(
                            "Error: --network must not be blank for --old-contract/--new-contract"
                        );
                        process::exit(2);
                    }
                }
            }
            if needs_network
                && network.is_none()
                && net.rpc_url.is_none()
                && net.network_profile.is_none()
            {
                eprintln!(
                    "Error: --old-contract/--new-contract require a network: pass --network testnet|mainnet|futurenet, --rpc-url <URL>, or --network-profile <NAME>"
                );
                process::exit(2);
            }
            // Resolve the RPC client lazily: the pure two-file path stays
            // fully offline, so an unconfigured network must not fail it.
            let (client, network_name) = if needs_network {
                match resolve_target_network(network.as_deref(), &net) {
                    Ok(t) => (Some(t.client), t.network_name),
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                }
            } else {
                (None, String::new())
            };
            let client = client.as_ref();
            // Resolve each side to raw bytes. Contract-ID sides reuse the
            // `inspect_contract` → `get_wasm_bytecode` composition from
            // `verify --upgrade-safety`; file sides read offline as before.
            // The bytes then flow through the existing `diff_wasm` path
            // unchanged.
            let (old_bytes, old_source) = match (&old_wasm, &old_contract) {
                (Some(path), None) => (
                    fs::read(path).unwrap_or_else(|e| {
                        fail_cli(
                            format!("Failed to read OLD WASM '{}': {}", path, e),
                            json_mode,
                        )
                    }),
                    sdkt_wasm::WasmSource::File { path: path.clone() },
                ),
                (None, Some(cid)) => {
                    let (bytes, _) = fetch_deployed_contract_wasm(
                        client.expect("client resolved when a contract side is present"),
                        cid,
                        &network_name,
                    )
                    .await
                    .unwrap_or_else(|e| fail_cli(e, json_mode));
                    (
                        bytes,
                        sdkt_wasm::WasmSource::Contract {
                            contract_id: cid.clone(),
                        },
                    )
                }
                _ => unreachable!("each side validated to have exactly one source"),
            };
            let (new_bytes, new_source) = match (&new_wasm, &new_contract) {
                (Some(path), None) => (
                    fs::read(path).unwrap_or_else(|e| {
                        fail_cli(
                            format!("Failed to read NEW WASM '{}': {}", path, e),
                            json_mode,
                        )
                    }),
                    sdkt_wasm::WasmSource::File { path: path.clone() },
                ),
                (None, Some(cid)) => {
                    let (bytes, _) = fetch_deployed_contract_wasm(
                        client.expect("client resolved when a contract side is present"),
                        cid,
                        &network_name,
                    )
                    .await
                    .unwrap_or_else(|e| fail_cli(e, json_mode));
                    (
                        bytes,
                        sdkt_wasm::WasmSource::Contract {
                            contract_id: cid.clone(),
                        },
                    )
                }
                _ => unreachable!("each side validated to have exactly one source"),
            };

            match sdkt_wasm::diff_wasm(&old_bytes, &new_bytes) {
                Ok(mut report) => {
                    // Record where each side came from, but only when a
                    // contract-ID side is involved: the pure two-file JSON
                    // keeps its exact previous shape (both fields omitted).
                    if needs_network {
                        report.old_source = Some(old_source);
                        report.new_source = Some(new_source);
                    }
                    if upgrade_safety {
                        // Upgrade-safety verdict mode: reuse the diff, classify.
                        let verdict = sdkt_wasm::UpgradeVerdict::from_diff(&report);
                        if fmt == OutputFormat::Json {
                            if needs_network {
                                // Keep the contract sources in this JSON
                                // mode too, exactly as in diff JSON mode, so
                                // a script can tell which deployed contracts
                                // were compared. Two-file verdict output is
                                // unchanged.
                                let mut value = serde_json::to_value(&verdict)?;
                                value["old_source"] = serde_json::to_value(&report.old_source)?;
                                value["new_source"] = serde_json::to_value(&report.new_source)?;
                                println!("{value}");
                            } else {
                                println!("{}", serde_json::to_string(&verdict)?);
                            }
                        } else {
                            print_upgrade_verdict(&verdict);
                        }
                        return Ok(());
                    }
                    if fmt == OutputFormat::Json {
                        println!("{}", serde_json::to_string(&report)?);
                    } else {
                        println!("Contract WASM Diff");
                        println!(
                            "  OLD: {} ({} bytes)",
                            report.old.hash, report.old.size_bytes
                        );
                        println!(
                            "  NEW: {} ({} bytes)",
                            report.new.hash, report.new.size_bytes
                        );
                        println!();
                        if report.is_identical() {
                            println!("No ABI differences detected.");
                        } else {
                            if !report.added_functions.is_empty() {
                                println!("Added functions ({}):", report.added_functions.len());
                                for f in &report.added_functions {
                                    println!("  + {} ({})", f.name, sig_string(f));
                                }
                            }
                            if !report.removed_functions.is_empty() {
                                println!("Removed functions ({}):", report.removed_functions.len());
                                for f in &report.removed_functions {
                                    println!("  - {} ({})", f.name, sig_string(f));
                                }
                            }
                            if !report.changed_functions.is_empty() {
                                println!(
                                    "Changed signatures ({}):",
                                    report.changed_functions.len()
                                );
                                for c in &report.changed_functions {
                                    println!("  ~ {} :", c.name);
                                    println!("      old: {}", sig_string(&c.old));
                                    println!("      new: {}", sig_string(&c.new));
                                }
                            }
                            if !report.added_events.is_empty() {
                                println!("Added events ({}):", report.added_events.len());
                                for e in &report.added_events {
                                    println!("  + {}", e);
                                }
                            }
                            if !report.removed_events.is_empty() {
                                println!("Removed events ({}):", report.removed_events.len());
                                for e in &report.removed_events {
                                    println!("  - {}", e);
                                }
                            }
                            if !report.changed_events.is_empty() {
                                println!("Changed events ({}):", report.changed_events.len());
                                for c in &report.changed_events {
                                    println!("  ~ {} :", c.name);
                                    println!("      old: {}", sdkt_wasm::event_sig(&c.old));
                                    println!("      new: {}", sdkt_wasm::event_sig(&c.new));
                                }
                            }
                            if !report.added_types.is_empty() {
                                println!("Added types ({}):", report.added_types.len());
                                for t in &report.added_types {
                                    println!("  + {}", t);
                                }
                            }
                            if !report.removed_types.is_empty() {
                                println!("Removed types ({}):", report.removed_types.len());
                                for t in &report.removed_types {
                                    println!("  - {}", t);
                                }
                            }
                            if !report.changed_types.is_empty() {
                                println!("Changed types ({}):", report.changed_types.len());
                                for c in &report.changed_types {
                                    println!("  ~ {} :", c.name);
                                    println!("      old: {}", sdkt_wasm::type_sig(&c.old));
                                    println!("      new: {}", sdkt_wasm::type_sig(&c.new));
                                }
                            }
                        }
                        println!();
                        println!("Total changes: {}", report.total_changes());
                    }
                    // Size policy (opt-in): evaluated only after the report is
                    // emitted so JSON consumers keep a clean document; violations
                    // go to stderr and block the run (exit 1). ABI compatibility
                    // is unaffected — the report itself is still produced.
                    let violations =
                        evaluate_size_policy_for_diff(&report, max_size_bytes, max_growth_pct);
                    if !violations.is_empty() {
                        fail_cli(
                            format!("size policy violation: {}", violations.join("; ")),
                            json_mode,
                        );
                    }
                }
                Err(e) => {
                    fail_cli(format!("Error diffing WASM: {}", e), json_mode);
                }
            }
        }
        Commands::Audit {
            paths,
            format,
            list_rules,
            explain,
            disable,
            rules,
            no_plugins,
            abi,
            abi_contract,
            fail_on,
            save_baseline,
            baseline,
            net,
        } => {
            // Validate --fail-on before any analysis runs so an invalid level
            // is a usage error (exit 2), not a silent fallback (issue #298).
            let fail_on_level: Option<sdkt_audit::Severity> = match fail_on.as_deref() {
                None => None,
                Some(raw) => match raw.to_lowercase().as_str() {
                    "critical" => Some(sdkt_audit::Severity::Critical),
                    "warning" => Some(sdkt_audit::Severity::Warning),
                    "info" => Some(sdkt_audit::Severity::Info),
                    other => {
                        eprintln!(
                            "Error: invalid --fail-on value '{other}'. \
                             Use 'critical', 'warning', or 'info'."
                        );
                        process::exit(2);
                    }
                },
            };

            // Audit supports three output formats: pretty, json, sarif.
            // We parse the format here rather than through the shared
            // `parse_format_str` helper so we can extend it without changing
            // the shared OutputFormat enum used by other commands.
            #[derive(PartialEq)]
            enum AuditFormat {
                Pretty,
                Json,
                Sarif,
            }
            let audit_fmt = match format.to_lowercase().as_str() {
                "pretty" => AuditFormat::Pretty,
                "json" => AuditFormat::Json,
                "sarif" => AuditFormat::Sarif,
                other => {
                    eprintln!(
                        "Invalid format '{}'. Use 'pretty', 'json', or 'sarif'.",
                        other
                    );
                    process::exit(1);
                }
            };
            // Keep `fmt` as OutputFormat for the list_rules branch which uses
            // the same pretty/JSON distinction.
            let fmt = match &audit_fmt {
                AuditFormat::Json => OutputFormat::Json,
                _ => OutputFormat::Pretty,
            };

            if let Some(rule_id) = explain.as_deref() {
                // Same policy as `--list-rules`: SARIF describes findings in
                // a run, not rule documentation — reject early so automation
                // never receives unexpected plain text on stdout.
                if audit_fmt == AuditFormat::Sarif {
                    eprintln!(
                        "Error: --format sarif is not supported with --explain. \
                         Use --format json or --format pretty."
                    );
                    process::exit(1);
                }
                // Built-in rules only (issue #528): plugin rules keep the
                // one-line `--list-rules` listing until their authors
                // implement the explanation methods.
                let rules = sdkt_audit::all_rules();
                let Some(rule) = rules.iter().find(|r| r.id() == rule_id) else {
                    let valid: Vec<&str> = rules.iter().map(|r| r.id()).collect();
                    eprintln!(
                        "Error: unknown audit rule '{rule_id}'. Valid rule ids: {}",
                        valid.join(", ")
                    );
                    process::exit(1);
                };
                if fmt == OutputFormat::Json {
                    let doc = serde_json::json!({
                        "id": rule.id(),
                        "severity": rule.severity().to_string(),
                        "description": rule.description(),
                        "flags": rule.flags(),
                        "example_vulnerable": rule.example_vulnerable(),
                        "example_fixed": rule.example_fixed(),
                    });
                    println!("{}", serde_json::to_string_pretty(&doc)?);
                } else {
                    println!("{} ({})", rule.id(), rule.severity());
                    println!();
                    println!("Description:");
                    println!("  {}", rule.description());
                    println!();
                    println!("Flags:");
                    println!("  {}", rule.flags());
                    println!();
                    println!("Example (vulnerable):");
                    println!("{}", rule.example_vulnerable());
                    println!();
                    println!("Example (fixed):");
                    println!("{}", rule.example_fixed());
                }
                return Ok(());
            }

            if list_rules {
                // SARIF is not meaningful for listing rules — reject early so
                // automation never receives unexpected plain text on stdout.
                if audit_fmt == AuditFormat::Sarif {
                    eprintln!(
                        "Error: --format sarif is not supported with --list-rules. \
                         Use --format json or --format pretty."
                    );
                    process::exit(1);
                }
                // External plugin rules must be loaded before listing, otherwise
                // `--list-rules` silently omits them and `--disable <ID>` for an
                // external rule looks like it targets nothing.
                if !rules.is_empty() {
                    for r in &rules {
                        if let Some(meta) = sdkt_audit::plugin_store::show(r) {
                            if meta.abi_major != sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR {
                                eprintln!(
                                    "Warning: skipping plugin '{}': ABI mismatch (plugin v{}.x, host v{}.x)",
                                    r, meta.abi_major, sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR
                                );
                                continue;
                            }
                        }
                        let resolved = sdkt_audit::plugin_store::resolve(r)
                            .unwrap_or_else(|| std::path::PathBuf::from(r));
                        let path = resolved.as_path();
                        if path.is_dir() {
                            continue;
                        }
                        let ext = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();
                        // Same missing-artifact rule as the `--rules` audit
                        // path: a recognized extension with no file on disk is
                        // a typo or stale reference, not a loader error.
                        let recognized_ext =
                            matches!(ext.as_str(), "so" | "dylib" | "dll" | "wasm");
                        if !path.exists() && (ext.is_empty() || recognized_ext) {
                            eprintln!(
                                "Error: --rules '{}' does not exist and matches no installed plugin",
                                r
                            );
                            process::exit(1);
                        }
                        match ext.as_str() {
                            "so" | "dylib" | "dll" => {
                                #[cfg(feature = "plugins")]
                                {
                                    match sdkt_audit::PluginRule::load(path, "") {
                                        Ok(rule) => {
                                            sdkt_audit::register_rule(Box::new(rule));
                                        }
                                        Err(e) => eprintln!(
                                            "Warning: skipping native plugin '{}': {}",
                                            r, e
                                        ),
                                    }
                                }
                                #[cfg(not(feature = "plugins"))]
                                {
                                    eprintln!(
                                        "Error: '{}' is a native plugin artifact but this build was compiled \
                                         without the `plugins` feature. Rebuild with --features plugins.",
                                        r
                                    );
                                    process::exit(1);
                                }
                            }
                            "wasm" => {
                                #[cfg(feature = "wasm-plugins")]
                                {
                                    match sdkt_audit::WasmPluginRule::load(path, "") {
                                        Ok(rule) => {
                                            sdkt_audit::register_rule(Box::new(rule));
                                        }
                                        Err(e) => eprintln!(
                                            "Warning: skipping WASM plugin '{}': {}",
                                            r, e
                                        ),
                                    }
                                }
                                #[cfg(not(feature = "wasm-plugins"))]
                                {
                                    eprintln!(
                                        "Error: '{}' is a WASM plugin artifact but this build was compiled \
                                         without the `wasm-plugins` feature. Rebuild with --features wasm-plugins.",
                                        r
                                    );
                                    process::exit(1);
                                }
                            }
                            _ => {
                                eprintln!(
                                    "Warning: skipping plugin '{}': unsupported artifact format",
                                    r
                                );
                            }
                        }
                    }
                }
                let all = sdkt_audit::registered_rule_info();
                if fmt == OutputFormat::Json {
                    println!("{}", serde_json::to_string(&all)?);
                } else {
                    println!("Available audit rules ({}):", all.len());
                    let id_width = all.iter().map(|r| r.id.len()).max().unwrap_or(8).max(8);
                    let sev_width = all
                        .iter()
                        .map(|r| r.severity.to_string().len())
                        .max()
                        .unwrap_or(8)
                        .max(8);
                    for r in &all {
                        println!(
                            "  {:<id_width$}  {:<sev_width$}  {}",
                            r.id, r.severity, r.description
                        );
                    }
                }
                return Ok(());
            }

            if abi.is_some() && abi_contract.is_some() {
                return Err("specify only one of --abi or --abi-contract".into());
            }
            let audit_spec = if let Some(wasm_path) = abi.as_ref() {
                let bytes = fs::read(wasm_path)
                    .map_err(|e| format!("Failed to read ABI WASM '{}': {}", wasm_path, e))?;
                Some(
                    parse_contract_spec(&bytes)
                        .map_err(|e| format!("Failed to parse ABI WASM: {}", e))?,
                )
            } else if let Some(contract_id) = abi_contract.as_ref() {
                let client = resolve_rpc_client(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );
                let inspection = inspect_contract(&client, contract_id).await.map_err(|e| {
                    format!("Failed to inspect ABI contract {}: {}", contract_id, e)
                })?;
                let bytes = get_wasm_bytecode(&client, &inspection.wasm_hash)
                    .await
                    .map_err(|e| format!("Failed to fetch ABI contract {}: {}", contract_id, e))?;
                Some(
                    parse_contract_spec(&bytes)
                        .map_err(|e| format!("Failed to parse ABI WASM: {}", e))?,
                )
            } else {
                None
            };

            let mut source_paths = Vec::new();

            for input in &paths {
                let input_path = std::path::Path::new(input);
                let json_mode = audit_fmt == AuditFormat::Json;
                let discovered = collect_rust_sources(input_path).unwrap_or_else(|e| {
                    if paths.len() == 1 && input_path.extension().is_some_and(|ext| ext == "rs") {
                        fail_cli(
                            format!("Failed to read source '{}': {}", input, e),
                            json_mode,
                        )
                    } else {
                        fail_cli(
                            format!("Failed to discover Rust sources '{}': {}", input, e),
                            json_mode,
                        )
                    }
                });

                source_paths.extend(discovered);
            }

            source_paths.sort();
            source_paths.dedup();

            if source_paths.is_empty() {
                fail_cli(
                    "No Rust source files (.rs) found in the supplied paths",
                    audit_fmt == AuditFormat::Json,
                );
            }

            let single_file = paths.len() == 1
                && source_paths.len() == 1
                && std::path::Path::new(&paths[0]).is_file();
            let multi_file = !single_file;

            // Plugin selection also records every plugin skipped before the
            // load loop (ABI mismatch in store metadata, missing artifact,
            // unsupported format, missing build feature) so the audit report
            // can list all skipped plugins with their reasons, not only the
            // ones that reached the loader (issue #385).
            type PluginSelection = (Vec<(std::path::PathBuf, String)>, Vec<(String, String)>);
            let (multi_file_plugin_paths, pre_load_skipped_plugins): PluginSelection = {
                #[allow(unused_mut)]
                let mut paths_out: Vec<(std::path::PathBuf, String)> = Vec::new();
                let mut skipped_out: Vec<(String, String)> = Vec::new();
                if rules.is_empty() {
                    if !no_plugins {
                        let installed = sdkt_audit::plugin_store::list();
                        for meta in installed {
                            if meta.abi_major != sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR {
                                eprintln!(
                                    "Warning: skipping plugin '{}': ABI mismatch (plugin v{}.x, host v{}.x)",
                                    meta.id, meta.abi_major, sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR
                                );
                                skipped_out.push((
                                    meta.id.clone(),
                                    format!(
                                        "ABI mismatch (plugin v{}.x, host v{}.x)",
                                        meta.abi_major,
                                        sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR
                                    ),
                                ));
                                continue;
                            }

                            let Some(artifact_path) = sdkt_audit::plugin_store::resolve(&meta.id)
                            else {
                                eprintln!(
                                    "Warning: skipping plugin '{}': artifact not found",
                                    meta.id
                                );
                                skipped_out
                                    .push((meta.id.clone(), "artifact not found".to_string()));
                                continue;
                            };

                            let ext = artifact_path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.to_ascii_lowercase())
                                .unwrap_or_default();

                            match ext.as_str() {
                                "so" | "dylib" | "dll" => {
                                    #[cfg(feature = "plugins")]
                                    {
                                        paths_out.push((artifact_path, meta.id.clone()));
                                    }
                                    #[cfg(not(feature = "plugins"))]
                                    {
                                        eprintln!(
                                            "Warning: skipping native plugin '{}': build compiled without `plugins` feature",
                                            meta.id
                                        );
                                        skipped_out.push((
                                            meta.id.clone(),
                                            "build compiled without `plugins` feature".to_string(),
                                        ));
                                    }
                                }
                                "wasm" => {
                                    #[cfg(feature = "wasm-plugins")]
                                    {
                                        paths_out.push((artifact_path, meta.id.clone()));
                                    }
                                    #[cfg(not(feature = "wasm-plugins"))]
                                    {
                                        eprintln!(
                                            "Warning: skipping WASM plugin '{}': build compiled without `wasm-plugins` feature",
                                            meta.id
                                        );
                                        skipped_out.push((
                                            meta.id.clone(),
                                            "build compiled without `wasm-plugins` feature"
                                                .to_string(),
                                        ));
                                    }
                                }
                                _ => {
                                    eprintln!(
                                        "Warning: skipping plugin '{}': unsupported artifact format",
                                        meta.id
                                    );
                                    skipped_out.push((
                                        meta.id.clone(),
                                        "unsupported artifact format".to_string(),
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    for r in &rules {
                        if let Some(meta) = sdkt_audit::plugin_store::show(r) {
                            if meta.abi_major != sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR {
                                eprintln!(
                                    "Warning: skipping plugin '{}': ABI mismatch (plugin v{}.x, host v{}.x)",
                                    meta.id,
                                    meta.abi_major,
                                    sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR
                                );
                                skipped_out.push((
                                    meta.id.clone(),
                                    format!(
                                        "ABI mismatch (plugin v{}.x, host v{}.x)",
                                        meta.abi_major,
                                        sdkt_audit::plugin_abi::SDKT_AUDIT_ABI_MAJOR
                                    ),
                                ));
                                continue;
                            }
                        }

                        let resolved = sdkt_audit::plugin_store::resolve(r)
                            .unwrap_or_else(|| std::path::PathBuf::from(r));
                        let path_r = resolved.as_path();

                        if path_r.is_dir() {
                            eprintln!(
                                "Warning: skipping rules '{}': a directory is not a loadable plugin artifact; pass a .so, .dylib, .dll, or .wasm artifact, or an installed plugin ID",
                                path_r.display()
                            );
                            skipped_out.push((
                                path_r.display().to_string(),
                                "a directory is not a loadable plugin artifact".to_string(),
                            ));
                            continue;
                        }

                        let ext = path_r
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();

                        // A `--rules` value that is neither a known plugin id
                        // nor a loadable artifact is a typo or a stale
                        // reference. Failing here beats silently auditing with
                        // the built-in set only, which looks like a clean run.
                        // A recognized plugin extension with a missing file is
                        // the same class of mistake, so it fails here too
                        // instead of surfacing later as a confusing
                        // "missing build feature" message from the loader.
                        let recognized_ext =
                            matches!(ext.as_str(), "so" | "dylib" | "dll" | "wasm");
                        if !path_r.exists() && (ext.is_empty() || recognized_ext) {
                            eprintln!(
                                "Error: --rules '{}' does not exist and matches no installed plugin",
                                r
                            );
                            process::exit(1);
                        }

                        match ext.as_str() {
                            "so" | "dylib" | "dll" => {
                                #[cfg(feature = "plugins")]
                                {
                                    paths_out.push((path_r.to_path_buf(), r.clone()));
                                }
                                #[cfg(not(feature = "plugins"))]
                                {
                                    eprintln!(
                                        "Error: '{}' is a native plugin artifact but this build was compiled \
                                         without the `plugins` feature. Rebuild with --features plugins.",
                                        r
                                    );
                                    process::exit(1);
                                }
                            }
                            "wasm" => {
                                #[cfg(feature = "wasm-plugins")]
                                {
                                    paths_out.push((path_r.to_path_buf(), r.clone()));
                                }
                                #[cfg(not(feature = "wasm-plugins"))]
                                {
                                    eprintln!(
                                        "Error: '{}' is a WASM plugin artifact but this build was compiled \
                                         without the `wasm-plugins` feature. Rebuild with --features wasm-plugins.",
                                        r
                                    );
                                    process::exit(1);
                                }
                            }
                            _ => {
                                eprintln!(
                                    "Warning: skipping plugin '{}': unsupported artifact format",
                                    r
                                );
                                skipped_out
                                    .push((r.clone(), "unsupported artifact format".to_string()));
                            }
                        }
                    }
                }
                // The same artifact selected twice (repeated `--rules`, or an
                // installed plugin id plus its artifact path) must load once:
                // a second load would double-count it in the report even
                // though the registry deduplicates its rule. Canonicalize so
                // relative/absolute spellings of one file also collapse.
                let mut seen_artifacts: Vec<(std::path::PathBuf, String)> = Vec::new();
                paths_out.retain(|(path, id)| {
                    let key = path.canonicalize().unwrap_or_else(|_| path.clone());
                    if let Some((_, first_id)) =
                        seen_artifacts.iter().find(|(seen, _)| *seen == key)
                    {
                        eprintln!(
                            "Warning: skipping duplicate plugin '{}': same artifact as '{}', which is already selected; the audit loads it once",
                            id, first_id
                        );
                        false
                    } else {
                        seen_artifacts.push((key, id.clone()));
                        true
                    }
                });
                (paths_out, skipped_out)
            };

            let disabled_refs: Vec<&str> = disable.iter().map(String::as_str).collect();

            let mut aggregate = sdkt_audit::AuditReport::default();
            let mut per_file = Vec::new();
            let mut had_file_errors = false;
            // Accumulate per-file local registry rule infos so SARIF output
            // can include plugin rules (global registry only has built-ins).
            let mut multi_file_local_rule_infos: Vec<Vec<sdkt_audit::RuleInfo>> = Vec::new();
            // Derived, never hard-coded: the header must agree with
            // `--list-rules` and with what the registry executes.
            let builtin_rule_count = sdkt_audit::all_rules().len();
            // Successful plugin loads, recorded per source file so each
            // file's report names the plugins that actually ran for it.
            // A single global count is wrong in directory audits: the load
            // arms used to increment it only in single-file mode, so a
            // directory audit with a working plugin printed
            // "Rules loaded: 7 built-in, 0 plugins" even though the plugin
            // ran through `local_reg` for every file.
            let mut loaded_plugins_per_file: Vec<usize> = Vec::new();
            // Plugins that fail to load are skipped with a warning instead of
            // aborting the audit (issue #385). Recorded once per plugin id
            // with the load error so the report can name every skipped plugin.
            // Seeded with the plugins already skipped during selection
            // (store-metadata ABI mismatch, unsupported format, ...), which
            // never reach the load loop below.
            #[allow(unused_mut)]
            let mut skipped_plugins: Vec<(String, String)> = Vec::new();
            for (id, reason) in pre_load_skipped_plugins {
                if !skipped_plugins.iter().any(|(seen, _)| *seen == id) {
                    skipped_plugins.push((id, reason));
                }
            }
            // Distinct plugins that loaded at least once, for the JSON and
            // baseline reports (the pretty per-file header uses
            // `loaded_plugins_per_file` instead).
            #[allow(unused_mut)]
            let mut loaded_plugin_ids: Vec<String> = Vec::new();

            for source_path in &source_paths {
                // Plugins that load for this file. The increments live
                // inside feature-gated blocks, so the `mut` is unused in
                // builds without the plugin features.
                #[allow(unused_mut)]
                let mut file_loaded_plugins = 0usize;
                let source = match fs::read_to_string(source_path) {
                    Ok(source) => source,
                    Err(e) => {
                        had_file_errors = true;

                        let finding = sdkt_audit::Finding {
                            rule_id: "AUDIT-IO".to_string(),
                            severity: sdkt_audit::Severity::Critical,
                            message: format!("Failed to read source: {}", e),
                            location: None,
                            file: Some(source_path.display().to_string()),
                            line: None,
                        };

                        let mut report = sdkt_audit::AuditReport::default();
                        report.add(finding.clone());

                        aggregate.add(finding);
                        per_file.push((source_path.clone(), report));
                        loaded_plugins_per_file.push(file_loaded_plugins);
                        continue;
                    }
                };

                let mut local_reg = sdkt_audit::RuleRegistry::new();
                if multi_file {
                    local_reg.register_builtin_rules();
                }

                for (plugin_path, plugin_id) in &multi_file_plugin_paths {
                    let ext = plugin_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase())
                        .unwrap_or_default();

                    match ext.as_str() {
                        "so" | "dylib" | "dll" => {
                            #[cfg(feature = "plugins")]
                            {
                                let result = if single_file {
                                    sdkt_audit::load_and_register(plugin_path, &source).map(|_| ())
                                } else {
                                    sdkt_audit::PluginRule::load(plugin_path, &source)
                                        .map(|rule| local_reg.register_rule(Box::new(rule)))
                                };

                                match result {
                                    Ok(()) => {
                                        file_loaded_plugins += 1;
                                        if !loaded_plugin_ids.contains(plugin_id) {
                                            loaded_plugin_ids.push(plugin_id.clone());
                                        }
                                    }
                                    Err(e) => {
                                        if matches!(
                                            e,
                                            sdkt_audit::PluginLoadError::AbiMismatch { .. }
                                        ) {
                                            // Warn-and-continue exactly as
                                            // before; the skip is now also
                                            // counted in the report.
                                            if !skipped_plugins
                                                .iter()
                                                .any(|(id, _)| id == plugin_id)
                                            {
                                                eprintln!(
                                                    "Warning: skipping native plugin '{}': {}",
                                                    plugin_id, e
                                                );
                                                skipped_plugins
                                                    .push((plugin_id.clone(), e.to_string()));
                                            }
                                            continue;
                                        }
                                        if !skipped_plugins.iter().any(|(id, _)| id == plugin_id) {
                                            eprintln!(
                                                "Warning: skipping native plugin '{}': {}; audit continues without it",
                                                plugin_id, e
                                            );
                                            skipped_plugins
                                                .push((plugin_id.clone(), e.to_string()));
                                        }
                                        continue;
                                    }
                                }
                            }
                            #[cfg(not(feature = "plugins"))]
                            {
                                eprintln!(
                                    "Error: '{}' is a native plugin artifact but this build was compiled \
                                     without the `plugins` feature. Rebuild with --features plugins.",
                                    plugin_id
                                );
                                process::exit(1);
                            }
                        }
                        "wasm" => {
                            #[cfg(feature = "wasm-plugins")]
                            {
                                let result = if single_file {
                                    sdkt_audit::load_and_register_wasm(plugin_path, &source)
                                        .map(|_| ())
                                } else {
                                    sdkt_audit::WasmPluginRule::load(plugin_path, &source)
                                        .map(|rule| local_reg.register_rule(Box::new(rule)))
                                };

                                match result {
                                    Ok(()) => {
                                        file_loaded_plugins += 1;
                                        if !loaded_plugin_ids.contains(plugin_id) {
                                            loaded_plugin_ids.push(plugin_id.clone());
                                        }
                                    }
                                    Err(e) => {
                                        if matches!(
                                            e,
                                            sdkt_audit::WasmPluginLoadError::AbiMismatch { .. }
                                        ) {
                                            // Warn-and-continue exactly as
                                            // before; the skip is now also
                                            // counted in the report.
                                            if !skipped_plugins
                                                .iter()
                                                .any(|(id, _)| id == plugin_id)
                                            {
                                                eprintln!(
                                                    "Warning: skipping WASM plugin '{}': {}",
                                                    plugin_id, e
                                                );
                                                skipped_plugins
                                                    .push((plugin_id.clone(), e.to_string()));
                                            }
                                            continue;
                                        }
                                        if !skipped_plugins.iter().any(|(id, _)| id == plugin_id) {
                                            eprintln!(
                                                "Warning: skipping WASM plugin '{}': {}; audit continues without it",
                                                plugin_id, e
                                            );
                                            skipped_plugins
                                                .push((plugin_id.clone(), e.to_string()));
                                        }
                                        continue;
                                    }
                                }
                            }
                            #[cfg(not(feature = "wasm-plugins"))]
                            {
                                eprintln!(
                                    "Error: '{}' is a WASM plugin artifact but this build was compiled \
                                     without the `wasm-plugins` feature. Rebuild with --features wasm-plugins.",
                                    plugin_id
                                );
                                process::exit(1);
                            }
                        }
                        _ => {
                            if !skipped_plugins.iter().any(|(id, _)| id == plugin_id) {
                                eprintln!(
                                    "Warning: skipping plugin '{}': unsupported artifact format",
                                    plugin_id
                                );
                                skipped_plugins.push((
                                    plugin_id.clone(),
                                    "unsupported artifact format".to_string(),
                                ));
                            }
                        }
                    }
                }

                // Capture SARIF rule info AFTER plugins are loaded into
                // local_reg (covers plugin rules in multi-file mode; global
                // registry only has built-ins). Do NOT capture for single-file
                // mode — plugins there are registered into the global registry.
                if multi_file {
                    let local_rule_info: Vec<sdkt_audit::RuleInfo> =
                        local_reg.registered_rule_info();
                    multi_file_local_rule_infos.push(local_rule_info);
                }

                if single_file {
                    // Load dynamic rules first so registry ID deduplication
                    // preserves the original single-file behavior.
                    #[cfg(feature = "plugins")]
                    sdkt_audit_example_rule::register();

                    let result = match audit_spec.as_ref() {
                        Some(spec) => {
                            sdkt_audit::audit_source_with_spec(&source, spec, &disabled_refs)
                        }
                        None => sdkt_audit::audit_source_with(&source, &disabled_refs),
                    };
                    match result {
                        Ok(report) => {
                            for finding in &report.findings {
                                aggregate.add(finding.clone());
                            }
                            per_file.push((source_path.clone(), report));
                            loaded_plugins_per_file.push(file_loaded_plugins);
                        }
                        Err(_) => {
                            eprintln!("Error auditing source: Failed to parse Rust source");
                            process::exit(1);
                        }
                    }
                    continue;
                }

                match sdkt_audit::scan_all_functions_str(&source) {
                    Some(scans) => {
                        let ctx = sdkt_audit::AuditContext {
                            spec: audit_spec.as_ref(),
                        };
                        let mut report = sdkt_audit::AuditReport::default();
                        local_reg.run_all(&scans, &ctx, &disabled_refs, &mut report);

                        if multi_file {
                            for finding in &mut report.findings {
                                finding.file = Some(source_path.display().to_string());
                            }
                        }

                        for finding in &report.findings {
                            aggregate.add(finding.clone());
                        }

                        per_file.push((source_path.clone(), report));
                        loaded_plugins_per_file.push(file_loaded_plugins);
                    }
                    None => {
                        let e = "Failed to parse Rust source";
                        if single_file {
                            eprintln!("Error auditing source: {}", e);
                            process::exit(1);
                        }

                        had_file_errors = true;

                        let finding = sdkt_audit::Finding {
                            rule_id: "AUDIT-PARSE".to_string(),
                            severity: sdkt_audit::Severity::Critical,
                            message: format!("Failed to audit source: {}", e),
                            location: None,
                            file: Some(source_path.display().to_string()),
                            line: None,
                        };

                        let mut report = sdkt_audit::AuditReport::default();
                        report.add(finding.clone());

                        aggregate.add(finding);
                        per_file.push((source_path.clone(), report));
                        loaded_plugins_per_file.push(file_loaded_plugins);
                    }
                }
            }

            // Validate `--disable` ids AFTER plugins are loaded so that
            // plugin rule IDs (registered into local_reg in multi-file mode,
            // or into the global registry in single-file mode) are included.
            // A `--disable` id that matches no rule is a typo or a stale config,
            // and silently disables nothing. Warn on stderr so CI logs surface
            // it, but do not fail: an unknown id in a shared config must not
            // break every run.
            {
                let mut known_ids: std::collections::HashSet<String> =
                    sdkt_audit::registered_rule_info()
                        .into_iter()
                        .map(|r| r.id)
                        .collect();
                // In multi-file mode, merge plugin rule IDs from local_reg
                // (global registry only has built-ins).
                for local_infos in &multi_file_local_rule_infos {
                    for info in local_infos {
                        known_ids.insert(info.id.clone());
                    }
                }
                for id in &disabled_refs {
                    if !known_ids.contains(*id) {
                        eprintln!(
                            "Warning: --disable '{}' does not match any loaded rule; \
                             nothing was disabled for it",
                            id
                        );
                    }
                }
            }

            let mut all_rules_info: Vec<sdkt_audit::RuleInfo> = sdkt_audit::registered_rule_info();
            if multi_file {
                let mut seen: std::collections::HashSet<String> =
                    all_rules_info.iter().map(|r| r.id.clone()).collect();
                for local_infos in &multi_file_local_rule_infos {
                    for info in local_infos {
                        if seen.insert(info.id.clone()) {
                            all_rules_info.push(info.clone());
                        }
                    }
                }
            }
            let active_rule_ids: Vec<String> = all_rules_info
                .iter()
                .filter(|r| !disabled_refs.contains(&r.id.as_str()))
                .map(|r| r.id.clone())
                .collect();

            let baseline_comparison: Option<sdkt_audit::BaselineComparison> =
                if let Some(ref baseline_path) = baseline {
                    let loaded = sdkt_audit::load_baseline(baseline_path).unwrap_or_else(|e| {
                        fail_cli(
                            format!("Failed to load baseline '{}': {}", baseline_path, e),
                            audit_fmt == AuditFormat::Json,
                        )
                    });
                    let warnings = loaded.check_staleness(sdkt_version_string(), &active_rule_ids);
                    for w in &warnings {
                        eprintln!("Warning: {}", w);
                    }
                    let mut cmp = loaded.compare(&aggregate);
                    cmp.warnings = warnings;
                    Some(cmp)
                } else {
                    None
                };

            if let Some(ref save_path) = save_baseline {
                if let Err(e) = sdkt_audit::save_baseline(
                    save_path,
                    &aggregate,
                    sdkt_version_string(),
                    &active_rule_ids,
                ) {
                    fail_cli(
                        format!("Failed to save baseline '{}': {}", save_path, e),
                        audit_fmt == AuditFormat::Json,
                    );
                }
            }

            if audit_fmt == AuditFormat::Sarif {
                let rules_info = all_rules_info;
                if multi_file {
                    let sarif_str = sdkt_audit::sarif::report_to_sarif_string_multi_file(
                        &aggregate,
                        sdkt_version_string(),
                        &rules_info,
                    )
                    .map_err(|e| e.to_string())?;
                    println!("{}", sarif_str);
                } else {
                    let source_file = paths[0].as_str();
                    let sarif_str = sdkt_audit::sarif::report_to_sarif_string(
                        &aggregate,
                        source_file,
                        sdkt_version_string(),
                        &rules_info,
                    )
                    .map_err(|e| e.to_string())?;
                    println!("{}", sarif_str);
                }
                if let Some(ref cmp) = baseline_comparison {
                    if let Some(level) = fail_on_level {
                        apply_audit_gate(Some(level), &cmp.new_findings_summary());
                    } else if cmp.has_new_findings() {
                        process::exit(1);
                    }
                } else {
                    apply_audit_gate(fail_on_level, &aggregate.summary);
                }
                return Ok(());
            }

            // Machine-readable counterpart of the pretty `Rules loaded` /
            // `Plugins skipped` lines (issue #385): JSON consumers must be
            // able to tell that a plugin was skipped instead of reading a
            // clean-looking report. Omitted entirely when no plugin was
            // loaded or skipped, so zero-plugin JSON is unchanged.
            let plugins_json: Option<serde_json::Value> =
                if loaded_plugin_ids.is_empty() && skipped_plugins.is_empty() {
                    None
                } else {
                    Some(serde_json::json!({
                        "loaded": loaded_plugin_ids.len(),
                        "skipped": skipped_plugins
                            .iter()
                            .map(|(id, error)| serde_json::json!({
                                "id": id,
                                "error": error,
                            }))
                            .collect::<Vec<_>>(),
                    }))
                };

            if fmt == OutputFormat::Json {
                if let Some(ref cmp) = baseline_comparison {
                    let mut out = serde_json::to_value(cmp)?;
                    out["findings"] = serde_json::to_value(&aggregate.findings)?;
                    out["spec_correlated"] = serde_json::Value::Bool(audit_spec.is_some());
                    if let Some(plugins) = &plugins_json {
                        out["plugins"] = plugins.clone();
                    }
                    if multi_file {
                        let files: Vec<serde_json::Value> = per_file
                            .iter()
                            .map(|(path, report)| {
                                serde_json::json!({
                                    "file": path.display().to_string(),
                                    "report": report,
                                })
                            })
                            .collect();
                        out["files"] = serde_json::Value::Array(files);
                    }
                    println!("{}", serde_json::to_string(&out)?);
                } else if multi_file {
                    #[derive(serde::Serialize)]
                    struct MultiFileAuditReport {
                        files: Vec<serde_json::Value>,
                        summary: sdkt_audit::AuditSummary,
                        spec_correlated: bool,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        plugins: Option<serde_json::Value>,
                    }

                    let files = per_file
                        .iter()
                        .map(|(path, report)| {
                            serde_json::json!({
                                "file": path.display().to_string(),
                                "report": report,
                            })
                        })
                        .collect();

                    println!(
                        "{}",
                        serde_json::to_string(&MultiFileAuditReport {
                            files,
                            summary: aggregate.summary.clone(),
                            spec_correlated: audit_spec.is_some(),
                            plugins: plugins_json.clone(),
                        })?
                    );
                } else {
                    let mut report = serde_json::to_value(&aggregate)?;
                    report["spec_correlated"] = serde_json::Value::Bool(audit_spec.is_some());
                    if let Some(plugins) = &plugins_json {
                        report["plugins"] = plugins.clone();
                    }
                    println!("{}", serde_json::to_string(&report)?);
                }
            } else if let Some(ref cmp) = baseline_comparison {
                if !loaded_plugin_ids.is_empty() || !skipped_plugins.is_empty() {
                    println!(
                        "Rules loaded: {} built-in, {} plugin{}",
                        builtin_rule_count,
                        loaded_plugin_ids.len(),
                        if loaded_plugin_ids.len() == 1 {
                            ""
                        } else {
                            "s"
                        }
                    );
                }
                if !skipped_plugins.is_empty() {
                    println!(
                        "Plugins skipped: {} ({})",
                        skipped_plugins.len(),
                        skipped_plugins
                            .iter()
                            .map(|(id, err)| format!("{}: {}", id, err))
                            .collect::<Vec<_>>()
                            .join("; ")
                    );
                }
                println!("Baseline: {} known findings", cmp.baseline_total);
                println!("New findings: {}", cmp.new_findings.len());
                for f in &cmp.new_findings {
                    let loc = f
                        .location
                        .as_ref()
                        .map(|l| format!(" [{}]", l))
                        .unwrap_or_default();
                    println!("  [{}] {}{}: {}", f.severity, f.rule_id, loc, f.message);
                }
                println!("Resolved: {}", cmp.resolved_findings.len());
                for f in &cmp.resolved_findings {
                    let loc = f
                        .location
                        .as_ref()
                        .map(|l| format!(" [{}]", l))
                        .unwrap_or_default();
                    println!("  [{}] {}{}: {}", f.severity, f.rule_id, loc, f.message);
                }
                if let Some(ref save_path) = save_baseline {
                    println!(
                        "Report saved ({} findings: {} critical, {} warning, {} info) to {}",
                        aggregate.summary.total,
                        aggregate.summary.critical,
                        aggregate.summary.warning,
                        aggregate.summary.info,
                        save_path
                    );
                }
            } else {
                for (idx, (path, report)) in per_file.iter().enumerate() {
                    // Per-file count (0 when the parallel vec has no entry
                    // for this file); the skipped list stays global because
                    // a broken plugin is recorded once per plugin id for the
                    // whole audit.
                    let file_loaded_plugins =
                        loaded_plugins_per_file.get(idx).copied().unwrap_or(0);
                    println!("Static Analysis Report: {}", path.display());

                    if audit_spec.is_some() {
                        println!("  Spec-correlated analysis: enabled");
                    }

                    if file_loaded_plugins > 0 || !skipped_plugins.is_empty() {
                        println!(
                            "Rules loaded: {} built-in, {} plugin{}",
                            builtin_rule_count,
                            file_loaded_plugins,
                            if file_loaded_plugins == 1 { "" } else { "s" }
                        );
                    }

                    if !skipped_plugins.is_empty() {
                        println!(
                            "Plugins skipped: {} ({})",
                            skipped_plugins.len(),
                            skipped_plugins
                                .iter()
                                .map(|(id, err)| format!("{}: {}", id, err))
                                .collect::<Vec<_>>()
                                .join("; ")
                        );
                    }

                    println!(
                        "Severity: {} critical, {} warning, {} info ({} total)",
                        report.summary.critical,
                        report.summary.warning,
                        report.summary.info,
                        report.summary.total
                    );

                    if report.is_clean() {
                        println!("No issues found.");
                    } else {
                        println!();
                        for f in &report.findings {
                            let loc = f
                                .location
                                .as_ref()
                                .map(|l| format!(" [{}]", l))
                                .unwrap_or_default();
                            println!("  [{}] {} {}: {}", f.severity, f.rule_id, loc, f.message);
                        }
                    }

                    println!();
                }

                if multi_file {
                    println!(
                        "Aggregate Severity: {} critical, {} warning, {} info ({} total)",
                        aggregate.summary.critical,
                        aggregate.summary.warning,
                        aggregate.summary.info,
                        aggregate.summary.total
                    );
                }

                if let Some(ref save_path) = save_baseline {
                    println!(
                        "Report saved ({} findings: {} critical, {} warning, {} info) to {}",
                        aggregate.summary.total,
                        aggregate.summary.critical,
                        aggregate.summary.warning,
                        aggregate.summary.info,
                        save_path
                    );
                }
            }

            // Opt-in CI gate (issue #298) and baseline ratchet gate:
            // - With --baseline, exit non-zero when new findings are introduced
            //   (or when new findings meet --fail-on threshold if also supplied).
            // - Without --baseline and without --fail-on, the command exits 0
            //   on findings; file errors still exit 1 below.
            if let Some(ref cmp) = baseline_comparison {
                if let Some(level) = fail_on_level {
                    apply_audit_gate(Some(level), &cmp.new_findings_summary());
                } else if cmp.has_new_findings() {
                    process::exit(1);
                }
            } else {
                apply_audit_gate(fail_on_level, &aggregate.summary);
            }
            if had_file_errors {
                process::exit(1);
            }
        }
        Commands::Wasm { action, net } => match action {
            WasmAction::Inspect { file, format } => {
                let fmt = parse_format_str(&format);
                let json_mode = fmt == OutputFormat::Json;

                let wasm_bytes = fs::read(&file).unwrap_or_else(|e| {
                    fail_cli(
                        format!("Error reading WASM file {}: {}", file, e),
                        json_mode,
                    )
                });

                let metadata = sdkt_wasm::parse_metadata(&wasm_bytes).unwrap_or_else(|e| {
                    fail_cli(format!("Error parsing WASM metadata: {}", e), json_mode)
                });

                // Attempt to parse contract spec, but it's optional
                let spec = parse_contract_spec(&wasm_bytes).ok();

                if fmt == OutputFormat::Json {
                    // Compatibility: emit basename only — callers must not
                    // depend on directory layout (issue #33 acceptance).
                    let file_basename = std::path::Path::new(&file)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&file);
                    let json = serde_json::json!({
                        "file": file_basename,
                        "metadata": metadata,
                        "spec": spec,
                    });
                    println!("{}", serde_json::to_string_pretty(&json).unwrap());
                } else {
                    println!("WASM Inspection Report: {}", file);
                    println!("========================================");
                    println!("Size: {} bytes", metadata.size_bytes);
                    println!("SHA-256 Hash: {}", metadata.hash);
                    println!("Version: {}", metadata.version);

                    // Size breakdown (issue #516): per-section file spans,
                    // in file order. The entries account for every byte
                    // except the 8-byte module header, which is not a
                    // section — the total line makes that explicit so the
                    // numbers reconcile with `Size` above.
                    println!(
                        "\nSize Breakdown ({} {}):",
                        metadata.section_sizes.len(),
                        if metadata.section_sizes.len() == 1 {
                            "section"
                        } else {
                            "sections"
                        }
                    );
                    if metadata.section_sizes.is_empty() {
                        println!("  (none)");
                    }
                    for section in &metadata.section_sizes {
                        let pct = if metadata.size_bytes > 0 {
                            section.size_bytes as f64 / metadata.size_bytes as f64 * 100.0
                        } else {
                            0.0
                        };
                        println!(
                            "  - {}: {} bytes ({:.1}%)",
                            section.name, section.size_bytes, pct
                        );
                    }
                    if !metadata.section_sizes.is_empty() {
                        let sections_total: usize =
                            metadata.section_sizes.iter().map(|s| s.size_bytes).sum();
                        println!(
                            "  Total in sections: {} bytes + 8 bytes module header = {} bytes",
                            sections_total, metadata.size_bytes
                        );
                    }

                    println!("\nCustom Sections ({}):", metadata.custom_sections.len());
                    for section in &metadata.custom_sections {
                        println!("  - {}", section);
                    }

                    // Contract metadata (contractmetav0): generic key/value
                    // entries, section order, duplicates preserved.
                    println!("\nContract Metadata ({}):", metadata.contract_meta.len());
                    if metadata.contract_meta.is_empty() {
                        println!("  (none)");
                    }
                    for entry in &metadata.contract_meta {
                        println!("  {} = {}", entry.key, entry.value);
                    }

                    println!("\nExported Functions ({}):", metadata.exports.len());
                    for export in &metadata.exports {
                        println!("  - {} [{}]", export.name, export.kind);
                    }

                    if let Some(spec) = spec {
                        println!("\nContract Spec Available: Yes");
                        println!("  Functions: {}", spec.functions.len());
                        for f in &spec.functions {
                            println!(
                                "    - fn {}({}) -> {}",
                                f.name,
                                f.parameters.len(),
                                f.outputs.len()
                            );
                        }
                        println!("  Custom Types: {}", spec.custom_types.len());
                        println!("  Events: {}", spec.events.len());
                    } else {
                        println!("\nContract Spec Available: No");
                    }
                }
            }
            WasmAction::Metadata {
                contract,
                network,
                refresh,
                format,
                net: sub_net,
            } => {
                let fmt = parse_format_str(&format);
                let net = NetworkArgs {
                    network_profile: sub_net.network_profile.or(net.network_profile),
                    rpc_url: sub_net.rpc_url.or(net.rpc_url),
                    network_passphrase: sub_net.network_passphrase.or(net.network_passphrase),
                };
                let target = match resolve_target_network(network.as_deref(), &net) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let client = target.client;
                let network = target.network_name;

                // Initialize cache
                let cache = match WasmCache::new() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Warning: could not initialize cache: {}", e);
                        WasmCache::with_dir(std::env::temp_dir().join("sdkt-fallback-cache"))
                    }
                };

                // First, inspect the contract to get its WASM hash
                let inspection = match inspect_contract(&client, &contract).await {
                    Ok(ins) => ins,
                    Err(e) => {
                        eprintln!("Error inspecting contract {}: {}", contract, e);
                        process::exit(1);
                    }
                };

                let wasm_hash = &inspection.wasm_hash;

                // Check cache if not forcing refresh
                let mut metadata = None;
                let mut cache_status = "Miss";

                if !refresh {
                    match cache.get(&network, wasm_hash) {
                        Ok(Some(m)) => {
                            metadata = Some(m);
                            cache_status = "Hit";
                        }
                        Ok(None) => {} // normal miss
                        Err(e) => {
                            eprintln!("Warning: Cache read error: {}", e);
                        }
                    }
                }

                // If no metadata from cache, fetch it
                let meta = if let Some(m) = metadata {
                    m
                } else {
                    let fetched = match get_wasm_metadata(&client, wasm_hash).await {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Error fetching WASM metadata: {}", e);
                            process::exit(1);
                        }
                    };

                    // Put into cache for future
                    if let Err(e) = cache.put(&network, &fetched, &[]) {
                        eprintln!("Warning: Failed to write to cache: {}", e);
                    }

                    fetched
                };

                // Enrich with storage/TTL/storage-key posture using the existing
                // StorageAnalyzer (available in the CLI layer). This populates the
                // remaining ContractInspection fields without adding a circular
                // sdkt-rpc -> sdkt-storage dependency.
                let mut inspection = inspection;
                let cfg = load_config();
                if let Ok(report) = StorageAnalyzer::with_config(
                    client.clone(),
                    cfg.storage.max_entries,
                    cfg.storage.ttl_warning_days,
                )
                .inspect_contract_storage(&contract)
                .await
                {
                    inspection.storage_summary = StorageSummary {
                        instance_entries: report.instance_entries,
                        persistent_entries: report.persistent_entries,
                        temporary_entries: report.temporary_entries,
                    };
                    inspection.ttl_info = report.ttl_summary.clone().map(|t| TtlInfoSummary {
                        minimum_ttl: t.minimum_ttl,
                        maximum_ttl: t.maximum_ttl,
                        average_ttl: t.average_ttl,
                        expiring_entries_count: t.expiring_entries_count,
                        estimated_rent_cost: t.estimated_rent_cost,
                    });
                    inspection.storage_keys = report
                        .entries
                        .iter()
                        .map(|e| StorageKeyInfo {
                            key: e.key.clone(),
                            key_type: format!("{:?}", e.class),
                            permissions: "read_write".to_string(),
                        })
                        .collect();
                }

                if fmt == OutputFormat::Json {
                    // Additive: the decoded contractmetav0 entries travel with
                    // the report so the on-chain path carries the same
                    // provenance the offline `wasm inspect` prints. The field
                    // is appended to the serialized object rather than added
                    // to `ContractInspection`, keeping that type's public
                    // shape (and its existing consumers) unchanged.
                    let mut value = serde_json::to_value(&inspection)?;
                    if let Some(obj) = value.as_object_mut() {
                        obj.insert(
                            "contract_meta".to_string(),
                            serde_json::to_value(&meta.contract_meta)?,
                        );
                    }
                    println!("{}", serde_json::to_string(&value)?);
                } else {
                    println!("WASM Metadata:");
                    println!("Contract ID: {}", contract);
                    println!("Network: {}", network);
                    println!("WASM Hash: {}", inspection.wasm_hash);
                    println!("Cache Status: {}", cache_status);
                    let size = inspection.wasm_size.unwrap_or(meta.size_bytes);
                    println!("Size: {} bytes", size);
                    println!("Exports: {}", meta.exports.len());
                    println!("Imports: {}", meta.imports.len());
                    println!("Custom Sections: {}", meta.custom_sections.len());
                    println!("Contract Metadata ({}):", meta.contract_meta.len());
                    if meta.contract_meta.is_empty() {
                        println!("  (none)");
                    }
                    for entry in &meta.contract_meta {
                        println!("  {} = {}", entry.key, entry.value);
                    }
                    if let Some(abi) = &inspection.abi {
                        println!(
                            "Functions ({}): {}",
                            abi.functions.len(),
                            abi.functions.join(", ")
                        );
                        println!("Events ({}): {}", abi.events.len(), abi.events.join(", "));
                        println!("Types ({}): {}", abi.types.len(), abi.types.join(", "));
                    } else {
                        println!(
                            "ABI: (unavailable — on-chain WASM not fetched or no contractspecv0)"
                        );
                    }
                    let s = &inspection.storage_summary;
                    println!(
                        "Storage: instance={} persistent={} temporary={}",
                        s.instance_entries, s.persistent_entries, s.temporary_entries
                    );
                    if let Some(ttl) = &inspection.ttl_info {
                        println!(
                            "TTL: min={} max={} avg={} expiring={}",
                            ttl.minimum_ttl,
                            ttl.maximum_ttl,
                            ttl.average_ttl,
                            ttl.expiring_entries_count
                        );
                    }
                }
            }
            WasmAction::Cache { action } => {
                // Initialize cache; fall back to a temp dir if the OS cache
                // directory cannot be resolved (e.g. fresh CI runner).
                let cache = match WasmCache::new() {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Warning: could not initialize cache: {}", e);
                        WasmCache::with_dir(std::env::temp_dir().join("sdkt-fallback-cache"))
                    }
                };

                match action {
                    CacheAction::Info { network, format } => {
                        let fmt = parse_format_str(&format);
                        match cache.cache_info(&network) {
                            Ok(info) => {
                                if fmt == OutputFormat::Json {
                                    // Serialize through serde_json rather than a
                                    // hand-rolled format string so user-supplied
                                    // network names (which may contain quotes,
                                    // backslashes, or control characters) are
                                    // escaped correctly. A small serializable
                                    // struct keeps the field order stable.
                                    #[derive(serde::Serialize)]
                                    struct CacheInfoJson<'a> {
                                        network: &'a str,
                                        entry_count: usize,
                                        total_metadata_size_bytes: u64,
                                        total_wasm_size_bytes: u64,
                                    }

                                    let payload = CacheInfoJson {
                                        network: &info.network,
                                        entry_count: info.entry_count,
                                        total_metadata_size_bytes: info.total_metadata_size_bytes,
                                        total_wasm_size_bytes: info.total_wasm_size_bytes,
                                    };
                                    println!("{}", serde_json::to_string(&payload)?);
                                } else {
                                    println!("Cache Info for Network '{}':", info.network);
                                    println!("Entries: {}", info.entry_count);
                                    println!(
                                        "Metadata Size: {} bytes",
                                        info.total_metadata_size_bytes
                                    );
                                    println!("WASM Size: {} bytes", info.total_wasm_size_bytes);
                                }
                            }
                            Err(e) => {
                                eprintln!("Error getting cache info: {}", e);
                                process::exit(1);
                            }
                        }
                    }
                    CacheAction::List { network, format } => {
                        let fmt = parse_format_str(&format);
                        match cache.list_entries(&network) {
                            Ok(entries) => {
                                if fmt == OutputFormat::Json {
                                    // Serialize through serde_json rather than a
                                    // hand-rolled format string so hashes,
                                    // network names, and warning text are
                                    // escaped correctly. A structured array of
                                    // entries; `null` sizes mark a half-pair.
                                    #[derive(serde::Serialize)]
                                    struct CacheEntryJson<'a> {
                                        network: &'a str,
                                        hash: &'a str,
                                        metadata_size_bytes: Option<u64>,
                                        wasm_size_bytes: Option<u64>,
                                        warning: Option<&'a str>,
                                    }

                                    let payload: Vec<CacheEntryJson> = entries
                                        .iter()
                                        .map(|entry| CacheEntryJson {
                                            network: &entry.network,
                                            hash: &entry.hash,
                                            metadata_size_bytes: entry.metadata_size_bytes,
                                            wasm_size_bytes: entry.wasm_size_bytes,
                                            warning: entry.warning.as_deref(),
                                        })
                                        .collect();
                                    println!("{}", serde_json::to_string(&payload)?);
                                } else if entries.is_empty() {
                                    println!("No cached WASM entries for network '{}'.", network);
                                } else {
                                    println!("Cached WASM entries ({}):", entries.len());
                                    println!("  {:<66} {:<10} META", "HASH", "WASM");
                                    for entry in &entries {
                                        let marker =
                                            if entry.warning.is_some() { "  ⚠" } else { "" };
                                        println!(
                                            "  {:<66} {:<10} {}{}",
                                            entry.hash,
                                            format_cache_size(entry.wasm_size_bytes),
                                            format_cache_size(entry.metadata_size_bytes),
                                            marker
                                        );
                                    }
                                }
                                // Per-entry diagnostics go to stderr so stdout
                                // stays parseable, matching the other cache
                                // warnings.
                                for entry in &entries {
                                    if let Some(warning) = &entry.warning {
                                        eprintln!(
                                            "Warning: cache entry '{}': {}",
                                            entry.hash, warning
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!("Error listing cache entries: {}", e);
                                process::exit(1);
                            }
                        }
                    }
                    CacheAction::Remove { hash, network } => match cache.remove(&network, &hash) {
                        Ok(_) => {
                            println!("Removed {} from {} cache.", hash, network);
                        }
                        Err(e) => {
                            eprintln!("Error removing cache entry: {}", e);
                            process::exit(1);
                        }
                    },
                    CacheAction::Clear { network } => match cache.clear(&network) {
                        Ok(_) => {
                            println!("Cleared all cache entries for {}.", network);
                        }
                        Err(e) => {
                            eprintln!("Error clearing cache: {}", e);
                            process::exit(1);
                        }
                    },
                }
            }
        },
        Commands::Identity { action } => {
            use sdkt_storage::IdentityStore;
            let store = IdentityStore::new()?;
            match action {
                IdentityAction::Generate { name, format } => {
                    let fmt = parse_format_str(&format);
                    let identity = store.generate(&name)?;
                    if fmt == OutputFormat::Json {
                        // Public metadata only (name + public_key); Identity never holds secrets.
                        println!("{}", serde_json::to_string(&identity)?);
                    } else {
                        println!("Identity '{}' generated successfully.", identity.name);
                        println!("Public Key: {}", identity.public_key);
                    }
                }
                IdentityAction::Import { name, secret } => {
                    // `-` means: read the secret from stdin. A secret passed
                    // on argv is visible to any process listing on the machine;
                    // piping it in is the CI-safe path.
                    let secret = if secret == "-" {
                        use std::io::Read;
                        let mut buf = String::new();
                        std::io::stdin()
                            .read_to_string(&mut buf)
                            .map_err(|e| format!("Failed to read secret from stdin: {e}"))?;
                        buf.trim().to_string()
                    } else {
                        // DEPRECATED (issue #64): argv secrets leak through
                        // shell history, `ps`, and CI logs. Still functional
                        // for backwards compatibility, but warn the user.
                        eprintln!(
                            "WARNING: passing the secret as a positional argv \
                             argument exposes it to shell history, process listings, \
                             and CI logs. Use `sdkt identity import <name> -` and \
                             pipe the secret on stdin instead."
                        );
                        secret
                    };
                    let identity = store.import(&name, &secret)?;
                    println!("Identity '{}' imported successfully.", identity.name);
                    println!("Public Key: {}", identity.public_key);
                }
                IdentityAction::List { format } => {
                    let fmt = parse_format_str(&format);
                    let mut list = store.list()?;
                    list.sort_by(|a, b| a.name.cmp(&b.name));
                    let default_id = store.get_default().ok();

                    if fmt == OutputFormat::Json {
                        let items: Vec<serde_json::Value> = list
                            .iter()
                            .map(|id| {
                                let is_def = default_id.as_ref().is_some_and(|d| d.name == id.name);
                                serde_json::json!({
                                    "name": id.name,
                                    "public_key": id.public_key,
                                    "default": is_def,
                                })
                            })
                            .collect();
                        println!("{}", serde_json::to_string(&items)?);
                    } else if list.is_empty() {
                        println!("No identities found.");
                    } else {
                        println!("Identities:");
                        for id in list {
                            let is_def = default_id.as_ref().is_some_and(|d| d.name == id.name);
                            println!(
                                "  {} {} ({})",
                                if is_def { "*" } else { " " },
                                id.name,
                                id.public_key
                            );
                        }
                    }
                }
                IdentityAction::Show { name, format } => {
                    let fmt = parse_format_str(&format);
                    let identity = store.get(&name)?;
                    if fmt == OutputFormat::Json {
                        // Public metadata only — mirrors pretty fields (name + public_key).
                        println!("{}", serde_json::to_string(&identity)?);
                    } else {
                        println!("Identity: {}", identity.name);
                        println!("Public Key: {}", identity.public_key);
                    }
                }
                IdentityAction::Delete { name } => {
                    store.remove(&name)?;
                    println!("Identity '{}' removed.", name);
                }
                IdentityAction::Default { name } => {
                    store.set_default(&name)?;
                    println!("Identity '{}' set as default.", name);
                }
                IdentityAction::Fund {
                    name,
                    network_profile,
                    format,
                } => {
                    let fmt = parse_format_str(&format);
                    let identity = store
                        .get(&name)
                        .map_err(|e| format!("Identity '{}' not found: {}", name, e))?;

                    let net_store = NetworkStore::new()
                        .map_err(|e| format!("Failed to access network store: {}", e))?;
                    let profile = net_store.get(&network_profile).map_err(|e| {
                        format!("Network profile '{}' not found: {}", network_profile, e)
                    })?;

                    let friendbot_url = profile.friendbot_url.clone().ok_or_else(|| {
                        format!("Network profile '{}' has no Friendbot URL. Use 'sdkt network add --friendbot <url>' first.", network_profile)
                    })?;

                    match sdkt_rpc::fund_account(&friendbot_url, &identity.public_key).await {
                        Ok(res) => {
                            if fmt == OutputFormat::Json {
                                println!("{}", serde_json::to_string(&res)?);
                            } else {
                                println!("Identity Funded via Friendbot");
                                println!("  Identity:   {}", name);
                                println!("  Address:    {}", res.address);
                                println!("  Network:    {}", network_profile);
                                println!("  Endpoint:   {}", friendbot_url);
                                println!("  Status:     {}", res.status);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error funding identity: {}", e);
                            process::exit(1);
                        }
                    }
                }
            }
        }
        Commands::Network { action } => {
            commands::network::run_network_action(action).await?;
        }
        Commands::DeploymentVerify {
            contract,
            wasm,
            network,
            format,
            net,
        } => {
            let fmt = parse_format_str(&format);
            commands::deployment_verify::run_deployment_verify(
                &contract,
                wasm.as_deref(),
                network,
                &net,
                &fmt,
            )
            .await?;
        }
        Commands::Init {
            name,
            minimal,
            force,
            template,
            format,
        } => {
            use sdkt_core::scaffold::{generate_project, ScaffoldConfig};

            let fmt = parse_format_str(&format);
            let scaffold_cfg = ScaffoldConfig {
                name: name.clone(),
                minimal,
                force,
                template,
            };

            match generate_project(&scaffold_cfg) {
                Ok(result) => {
                    if fmt == OutputFormat::Json {
                        let json = serde_json::json!({
                            "status": "created",
                            "project": name,
                            "files": result.files_created,
                        });
                        println!("{}", serde_json::to_string(&json)?);
                    } else {
                        println!("✓ Project '{}' created", name);
                        for f in &result.files_created {
                            println!("  ✓ {}", f);
                        }
                        println!("✓ Ready to build — run: sdkt build");
                    }
                }
                Err(e) => {
                    if fmt == OutputFormat::Json {
                        let json = serde_json::json!({
                            "status": "error",
                            "message": e.to_string(),
                        });
                        println!("{}", serde_json::to_string(&json)?);
                    } else {
                        eprintln!("Error: {}", e);
                    }
                    process::exit(1);
                }
            }
        }
        Commands::Deploy {
            wasm,
            wasm_hash,
            salt,
            show_address,
            dry_run,
            format,
            identity,
            arg,
            deny_breaking,
            release_assurance,
            preflight_audit,
            preflight_fuzz_evidence,
            old_wasm,
            timeout,
            interval,
            no_verify,
            net,
        } => {
            let fmt = parse_format_str(&format);

            // Validate the wait pair before any I/O or transaction submission.
            if let Err(msg) = validate_poll_pair(timeout, interval) {
                eprintln!("Error: {msg}");
                process::exit(2);
            }
            let poll_cfg = sdkt_rpc::PollConfig {
                timeout: Duration::from_secs(timeout),
                interval: Duration::from_secs(interval),
            };

            // Exactly one code source: --wasm (upload + create) or --wasm-hash
            // (create-only from already-uploaded code). Validate before any I/O.
            match (wasm.is_some(), wasm_hash.is_some()) {
                (true, true) => return Err("specify only one of --wasm or --wasm-hash".into()),
                (false, false) => {
                    return Err("provide either --wasm <FILE> or --wasm-hash <HASH>".into())
                }
                _ => {}
            }
            // --deny-breaking diffs two WASM binaries, so it needs the new WASM
            // file; it is meaningless on the create-only --wasm-hash path.
            if deny_breaking && wasm_hash.is_some() {
                return Err(
                    "--deny-breaking compares WASM binaries and cannot be used with --wasm-hash"
                        .into(),
                );
            }
            if wasm_hash.is_some() && (dry_run || show_address) {
                return Err(
                    "--dry-run and --show-address are not supported with --wasm-hash".into(),
                );
            }

            // Local helper: parse 40-character hex into a 20-byte salt; validate strictly
            fn parse_salt_hex(s: &str) -> Result<[u8; 20], String> {
                let sh = s.trim();
                if sh.len() != 40 {
                    return Err(format!(
                        "Invalid --salt: must be 20-byte hex (40 hex chars), got length {}",
                        sh.len()
                    ));
                }
                if let Some(pos) = sh.chars().position(|c| !c.is_ascii_hexdigit()) {
                    return Err(format!(
                        "Invalid --salt: character at index {} is not a hex digit",
                        pos
                    ));
                }
                let mut out = [0u8; 20];
                for i in 0..20 {
                    out[i] = u8::from_str_radix(&sh[i * 2..i * 2 + 2], 16)
                        .map_err(|e| format!("Invalid --salt hex at byte {}: {}", i, e))?;
                }
                Ok(out)
            }

            // Resolve network config FIRST for safety guard
            let network_config = resolve_network_config(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            )?;

            // Determine network from passphrase
            let network = match network_config.passphrase.as_str() {
                "Test SDF Network ; September 2015" => sdkt_xdr::sign::Network::Testnet,
                "Public Global Stellar Network ; September 2015" => {
                    sdkt_xdr::sign::Network::Mainnet
                }
                "Test SDF Future Network ; October 2022" => sdkt_xdr::sign::Network::Futurenet,
                other => sdkt_xdr::sign::Network::Custom(other.to_string()),
            };

            // Apply network safety guard BEFORE loading identity
            let network_is_explicit = net.rpc_url.is_some()
                || net.network_passphrase.is_some()
                || net.network_profile.is_some();
            if let Err(e) = sdkt_core::guard_mutating_network(&network_config, network_is_explicit)
            {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }

            // Parse and validate salt (if provided) BEFORE identity lookup (fail fast on bad input)
            let salt_bytes = salt.as_ref().map(|s| parse_salt_hex(s)).transpose()?;

            // Parse and validate constructor arguments (fail fast on bad input)
            let parsed_args = parse_typed_args(&arg, false)?;
            sdkt_xdr::parse_scval_args(&parsed_args)
                .map_err(|e| format!("Invalid constructor argument: {}", e))?;

            // Run every supplied evidence file through the existing assurance
            // engine. It accepts one file per report, so each must pass.
            if release_assurance {
                let client = SorobanRpcClient::from_config(&network_config);
                let evidence: Vec<Option<&str>> = if preflight_fuzz_evidence.is_empty() {
                    vec![None]
                } else {
                    preflight_fuzz_evidence
                        .iter()
                        .map(|s| Some(s.as_str()))
                        .collect()
                };
                for path in evidence {
                    let report = match run_release_assurance(
                        &client,
                        wasm.as_deref()
                            .expect("--release-assurance requires --wasm"),
                        old_wasm.as_deref(),
                        &preflight_audit,
                        &[],
                        None,
                        "preflight",
                        path,
                    )
                    .await
                    {
                        Ok(report) => report,
                        Err(error) => {
                            eprintln!("Deployment aborted: release assurance error: {error}");
                            process::exit(1);
                        }
                    };
                    if fmt == OutputFormat::Json {
                        eprint_release_assurance_pretty(&report);
                    } else {
                        print_release_assurance_pretty(&report);
                    }
                    if report.release_status == "FAIL" {
                        eprintln!("Deployment aborted: release assurance failed.");
                        process::exit(1);
                    }
                }
            }

            // Read the new WASM before looking up the identity. This preserves
            // the fail-fast behavior for a missing or unreadable file on the
            // full-deploy path; create-only recovery does not need a file.
            //
            // Note (TOCTOU gap): The candidate WASM is read here for upload
            // after having been checked by run_release_assurance above. If the file
            // on disk is modified between assurance and upload, the deployed bytes
            // may differ from the assessed bytes.
            let preloaded_wasm = wasm
                .as_ref()
                .map(|path| {
                    fs::read(path).map_err(|e| format!("Error reading WASM file {}: {}", path, e))
                })
                .transpose()?;

            // The upgrade-safety check only needs the two local WASM files and
            // must run before identity lookup so incompatible upgrades fail
            // deterministically even without a configured identity.
            if deny_breaking {
                let baseline = old_wasm.as_ref().ok_or_else(|| {
                    "The --deny-breaking flag requires --old-wasm <deployed.wasm> (the currently deployed contract)".to_string()
                })?;
                let old_bytes = fs::read(baseline)
                    .map_err(|e| format!("Failed to read OLD WASM '{}': {}", baseline, e))?;
                let new_bytes = preloaded_wasm
                    .as_ref()
                    .expect("full-deploy path preloads the new WASM");
                match sdkt_wasm::upgrade_safety_wasm(&old_bytes, new_bytes) {
                    Ok(verdict) => {
                        if !verdict.compatible {
                            eprintln!("Deployment aborted: upgrade is NOT backwards-compatible.");
                            print_upgrade_verdict(&verdict);
                            process::exit(1);
                        }
                        eprintln!(
                            "Upgrade-safety check passed: deployment is backwards-compatible."
                        );
                    }
                    Err(e) => {
                        eprintln!("Upgrade-safety check failed to compute verdict: {}", e);
                        process::exit(1);
                    }
                }
            }

            // Load identity for signing (shared by both code sources). The
            // `--identity` flag defaults to the reserved "default" sentinel, so
            // resolve it to the configured default identity.
            let identity_store = sdkt_storage::IdentityStore::new()
                .map_err(|e| format!("Failed to access identity store: {}", e))?;
            let identity_obj = identity_store
                .resolve_signing_identity(&identity)
                .map_err(|e| format!("Failed to resolve signing identity: {}", e))?;
            let signing_key = identity_store
                .load_signing_key(&identity_obj.name)
                .map_err(|e| {
                    format!(
                        "Failed to load signing key for '{}': {}",
                        identity_obj.name, e
                    )
                })?;
            let signer = sdkt_xdr::sign::Ed25519Signer::from_seed(&signing_key.to_bytes());

            let client = SorobanRpcClient::from_config(&network_config);
            // Source account is the identity's public key
            let source_account = identity_obj.public_key.clone();

            let outcome_result = if let Some(hash) = wasm_hash.as_ref() {
                // Create-only: deploy from already-uploaded code; no upload step.
                sdkt_rpc::deploy_contract_from_hash(
                    &client,
                    hash,
                    &source_account,
                    &signer,
                    network,
                    salt_bytes,
                    parsed_args,
                    &poll_cfg,
                )
                .await
            } else {
                // Full deploy from a WASM file (present per the mutual-exclusion
                // check above).
                let wasm_bytes = preloaded_wasm
                    .as_ref()
                    .expect("full-deploy path preloads the WASM");

                // Contract IDs are deterministic. Calculate the prediction
                // only for the full-WASM path; hash-only recovery already
                // delegates its address handling to the RPC helper.
                let prediction_salt = if show_address || dry_run {
                    Some(salt_bytes.unwrap_or_else(sdkt_rpc::deploy::generate_salt))
                } else {
                    salt_bytes
                };
                let predicted = if let Some(prediction_salt) = prediction_salt {
                    let wasm_digest: [u8; 32] = Sha256::digest(wasm_bytes).into();
                    let contract_id = sdkt_xdr::derive_contract_id(
                        &network.network_id(),
                        &source_account,
                        &prediction_salt,
                        &wasm_digest,
                    )
                    .map_err(|e| format!("Failed to derive predicted contract ID: {}", e))?;
                    Some((contract_id, hex::encode(wasm_digest), prediction_salt))
                } else {
                    None
                };
                if let Some((contract_id, wasm_hash, prediction_salt)) = &predicted {
                    if dry_run {
                        if fmt == OutputFormat::Json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "status": "dry_run",
                                    "contractId": contract_id,
                                    "wasmHash": wasm_hash,
                                    "salt": hex::encode(prediction_salt),
                                    "submitted": false,
                                })
                            );
                        } else {
                            println!("Predicted Contract ID: {}", contract_id);
                            println!("WASM Hash: {}", wasm_hash);
                            println!("Salt: {}", hex::encode(prediction_salt));
                            println!("No transactions submitted.");
                        }
                        return Ok(());
                    }
                    eprintln!("Predicted Contract ID: {}", contract_id);
                    eprintln!("WASM Hash: {}", wasm_hash);
                    eprintln!("Salt: {}", hex::encode(prediction_salt));
                }
                sdkt_rpc::deploy_contract_with_args(
                    &client,
                    wasm_bytes,
                    &source_account,
                    &signer,
                    network,
                    prediction_salt,
                    parsed_args,
                    &poll_cfg,
                )
                .await
            };

            match outcome_result {
                Ok(outcome) => match &outcome {
                    sdkt_rpc::DeployOutcome::Success(res) => {
                        // Post-deploy verification (#89): compare the
                        // on-chain WASM hash against the artifact bytes
                        // already in memory (or the --wasm-hash value on the
                        // create-only path) — no second file read, and no
                        // new RPC calls beyond what `sdkt verify` makes.
                        // --no-verify skips it entirely: no extra RPC.
                        let network_name = verification_network_name(
                            net.network_profile.as_deref(),
                            &network_config.passphrase,
                        );
                        let verification = if no_verify {
                            DeployVerification::skipped()
                        } else if let Some(wasm_bytes) = preloaded_wasm.as_ref() {
                            verify_deployed_wasm(
                                &client,
                                &res.contract_id,
                                wasm_bytes,
                                &network_name,
                            )
                            .await
                        } else {
                            // Create-only path: no local bytes exist; the
                            // expected hash is the --wasm-hash flag value.
                            verify_deployed_wasm_hash(
                                &client,
                                &res.contract_id,
                                wasm_hash
                                    .as_deref()
                                    .expect("create-only path always carries --wasm-hash"),
                            )
                            .await
                        };
                        if fmt == OutputFormat::Json {
                            println!("{}", deploy_json_with_verification(res, &verification));
                        } else {
                            println!("{}", sdkt_rpc::format_pretty(res));
                            if verification.status == DeployVerificationStatus::Verified {
                                println!("Verified: on-chain WASM hash matches local artifact ✓");
                            }
                        }
                        // A failed verification is NOT a deploy failure —
                        // the transactions settled — but it must be loud and
                        // machine-catchable: warning on stderr (both modes)
                        // plus the distinct exit code 3.
                        if verification.status == DeployVerificationStatus::Failed {
                            // The recheck must actually compare the
                            // artifact: a bare `sdkt verify --contract <id>`
                            // only reports the on-chain hash. Point file
                            // deploys at the artifact on the same network;
                            // hash-only deploys compare against the flag.
                            let recheck = match (&wasm, &wasm_hash) {
                                (Some(path), _) => format!(
                                    "Re-run `sdkt verify --contract {} --wasm {path}` on the same network ({network_name}) to re-check, or rebuild and redeploy if the code differs.",
                                    res.contract_id
                                ),
                                (None, Some(expected)) => format!(
                                    "Compare the reported on-chain hash with the original --wasm-hash {expected} (re-run `sdkt verify --contract {}` on the same network ({network_name}) to see the on-chain hash).",
                                    res.contract_id
                                ),
                                (None, None) => format!(
                                    "Re-run `sdkt verify --contract {}` on the same network ({network_name}) to re-check.",
                                    res.contract_id
                                ),
                            };
                            print_verification_failure_warning(
                                &res.contract_id,
                                &verification,
                                &recheck,
                            );
                            process::exit(EXIT_VERIFICATION_FAILED);
                        }
                    }
                    sdkt_rpc::DeployOutcome::Partial(p) => {
                        if fmt == OutputFormat::Json {
                            println!(
                                r#"{{"status":"partial","wasmHash":"{}","uploadHash":"{}","error":"{}"}}"#,
                                p.wasm_hash, p.upload_hash, p.error
                            );
                        } else {
                            eprintln!("Partial deployment: upload succeeded but create failed");
                            eprintln!("  WASM Hash: {}", p.wasm_hash);
                            eprintln!("  Upload TX: {}", p.upload_hash);
                            eprintln!("  Error: {}", p.error);
                        }
                        process::exit(1);
                    }
                    sdkt_rpc::DeployOutcome::Failure(e) => {
                        eprintln!("Deployment failed: {}", e);
                        process::exit(1);
                    }
                },
                Err(e) => {
                    eprintln!("Deployment error: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Build { format, packages } => {
            let fmt = parse_format_str(&format);
            let config = load_config();

            // `--package` resolves to the named aliases plus their transitive
            // dependencies before anything is built, so pretty mode can print
            // the selected build set first and an unknown alias fails before
            // any build starts.
            let selection = if packages.is_empty() {
                None
            } else {
                match sdkt_core::build::resolve_build_selection(&config, &packages) {
                    Ok(selected) => {
                        if fmt == OutputFormat::Pretty {
                            println!(
                                "Building selected packages (build order): {}",
                                selected.join(", ")
                            );
                        }
                        Some(selected)
                    }
                    Err(e) => build_error_exit(&e, fmt),
                }
            };

            let built = match &selection {
                Some(selected) => sdkt_core::build::build_workspace_selected(&config, selected),
                None => sdkt_core::build::build_workspace(&config),
            };

            match built {
                Ok(results) => {
                    if fmt == OutputFormat::Json {
                        // Deterministic, additive machine-readable result: the
                        // success flag plus one entry per built artifact.
                        // Existing pretty output is unchanged.
                        let artifacts: Vec<serde_json::Value> = results
                            .iter()
                            .map(|res| {
                                serde_json::json!({
                                    "alias": res.alias,
                                    "path": res.path,
                                    "wasm_artifact": res.wasm_artifact.display().to_string(),
                                })
                            })
                            .collect();
                        let mut doc = serde_json::json!({
                            "success": true,
                            "artifacts": artifacts,
                        });
                        if let Some(selected) = &selection {
                            doc["selected"] = serde_json::json!(selected);
                        }
                        println!("{}", serde_json::to_string_pretty(&doc)?);
                    } else {
                        println!("✓ Workspace built successfully");
                        for res in results {
                            println!("  ✓ {} -> {}", res.alias, res.wasm_artifact.display());
                        }
                    }
                }
                Err(e) => build_error_exit(&e, fmt),
            }
        }
        Commands::Call {
            contract_id,
            function,
            args,
            args_json,
            args_file,
            batch,
            format,
            abi,
            abi_contract,
            net,
        } => {
            use sdkt_rpc::simulate_transaction;
            use sdkt_xdr::scval_from_base64;

            // `--abi` (local WASM) and `--abi-contract` (on-chain WASM) are
            // mutually exclusive. Validate before any network I/O so the
            // error is deterministic regardless of RPC reachability.
            if let Err(e) =
                commands::abi::check_abi_mutual_exclusion(abi.as_ref(), abi_contract.as_ref())
            {
                return Err(e.into());
            }

            // `--format` defaults to json in batch mode and pretty for a
            // single call; an explicit value wins in both modes.
            let fmt = match format.as_deref() {
                Some(f) => parse_format_str(f),
                None => {
                    if batch.is_some() {
                        OutputFormat::Json
                    } else {
                        OutputFormat::Pretty
                    }
                }
            };

            // Parse arguments up front (single-call mode) so a malformed
            // --args-file fails before any network I/O (#509).
            let parsed_args = if batch.is_none() {
                Some(assemble_call_args(&args, &args_json, &args_file)?)
            } else {
                None
            };

            // Resolve network config and any @alias before batch dispatch so
            // both batch and single-call paths resolve aliases before RPC I/O.
            let network_config = resolve_network_config(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            )?;
            let network_key = deployment_network_key(&net, &network_config.passphrase);
            let resolved_contract = resolve_contract_ref(&contract_id, &network_key)?;

            // Batch mode: run every entry in FILE through the single-call
            // simulation path. `--batch` is mutually exclusive with the
            // positional FUNCTION and with --args / --args-json (enforced by
            // clap), so `function` is None here.
            if let Some(batch_path) = batch {
                return run_call_batch(
                    &resolved_contract.contract_id,
                    resolved_contract.alias.as_deref(),
                    &batch_path,
                    fmt,
                    abi.as_ref(),
                    abi_contract.as_ref(),
                    &net,
                )
                .await;
            }

            let function = function.expect("FUNCTION is required unless --batch is given");

            let parsed_args = parsed_args.expect("parsed above in single-call mode");

            // Read-only: use a zero-fake sequence + arbitrary fee + identity placeholder
            // This tx will NOT be signed or submitted — only simulated.
            let params = sdkt_xdr::builder::InvokeTransactionParams {
                source_account: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".into(),
                sequence: 0,
                fee: 0,
                contract_id: resolved_contract.contract_id.clone(),
                function: function.clone(),
                args: parsed_args,
                memo: None,
            };

            let envelope = sdkt_xdr::builder::build_invoke_transaction(&params)?;

            let client = SorobanRpcClient::from_config(&network_config);
            match simulate_transaction(&client, &envelope).await {
                Ok(resp) => {
                    if let Some(err) = &resp.error {
                        return Err(format!("simulation error: {err}").into());
                    }

                    // Extract raw result from simulation
                    let result_raw = resp
                        .results
                        .first()
                        .map(|r| r.xdr.clone())
                        .unwrap_or_default();

                    // Load ABI spec from one of two mutually exclusive sources:
                    // a local WASM file (--abi) or a deployed contract's
                    // on-chain WASM fetched via RPC (--abi-contract).
                    let abi_spec = commands::abi::resolve_abi_spec(
                        abi.as_ref(),
                        abi_contract.as_ref(),
                        &client,
                    )
                    .await
                    .map_err(Box::<dyn std::error::Error>::from)?;

                    // Decode result with ABI if available
                    let (result_display, result_decoded) = if result_raw.is_empty() {
                        ("(void)".into(), None)
                    } else if let Some(spec) = &abi_spec {
                        // Parse ScVal from base64 XDR
                        match scval_from_base64(&result_raw) {
                            Some(scval) => {
                                // Find the function in the spec
                                let func = spec.functions.iter().find(|f| f.name == function);
                                if func.is_none() {
                                    eprintln!("warning: function '{function}' not found in ABI — showing raw result");
                                }
                                let decoded =
                                    sdkt_xdr::abi_decode::decode_with_abi(spec, &scval, None);
                                (decoded.label.clone(), Some(decoded))
                            }
                            None => {
                                eprintln!(
                                    "warning: could not parse result ScVal — showing raw result"
                                );
                                (result_raw.clone(), None)
                            }
                        }
                    } else {
                        (result_raw.clone(), None)
                    };

                    // Format events
                    let events_json: Vec<String> =
                        resp.events.iter().map(|e| e.to_string()).collect();

                    if fmt == OutputFormat::Json {
                        // Build JSON: always include raw result
                        let mut json_obj = serde_json::json!({
                            "contract": resolved_contract.contract_id,
                            "function": function,
                            "result": result_display,
                            "events": events_json,
                        });
                        if let Some(alias) = &resolved_contract.alias {
                            json_obj["alias"] = serde_json::json!(alias);
                        }

                        // If ABI was used and decoding succeeded, include decoded info
                        if let Some(decoded) = &result_decoded {
                            json_obj["result_raw"] = serde_json::json!(result_raw);
                            json_obj["decoded"] = serde_json::json!({
                                "raw": decoded.raw,
                                "label": decoded.label,
                                "matched_type": decoded.matched_type,
                                "fields": decoded.fields,
                            });
                        }

                        println!("{}", serde_json::to_string(&json_obj)?);
                    } else {
                        // Pretty output
                        println!(
                            "Contract:  {}",
                            format_contract_display(
                                &resolved_contract.contract_id,
                                resolved_contract.alias.as_deref()
                            )
                        );
                        println!("Function:  {}", function);
                        println!("Result:    {}", result_display);

                        if !events_json.is_empty() {
                            println!("Events:");
                            for ev in &events_json {
                                println!("  {}", ev);
                            }
                        }
                    }
                }
                Err(e) => return Err(format!("RPC simulation failed: {e}").into()),
            }
        }
        Commands::Invoke {
            contract_id,
            function,
            args,
            args_json,
            args_file,
            identity,
            format,
            no_wait,
            timeout,
            interval,
            build_only,
            net,
        } => {
            let fmt = parse_format_str(&format);

            // Validate the wait pair before any transaction is built or
            // submitted: `interval` must be non-zero and `timeout` must cover
            // at least one interval. A zero interval would spin the poll loop
            // without ever advancing; a timeout below one interval could never
            // observe a settled transaction.
            if !no_wait {
                if let Err(msg) = validate_poll_pair(timeout, interval) {
                    eprintln!("Error: {msg}");
                    process::exit(2);
                }
            }

            // Parse arguments first so a malformed --args-file fails
            // before any transaction is built or submitted (#509).
            let parsed_args = assemble_call_args(&args, &args_json, &args_file)?;

            // 1. Resolve network (mutating operation → mainnet safety guard).
            let network_config = resolve_network_config(
                net.rpc_url.clone(),
                net.network_passphrase.clone(),
                net.network_profile.clone(),
            )?;
            let network_is_explicit =
                network_is_explicit(&net.rpc_url, &net.network_passphrase, &net.network_profile);
            if let Err(e) = sdkt_core::guard_mutating_network(&network_config, network_is_explicit)
            {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
            let network_key = deployment_network_key(&net, &network_config.passphrase);
            let resolved_contract = resolve_contract_ref(&contract_id, &network_key)?;
            let network = match network_config.passphrase.as_str() {
                "Public Global Stellar Network ; September 2015" => Network::Mainnet,
                "Test SDF Future Network ; October 2022" => Network::Futurenet,
                other => Network::Custom(other.to_string()),
            };

            // 2. Load the signing identity (keystore; no secret on argv). The
            //    `--identity` flag defaults to the reserved "default" sentinel,
            //    which resolves to the configured default identity.
            let identity_store = sdkt_storage::IdentityStore::new()
                .map_err(|e| format!("Failed to access identity store: {e}"))?;
            let identity_obj = identity_store
                .resolve_signing_identity(&identity)
                .map_err(|e| format!("Failed to resolve signing identity: {e}"))?;
            let signing_key = identity_store
                .load_signing_key(&identity_obj.name)
                .map_err(|e| {
                    format!(
                        "Failed to load signing key for '{}': {e}",
                        identity_obj.name
                    )
                })?;
            let signer = Ed25519Signer::from_seed(&signing_key.to_bytes());

            // 3. Arguments were parsed (strict) before step 1 above.

            let params = InvokeTransactionParams {
                source_account: identity_obj.public_key.clone(),
                sequence: 0, // fetched by invoke_contract from the network
                fee: 0,      // computed from simulation inside invoke_contract
                contract_id: resolved_contract.contract_id.clone(),
                function: function.clone(),
                args: parsed_args,
                memo: None,
            };

            let client = SorobanRpcClient::from_config(&network_config);
            let poll = sdkt_rpc::PollConfig {
                timeout: Duration::from_secs(timeout),
                interval: Duration::from_secs(interval),
            };

            // `--build-only`: stop after the envelope is built and signed. Nothing
            // is submitted, so the prepared envelope can be inspected (or handed to
            // `sdkt tx validate` / `sdkt tx submit`) without a signed transaction
            // ever reaching the network from this path.
            if build_only {
                match sdkt_rpc::build_invoke_envelope(&client, &params, &signer, network).await {
                    Ok(res) => {
                        if fmt == OutputFormat::Json {
                            let mut json_obj = serde_json::json!({
                                "envelopeXdr": res.envelope_xdr,
                                "fee": res.fee,
                                "sequence": res.sequence,
                                "contractId": res.contract_id,
                                "function": res.function,
                                "submitted": false,
                            });
                            if let Some(alias) = &resolved_contract.alias {
                                json_obj["alias"] = serde_json::json!(alias);
                            }
                            println!("{}", json_obj);
                        } else {
                            println!("Transaction Envelope (NOT submitted):");
                            println!(
                                "  Contract: {}",
                                format_contract_display(
                                    &res.contract_id,
                                    resolved_contract.alias.as_deref()
                                )
                            );
                            println!("  Function: {}", res.function);
                            println!("  Fee:      {} stroops", res.fee);
                            println!("  Sequence: {}", res.sequence);
                            println!("{}", res.envelope_xdr);
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("Error building invoke transaction: {}", e);
                        process::exit(1);
                    }
                }
            }

            match sdkt_rpc::invoke_contract(&client, &params, &signer, network, &poll, !no_wait)
                .await
            {
                Ok(res) => {
                    if fmt == OutputFormat::Json {
                        let mut json = serde_json::json!({
                            "hash": res.hash,
                            "status": res.status,
                            "contractId": res.contract_id,
                            "function": res.function,
                            "fee": res.fee,
                            "resultXdr": res.result_xdr,
                            "errorCode": res.error_code,
                            "errorResultXdr": res.error_result_xdr,
                            "diagnosticEvents": res.diagnostic_events,
                        });
                        if !res.events.is_empty() {
                            json["events"] = serde_json::json!(res.events);
                        }
                        if let Some(alias) = &resolved_contract.alias {
                            json["alias"] = serde_json::json!(alias);
                        }
                        println!("{}", json);
                    } else {
                        println!("Invocation Result:");
                        println!(
                            "  Contract: {}",
                            format_contract_display(
                                &res.contract_id,
                                resolved_contract.alias.as_deref()
                            )
                        );
                        println!("  Function: {}", res.function);
                        println!("  Hash:     {}", res.hash);
                        println!("  Status:   {}", res.status);
                        println!("  Fee:      {} stroops", res.fee);
                        if let Some(ledger) = &res.result_xdr {
                            println!("  Result XDR: {}", ledger);
                        }
                        if !res.events.is_empty() {
                            println!("  Events:");
                            for event in &res.events {
                                println!("    {}", event);
                            }
                        }
                        if let Some(code) = &res.error_code {
                            println!("  Error:    {}", code);
                        }
                        if let Some(xdr) = &res.error_result_xdr {
                            println!("  Error Result XDR: {}", xdr);
                        }
                        for ev in &res.diagnostic_events {
                            println!("  Diagnostic: {}", ev);
                        }
                    }
                    if res.status != "SUCCESS" && !(no_wait && res.status == "PENDING") {
                        process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Error invoking contract: {}", e);
                    process::exit(1);
                }
            }
        }
        Commands::Run {
            scenario,
            dry_run,
            format,
            timeout,
            interval,
            net,
        } => match commands::run::run_scenario(scenario, dry_run, &format, timeout, interval, &net)
            .await
        {
            Ok(_) => {}
            Err(commands::run::RunCliError::StepFailed {
                step_id: _,
                message,
                report: _,
            }) => {
                eprintln!("Error: {message}");
                process::exit(1);
            }
            Err(commands::run::RunCliError::Usage(message)) => {
                eprintln!("Error: {message}");
                process::exit(2);
            }
        },
        Commands::Lock { action } => match action {
            LockCommand::Generate { format } => {
                let fmt = parse_format_str(&format);
                let config = load_config();
                match sdkt_core::lock::generate_lock(Path::new("."), &config) {
                    Ok(lock) => match sdkt_core::lock::write_lock(Path::new("."), &lock) {
                        Ok(path) => {
                            if fmt != OutputFormat::Json {
                                println!("✓ Wrote {}", path.display());
                                println!("{}", sdkt_core::lock::lock_to_toml(&lock).unwrap());
                            } else {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&serde_json::json!({
                                        "lock_file": path.display().to_string(),
                                        "version": lock.version,
                                        "deploy_order": lock.deploy_order,
                                        "contracts": lock.contracts,
                                    }))
                                    .unwrap()
                                );
                            }
                        }
                        Err(e) => {
                            eprintln!("Error generating lock: {}", e);
                            std::process::exit(1);
                        }
                    },
                    Err(e) => {
                        eprintln!("Error generating lock: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            LockCommand::Verify { format } => {
                let fmt = parse_format_str(&format);
                let config = load_config();
                let base = Path::new(".");
                let report = sdkt_core::lock::verify_lock(base, &config);
                let dep_report = sdkt_core::lock::verify_dependencies(base, &config);
                if fmt != OutputFormat::Json {
                    // --- Contract artifact verification (existing behavior) ---
                    if let Some(error) = &report.error {
                        // Present but unparseable is its own condition, never the
                        // absent case. The wording matches `sdkt lock show`.
                        println!("⚠ Corrupt sdkt.lock: {}", error);
                    } else if report.present {
                        if report.consistent {
                            println!("✓ sdkt.lock is consistent with current artifacts");
                        } else {
                            if !report.mismatched.is_empty() {
                                println!(
                                    "⚠ sdkt.lock drift — artifact hash changed for: {}",
                                    report.mismatched.join(", ")
                                );
                            }
                            if !report.missing_in_lock.is_empty() {
                                println!(
                                    "⚠ sdkt.lock missing entries for: {}",
                                    report.missing_in_lock.join(", ")
                                );
                            }
                        }
                    } else {
                        println!("⚠ No sdkt.lock found; run `sdkt build` to generate one");
                    }

                    // --- Package dependency verification () ---
                    if dep_report.present {
                        if dep_report.consistent {
                            println!("✓ package dependencies verified");
                        } else {
                            for m in &dep_report.mismatches {
                                println!(
                                    "⚠ dependency '{}' drift ({:?}): {}",
                                    m.name, m.kind, m.detail
                                );
                            }
                        }
                    } else if dep_report.error.is_some() {
                        // Already reported above by the contract section; a
                        // corrupt lock is not an "absent" dependency state.
                    } else if !config.dependencies.is_empty() {
                        println!("⚠ No sdkt.lock present; package dependencies unverified");
                        for m in &dep_report.mismatches {
                            println!(
                                "⚠ dependency '{}' not locked ({:?}): {}",
                                m.name, m.kind, m.detail
                            );
                        }
                    }
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "present": report.present,
                            "consistent": report.consistent,
                            "mismatched": report.mismatched,
                            "missing_in_lock": report.missing_in_lock,
                            "error": report.error,
                            "dependencies": {
                                "present": dep_report.present,
                                "consistent": dep_report.consistent,
                                "checked": dep_report.checked,
                                "error": dep_report.error,
                                "mismatches": dep_report.mismatches.iter().map(|m| serde_json::json!({
                                    "name": m.name,
                                    "kind": format!("{:?}", m.kind),
                                    "detail": m.detail,
                                })).collect::<Vec<_>>(),
                            },
                        }))
                        .unwrap()
                    );
                }
                if report.error.is_some() || dep_report.error.is_some() {
                    // A corrupt lock is a broken build input: a verification
                    // command must not report it as a clean result (exit 1).
                    std::process::exit(1);
                }
            }
            LockCommand::Show { format } => {
                let fmt = parse_format_str(&format);
                match sdkt_core::lock::read_lock(Path::new(".")) {
                    Ok(lock) => {
                        if fmt != OutputFormat::Json {
                            println!("{}", sdkt_core::lock::lock_to_toml(&lock).unwrap());
                        } else {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "version": lock.version,
                                    "deploy_order": lock.deploy_order,
                                    "contracts": lock.contracts,
                                }))
                                .unwrap()
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("Error reading lock: {}", e);
                        std::process::exit(1);
                    }
                }
            }
        },
        Commands::Config { action } => match action {
            ConfigCommand::Validate { format } => {
                let fmt = parse_format_str(&format);
                run_config_validate(fmt);
            }
        },
        Commands::Package { action } => match action {
            PackageCommand::Validate { format } => {
                let fmt = parse_format_str(&format);
                let config = load_config();
                let base = Path::new(".");
                let result = sdkt_core::package::validate_manifest(base, &config);
                if let Some(pkg) = &config.package {
                    if fmt != OutputFormat::Json {
                        println!("Package: {}", pkg.name.as_deref().unwrap_or("(unnamed)"));
                        println!("Version: {}", pkg.version.as_deref().unwrap_or("(none)"));
                        if let Some(d) = &pkg.description {
                            println!("Description: {}", d);
                        }
                        println!("Dependencies: {}", config.dependencies.len());
                    }
                } else if fmt != OutputFormat::Json {
                    println!("No [package] section present.");
                }
                match result {
                    Ok(()) => {
                        if fmt != OutputFormat::Json {
                            println!("Package manifest is valid");
                        } else {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({ "valid": true }))
                                    .unwrap()
                            );
                        }
                    }
                    Err(e) => {
                        if fmt != OutputFormat::Json {
                            eprintln!("Package validation failed: {}", e);
                        } else {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(
                                    &serde_json::json!({ "valid": false, "error": e.to_string() })
                                )
                                .unwrap()
                            );
                        }
                        std::process::exit(1);
                    }
                }
            }
            PackageCommand::Fetch { format, force } => {
                let fmt = parse_format_str(&format);
                let config = load_config();
                // Validation first, so a malformed manifest never triggers a fetch.
                let base = Path::new(".");
                if let Err(e) = sdkt_core::package::validate_manifest(base, &config) {
                    eprintln!("Package validation failed: {}", e);
                    std::process::exit(1);
                }

                // Deterministic cache at `.sdkt-cache` (workspace-local).
                // Use an absolute path so `git clone <url> <checkout>` is not
                // resolved relative to the fetcher's working dir (which would
                // double the path). Fall back to the relative form only if the
                // current dir cannot be resolved.
                let cache = std::env::current_dir()
                    .map(|c| c.join(".sdkt-cache"))
                    .unwrap_or_else(|_| std::path::PathBuf::from(".sdkt-cache"));
                let fetcher = sdkt_core::fetch::GitFetcher::new(cache);

                // A present-but-unparseable sdkt.lock must never be silently
                // replaced with an empty one: that would wipe the contract
                // entries and deploy order it holds (#316). Refuse before
                // fetching anything, leaving the file byte-identical. This
                // matches `sdkt lock show`, which already reports the same
                // file as a parse error (the lock-verify inconsistency was
                // related, separate work, fixed under #317).
                let existing_lock = if base.join(sdkt_core::lock::LOCK_FILE_NAME).exists() {
                    match sdkt_core::lock::read_lock(base) {
                        Ok(lock) => Some(lock),
                        Err(e) => {
                            eprintln!(
                                "Error: refusing to fetch: existing {} could not be parsed ({e}); \
                                 fix or remove it first — it has not been modified.",
                                sdkt_core::lock::LOCK_FILE_NAME
                            );
                            std::process::exit(1);
                        }
                    }
                } else {
                    None
                };

                if config.dependencies.is_empty() {
                    if fmt == OutputFormat::Json {
                        // Same shape as the non-empty success path, so a
                        // successful `--format json` call always prints a
                        // parseable JSON document (#318).
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "fetched": Vec::<serde_json::Value>::new()
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("No dependencies to fetch.");
                    }
                    return Ok(());
                }

                let mut fetched = Vec::new();
                for (name, dep) in &config.dependencies {
                    let outcome = if dep.git.is_some() {
                        fetcher.fetch(name, dep, force)
                    } else {
                        sdkt_core::fetch::PathResolver.fetch(name, dep, force)
                    };
                    match outcome {
                        Ok(o) => {
                            fetched.push(o);
                        }
                        Err(e) => {
                            eprintln!("Failed to fetch '{}': {}", name, e);
                            std::process::exit(1);
                        }
                    }
                }

                // — record resolved dependency state into sdkt.lock so
                // `sdkt lock verify` can enforce reproducibility offline. We
                // update the lock in place (preserving contract artifacts) when
                // one already exists; otherwise we generate a fresh lock.
                {
                    use sdkt_core::lock::LockFile;
                    // Reuse the lock parsed (and validated) above so its
                    // contracts/deploy_order survive; only a genuinely
                    // absent lock starts empty.
                    let mut lock = existing_lock.unwrap_or_else(|| LockFile {
                        version: sdkt_core::lock::LOCK_VERSION,
                        deploy_order: vec![],
                        contracts: vec![],
                        dependencies: vec![],
                    });
                    // Single source of truth shared with `sdkt package update`.
                    lock.dependencies =
                        sdkt_core::lock::lock_dependencies_resolved(base, &config, &fetched);
                    if let Err(e) = sdkt_core::lock::write_lock(base, &lock) {
                        eprintln!("Warning: could not write sdkt.lock: {}", e);
                    }
                }

                if fmt != OutputFormat::Json {
                    for o in &fetched {
                        let rev = if o.resolved_rev.is_empty() {
                            "(local)".to_string()
                        } else {
                            o.resolved_rev.chars().take(12).collect()
                        };
                        println!(
                            "Fetched '{}' -> {} @ {}",
                            o.name,
                            o.local_path.display(),
                            rev
                        );
                    }
                    println!("Fetched {} dependenc(y/ies).", fetched.len());
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "fetched": fetched
                                .iter()
                                .map(|o| serde_json::json!({
                                    "name": o.name,
                                    "local_path": o.local_path.display().to_string(),
                                    "resolved_rev": o.resolved_rev,
                                    "already_present": o.already_present,
                                }))
                                .collect::<Vec<_>>()
                        }))
                        .unwrap()
                    );
                }
            }
            PackageCommand::Update {
                format,
                check,
                dry_run,
            } => {
                let fmt = parse_format_str(&format);
                let config = load_config();
                let base = Path::new(".");

                // Build the update plan (read-only: resolves available commits via
                // git ls-remote; never fetches, never writes the lock).
                let plan = match sdkt_core::sync::plan_updates(base, &config) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        std::process::exit(1);
                    }
                };

                if fmt == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "checked": plan.checked,
                            "updated": plan.updated,
                            "unchanged": plan.unchanged,
                            "changes": plan.changes.iter().map(|c| serde_json::json!({
                                "name": c.name,
                                "source": c.source,
                                "status": format!("{:?}", c.status),
                                "old_commit": c.old_commit,
                                "new_commit": c.new_commit,
                                "detail": c.detail,
                            })).collect::<Vec<_>>(),
                        }))
                        .unwrap()
                    );
                } else if check {
                    // --check: report available updates only; exit 0 (errors are
                    // listed, but a non-zero exit is reserved for hard failures
                    // which already surfaced above via process::exit).
                    println!("Checking dependencies...");
                    let mut available = 0;
                    for c in &plan.changes {
                        match c.status {
                            sdkt_core::sync::UpdateStatus::Updated => {
                                available += 1;
                                println!("↑ {} has an update", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Pinned => {
                                println!("✓ {} pinned (rev)", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Constraint => {
                                println!("⚠ {} constraint unsatisfied", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Error => {
                                println!("✗ {} error: {}", c.name, c.detail);
                            }
                            _ => {
                                println!("✓ {} unchanged", c.name);
                            }
                        }
                    }
                    if available > 0 {
                        println!(
                            "{} update(s) available. Run `sdkt package update`.",
                            available
                        );
                    } else {
                        println!("All dependencies up to date.");
                    }
                } else if dry_run {
                    // --dry-run: preview the changes without modifying anything.
                    let mut would = 0;
                    println!("Would update:");
                    for c in &plan.changes {
                        if c.status == sdkt_core::sync::UpdateStatus::Updated {
                            would += 1;
                            let old = &c.old_commit;
                            let new = &c.new_commit;
                            println!("  {}", c.name);
                            println!(
                                "    old commit: {}",
                                if old.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    old.chars().take(12).collect()
                                }
                            );
                            println!(
                                "    new commit: {}",
                                if new.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    new.chars().take(12).collect()
                                }
                            );
                        } else if c.status == sdkt_core::sync::UpdateStatus::Pinned {
                            println!("  {} (pinned, skip)", c.name);
                        } else if c.status == sdkt_core::sync::UpdateStatus::Constraint {
                            println!("  {} (constraint unsatisfied, skip)", c.name);
                        } else if c.status == sdkt_core::sync::UpdateStatus::Error {
                            println!("  {} (error: {})", c.name, c.detail);
                        } else {
                            println!("  {} (unchanged)", c.name);
                        }
                    }
                    if would > 0 {
                        println!("Lock would change.");
                    } else {
                        println!("Nothing to change.");
                    }
                } else {
                    // Real apply: refresh cache + rewrite lock (the plan is already
                    // computed; apply_updates performs the actual fetch).
                    let report = match sdkt_core::sync::apply_updates(base, &config) {
                        Ok((r, _lock)) => r,
                        Err(e) => {
                            eprintln!("Error updating dependencies: {}", e);
                            std::process::exit(1);
                        }
                    };
                    println!("Checking dependencies...");
                    for c in &report.changes {
                        match c.status {
                            sdkt_core::sync::UpdateStatus::Updated => {
                                println!("↑ {} updated", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Pinned => {
                                println!("✓ {} pinned (rev)", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Constraint => {
                                println!("⚠ {} constraint unsatisfied", c.name);
                            }
                            sdkt_core::sync::UpdateStatus::Error => {
                                println!("✗ {} error: {}", c.name, c.detail);
                            }
                            _ => {
                                println!("✓ {} unchanged", c.name);
                            }
                        }
                    }
                    if report.updated > 0 {
                        println!("Updated:");
                        println!("{} dependency", report.updated);
                        println!("Lock refreshed.");
                    } else {
                        println!("Nothing to update.");
                    }
                }
            }
            PackageCommand::Pack { out, format } => {
                let base = Path::new(".");
                let out_dir = Path::new(&out);
                std::fs::create_dir_all(out_dir).unwrap_or_else(|e| {
                    eprintln!("Error creating output dir {}: {}", out_dir.display(), e);
                    std::process::exit(1);
                });
                match sdkt_core::package::pack(base, out_dir, &format) {
                    Ok(bundle) => {
                        println!("Packed {} v{}", bundle.name, bundle.version);
                        println!("  format:  {}", bundle.format);
                        println!("  artifact: {}", bundle.out_path);
                        println!("  lock sha256: {}", bundle.lock_sha256);
                        println!("  dependencies bundled: {}", bundle.entries.len());
                    }
                    Err(e) => {
                        eprintln!("Error packing package: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            PackageCommand::Unpack {
                artifact,
                dest,
                verify,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let artifact_path = Path::new(&artifact);
                let tree = match sdkt_core::package::unpack(artifact_path, Path::new(&dest)) {
                    Ok(tree) => tree,
                    Err(e) => {
                        eprintln!("Error unpacking package bundle: {}", e);
                        std::process::exit(1);
                    }
                };
                let descriptor_path = tree.join("package.json");
                let bundle = match sdkt_core::package::read_bundle_descriptor(&descriptor_path) {
                    Ok(bundle) => bundle,
                    Err(e) => {
                        eprintln!(
                            "Error reading bundle descriptor (is this a `sdkt package pack` artifact?): {}",
                            e
                        );
                        std::process::exit(1);
                    }
                };
                let verified = if verify {
                    match sdkt_core::package::verify_bundle_equivalence(&tree, &bundle) {
                        Ok(ok) => Some(ok),
                        Err(e) => {
                            eprintln!("Error verifying bundle: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    None
                };
                print_bundle_result(
                    fmt,
                    &bundle,
                    &tree,
                    Some(artifact_path),
                    &descriptor_path,
                    verified,
                );
                if verified == Some(false) {
                    eprintln!(
                        "Error: bundle verification failed: the unpacked tree does not reproduce the descriptor's sdkt.lock sha256 / dependency integrity"
                    );
                    std::process::exit(1);
                }
            }
            PackageCommand::VerifyBundle {
                dir,
                descriptor,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let tree = Path::new(&dir);
                let descriptor_path = match &descriptor {
                    Some(d) => Path::new(d).to_path_buf(),
                    None => tree.join("package.json"),
                };
                let bundle = match sdkt_core::package::read_bundle_descriptor(&descriptor_path) {
                    Ok(bundle) => bundle,
                    Err(e) => {
                        eprintln!("Error reading bundle descriptor: {}", e);
                        std::process::exit(1);
                    }
                };
                let verified = match sdkt_core::package::verify_bundle_equivalence(tree, &bundle) {
                    Ok(ok) => ok,
                    Err(e) => {
                        eprintln!("Error verifying bundle: {}", e);
                        std::process::exit(1);
                    }
                };
                print_bundle_result(fmt, &bundle, tree, None, &descriptor_path, Some(verified));
                if !verified {
                    eprintln!(
                        "Error: bundle verification failed: the tree does not reproduce the descriptor's sdkt.lock sha256 / dependency integrity"
                    );
                    std::process::exit(1);
                }
            }
            PackageCommand::Publish { dry_run, broadcast } => {
                let base = Path::new(".");
                let config = load_config();
                // `--broadcast` is opt-in; defines no registry source, so it is
                // rejected (stays offline / dry-run only). No network is ever used.
                if broadcast {
                    eprintln!(
                        "Error: `--broadcast` requires a configured registry source; none is defined in packaging."
                    );
                    std::process::exit(1);
                }
                let _ = dry_run; // default true; readiness is always read-only here.
                match sdkt_core::package::publish_plan(base, &config) {
                    Ok(readiness) => {
                        println!("Publish readiness check:");
                        for (name, ok, detail) in &readiness.checks {
                            let mark = if *ok { "✓" } else { "✗" };
                            println!("  {} {} — {}", mark, name, detail);
                        }
                        if readiness.ready {
                            println!("Package is ready to publish (dry-run).");
                        } else {
                            eprintln!("Package is NOT ready to publish. Fix the issues above.");
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        eprintln!("Error evaluating publish readiness: {}", e);
                        std::process::exit(1);
                    }
                }
            }
        },
        Commands::Project { action, net } => match action {
            ProjectCommand::Add {
                alias,
                path,
                depends_on,
                ctor_arg,
                format,
            } => {
                let fmt = parse_format_str(&format);
                // Serialize concurrent `project add` runs: without a lock,
                // two overlapping invocations can both read the same
                // `.sdkt.toml` and the last rename silently drops the
                // other's entry. The lock is a sidecar file (never
                // `.sdkt.toml` itself, which the save replaces by rename),
                // acquired before the config is loaded and held through
                // validation and save; it is released when the guard drops
                // (or the process exits). The critical section is short,
                // so a contending run just waits briefly.
                let lock_path = Path::new(".sdkt.toml.lock");
                let lock_file = match fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(lock_path)
                {
                    Ok(f) => f,
                    Err(e) => {
                        eprintln!(
                            "Error: cannot open lock file {}: {}",
                            lock_path.display(),
                            e
                        );
                        process::exit(1);
                    }
                };
                let mut config_lock = fd_lock::RwLock::new(lock_file);
                let _config_guard = match config_lock.write() {
                    Ok(guard) => guard,
                    Err(e) => {
                        eprintln!("Error: cannot lock .sdkt.toml for writing: {e}");
                        process::exit(1);
                    }
                };
                // Missing file is fine (a minimal one is created); a
                // present-but-unparseable file is an error, never a silent
                // fallback to an empty config.
                let config = match DevKitConfig::from_file(".sdkt.toml") {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Error loading .sdkt.toml: {}", e);
                        process::exit(1);
                    }
                };
                let entry =
                    match validate_project_add(&alias, &path, &depends_on, &ctor_arg, &config) {
                        Ok(entry) => entry,
                        Err(msg) => {
                            eprintln!("Error: {}", msg);
                            process::exit(1);
                        }
                    };
                if let Err(e) =
                    save_project_contract(Path::new(".sdkt.toml"), &config, &alias, &entry)
                {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
                if fmt == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string(&serde_json::json!({
                            "status": "added",
                            "alias": alias,
                            "path": entry.path,
                            "depends_on": entry.depends_on,
                            "ctor_args": entry.ctor_args,
                        }))
                        .unwrap()
                    );
                } else {
                    println!("✓ Added contract '{alias}' to .sdkt.toml:");
                    println!("  path: {}", entry.path);
                    if !entry.depends_on.is_empty() {
                        println!("  depends_on: {}", entry.depends_on.join(", "));
                    }
                    if !entry.ctor_args.is_empty() {
                        println!("  ctor_args: {}", entry.ctor_args.join(", "));
                    }
                    println!();
                    println!("Next steps: sdkt build, then sdkt project deploy");
                }
            }
            ProjectCommand::Status { format, verify } => {
                let fmt = parse_format_str(&format);
                let network_config = match resolve_network_config(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                ) {
                    Ok(config) => config,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let network_key = sdkt_core::deployment::network_key(
                    if net.network_passphrase.is_some() {
                        None
                    } else {
                        net.network_profile.as_deref()
                    },
                    &network_config.passphrase,
                );
                let record_path = Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE);
                let record_file =
                    match sdkt_core::deployment::DeploymentRecordFile::read(record_path) {
                        Ok(file) => file,
                        Err(e) => {
                            eprintln!("Error: {}", e);
                            process::exit(1);
                        }
                    };
                let mut deployments: Vec<_> = record_file
                    .records_for(&network_key)
                    .into_iter()
                    .flat_map(|records| records.iter())
                    .collect();
                deployments.sort_by_key(|(alias, _)| *alias);

                if !verify {
                    if fmt == OutputFormat::Json {
                        let deployments: Vec<_> = deployments
                            .into_iter()
                            .map(|(alias, record)| {
                                serde_json::json!({
                                    "alias": alias,
                                    "contract_id": record.contract_id,
                                    "wasm_hash": record.wasm_hash,
                                    "network": record.network,
                                    "timestamp": record.timestamp,
                                    "salt": record.salt,
                                })
                            })
                            .collect();
                        let status = if deployments.is_empty() {
                            "no_deployments"
                        } else {
                            "deployed"
                        };
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "status": status,
                                "network": network_key,
                                "deployments": deployments,
                            }))
                            .unwrap()
                        );
                    } else if deployments.is_empty() {
                        println!("No deployments recorded for network '{}'.", network_key);
                    } else {
                        println!("Project deployment status (network: {}):", network_key);
                        for (alias, record) in deployments {
                            println!("  {}", alias);
                            println!("    Contract ID: {}", record.contract_id);
                            println!("    WASM hash:   {}", record.wasm_hash);
                            println!("    Recorded network: {}", record.network);
                            println!("    Timestamp:  {}", record.timestamp);
                            if let Some(salt) = &record.salt {
                                println!("    Salt:       {}", salt);
                            }
                        }
                    }
                } else if deployments.is_empty() {
                    if fmt == OutputFormat::Json {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "status": "no_deployments",
                                "network": network_key,
                                "deployments": [],
                                "summary": {
                                    "match": 0,
                                    "drift": 0,
                                    "missing": 0,
                                    "error": 0,
                                }
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("No deployments recorded for network '{}'.", network_key);
                    }
                } else {
                    let client = SorobanRpcClient::from_config(&network_config);
                    let mut match_count = 0usize;
                    let mut drift_count = 0usize;
                    let mut missing_count = 0usize;
                    let mut error_count = 0usize;

                    struct VerifiedStatusEntry<'a> {
                        alias: &'a str,
                        record: &'a sdkt_core::deployment::DeploymentRecord,
                        status: &'static str,
                        on_chain_hash: Option<String>,
                        error: Option<String>,
                    }

                    let mut verified_entries = Vec::with_capacity(deployments.len());

                    for (alias, record) in &deployments {
                        match sdkt_rpc::probe_deployed_executable(&client, &record.contract_id)
                            .await
                        {
                            Ok(probe) => {
                                if !probe.instance_found {
                                    missing_count += 1;
                                    verified_entries.push(VerifiedStatusEntry {
                                        alias,
                                        record,
                                        status: "MISSING",
                                        on_chain_hash: None,
                                        error: None,
                                    });
                                } else if let Some(live_hash) = probe.wasm_hash {
                                    if live_hash.eq_ignore_ascii_case(&record.wasm_hash) {
                                        match_count += 1;
                                        verified_entries.push(VerifiedStatusEntry {
                                            alias,
                                            record,
                                            status: "MATCH",
                                            on_chain_hash: Some(live_hash),
                                            error: None,
                                        });
                                    } else {
                                        drift_count += 1;
                                        verified_entries.push(VerifiedStatusEntry {
                                            alias,
                                            record,
                                            status: "DRIFT",
                                            on_chain_hash: Some(live_hash),
                                            error: None,
                                        });
                                    }
                                } else {
                                    error_count += 1;
                                    let err_msg = probe
                                        .resolve_error
                                        .or(probe.decode_error)
                                        .or(probe.error)
                                        .unwrap_or_else(|| {
                                            "contract instance has no WASM hash (e.g. StellarAsset)"
                                                .to_string()
                                        });
                                    verified_entries.push(VerifiedStatusEntry {
                                        alias,
                                        record,
                                        status: "ERROR",
                                        on_chain_hash: None,
                                        error: Some(err_msg),
                                    });
                                }
                            }
                            Err(sdkt_rpc::RpcError::ContractNotFound) => {
                                missing_count += 1;
                                verified_entries.push(VerifiedStatusEntry {
                                    alias,
                                    record,
                                    status: "MISSING",
                                    on_chain_hash: None,
                                    error: None,
                                });
                            }
                            Err(e) => {
                                error_count += 1;
                                verified_entries.push(VerifiedStatusEntry {
                                    alias,
                                    record,
                                    status: "ERROR",
                                    on_chain_hash: None,
                                    error: Some(e.to_string()),
                                });
                            }
                        }
                    }

                    if fmt == OutputFormat::Json {
                        let json_deployments: Vec<_> = verified_entries
                            .iter()
                            .map(|entry| {
                                let mut obj = serde_json::json!({
                                    "alias": entry.alias,
                                    "contract_id": entry.record.contract_id,
                                    "wasm_hash": entry.record.wasm_hash,
                                    "network": entry.record.network,
                                    "timestamp": entry.record.timestamp,
                                    "salt": entry.record.salt,
                                    "status": entry.status,
                                    "on_chain_wasm_hash": entry.on_chain_hash,
                                });
                                if let Some(err) = &entry.error {
                                    obj["error"] = serde_json::json!(err);
                                }
                                obj
                            })
                            .collect();

                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "status": "deployed",
                                "network": network_key,
                                "deployments": json_deployments,
                                "summary": {
                                    "match": match_count,
                                    "drift": drift_count,
                                    "missing": missing_count,
                                    "error": error_count,
                                }
                            }))
                            .unwrap()
                        );
                    } else {
                        for entry in &verified_entries {
                            match entry.status {
                                "MATCH" => {
                                    println!("{}: MATCH", entry.alias);
                                }
                                "DRIFT" => {
                                    let on_chain = entry.on_chain_hash.as_deref().unwrap_or("");
                                    println!(
                                        "{}: DRIFT (recorded: {}, on-chain: {})",
                                        entry.alias, entry.record.wasm_hash, on_chain
                                    );
                                }
                                "MISSING" => {
                                    println!("{}: MISSING", entry.alias);
                                }
                                "ERROR" => {
                                    if let Some(err) = &entry.error {
                                        let clean_err = err.replace('\n', " ");
                                        println!("{}: ERROR ({})", entry.alias, clean_err);
                                    } else {
                                        println!("{}: ERROR", entry.alias);
                                    }
                                }
                                _ => unreachable!(),
                            }
                        }
                    }

                    if drift_count > 0 || missing_count > 0 || error_count > 0 {
                        process::exit(1);
                    }
                }
            }
            ProjectCommand::Health { fail_on, format } => {
                let fmt = parse_format_str(&format);

                let threshold = match fail_on.to_lowercase().replace('-', "_").as_str() {
                    "critical" => HealthFailOn::Critical,
                    "at_risk" => HealthFailOn::AtRisk,
                    other => {
                        eprintln!(
                            "Error: invalid --fail-on value '{}'. Use 'at_risk' or 'critical'.",
                            other
                        );
                        process::exit(2);
                    }
                };

                let network_config = match resolve_network_config(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                ) {
                    Ok(config) => config,
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                };
                let network_key = sdkt_core::deployment::network_key(
                    if net.network_passphrase.is_some() {
                        None
                    } else {
                        net.network_profile.as_deref()
                    },
                    &network_config.passphrase,
                );
                let record_path = Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE);
                let record_file =
                    match sdkt_core::deployment::DeploymentRecordFile::read(record_path) {
                        Ok(file) => file,
                        Err(e) => {
                            eprintln!("Error: {}", e);
                            process::exit(1);
                        }
                    };
                let mut deployments: Vec<_> = record_file
                    .records_for(&network_key)
                    .into_iter()
                    .flat_map(|records| records.iter())
                    .collect();
                deployments.sort_by_key(|(alias, _)| *alias);

                if deployments.is_empty() {
                    if fmt == OutputFormat::Json {
                        let empty_rollup = serde_json::json!({
                            "network": network_key,
                            "summary": {
                                "healthy": 0,
                                "at_risk": 0,
                                "critical": 0,
                                "not_found": 0,
                                "error": 0,
                                "total": 0,
                            },
                            "contracts": [],
                            "deployments": [],
                            "reports": [],
                        });
                        println!("{}", serde_json::to_string(&empty_rollup).unwrap());
                    } else {
                        println!("No deployments recorded for network '{}'.", network_key);
                    }
                    return Ok(());
                }

                let client = SorobanRpcClient::from_config(&network_config);

                let mut items = Vec::with_capacity(deployments.len());
                let mut healthy_count = 0;
                let mut at_risk_count = 0;
                let mut critical_count = 0;
                let mut not_found_count = 0;
                let mut error_count = 0;

                for (alias, record) in &deployments {
                    match contract_health(&client, &record.contract_id, None, &network_key).await {
                        Ok(report) => {
                            let h = report.health.clone();
                            match h.as_str() {
                                "critical" => critical_count += 1,
                                "at_risk" => at_risk_count += 1,
                                "healthy" => healthy_count += 1,
                                _ => {}
                            }
                            let min_ttl = report.storage.ttl.as_ref().map(|t| t.minimum_ttl);
                            let expiring = report
                                .storage
                                .ttl
                                .as_ref()
                                .map(|t| t.expiring_entries_count);
                            let short_hash = format_short_hash(&report.on_chain_wasm_hash);

                            items.push(ProjectHealthRow {
                                alias: (*alias).clone(),
                                contract_id: record.contract_id.clone(),
                                network: network_key.clone(),
                                health: h.clone(),
                                verdict: h,
                                verified: report.verified,
                                minimum_ttl: min_ttl,
                                expiring_entries_count: expiring,
                                on_chain_wasm_hash: Some(report.on_chain_wasm_hash.clone()),
                                short_wasm_hash: Some(short_hash),
                                storage: Some(report.storage.clone()),
                                reasons: report.reasons.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(e) => {
                            let is_not_found =
                                e.contains("not found on") || e.contains("Contract not found");
                            let verdict = if is_not_found {
                                not_found_count += 1;
                                "not_found".to_string()
                            } else {
                                error_count += 1;
                                "error".to_string()
                            };

                            items.push(ProjectHealthRow {
                                alias: (*alias).clone(),
                                contract_id: record.contract_id.clone(),
                                network: network_key.clone(),
                                health: verdict.clone(),
                                verdict,
                                verified: None,
                                minimum_ttl: None,
                                expiring_entries_count: None,
                                on_chain_wasm_hash: None,
                                short_wasm_hash: None,
                                storage: None,
                                reasons: vec![],
                                report: None,
                                error: Some(e),
                            });
                        }
                    }
                }

                sort_project_health_rows(&mut items);

                if fmt == OutputFormat::Json {
                    let rollup = serde_json::json!({
                        "network": network_key,
                        "summary": {
                            "healthy": healthy_count,
                            "at_risk": at_risk_count,
                            "critical": critical_count,
                            "not_found": not_found_count,
                            "error": error_count,
                            "total": items.len(),
                        },
                        "contracts": items,
                        "deployments": items,
                        "reports": items,
                    });
                    println!("{}", serde_json::to_string(&rollup).unwrap());
                } else {
                    println!("Project health rollup (network: {}):", network_key);
                    let w_alias = items
                        .iter()
                        .map(|r| r.alias.len())
                        .max()
                        .unwrap_or(5)
                        .max(5);
                    let w_contract_id = items
                        .iter()
                        .map(|r| r.contract_id.len())
                        .max()
                        .unwrap_or(11)
                        .max(11);
                    let w_health = items
                        .iter()
                        .map(|r| r.health.len())
                        .max()
                        .unwrap_or(6)
                        .max(6);
                    let w_min_ttl = items
                        .iter()
                        .map(|r| r.minimum_ttl.map(|v| v.to_string().len()).unwrap_or(1))
                        .max()
                        .unwrap_or(7)
                        .max(7);
                    let w_expiring = items
                        .iter()
                        .map(|r| {
                            r.expiring_entries_count
                                .map(|v| v.to_string().len())
                                .unwrap_or(1)
                        })
                        .max()
                        .unwrap_or(8)
                        .max(8);
                    let w_wasm_hash = items
                        .iter()
                        .map(|r| r.short_wasm_hash.as_ref().map(|s| s.len()).unwrap_or(1))
                        .max()
                        .unwrap_or(9)
                        .max(9);

                    println!(
                        "{:<w_alias$}  {:<w_contract_id$}  {:<w_health$}  {:>w_min_ttl$}  {:>w_expiring$}  {:<w_wasm_hash$}",
                        "ALIAS", "CONTRACT ID", "HEALTH", "MIN TTL", "EXPIRING", "WASM HASH"
                    );
                    for item in &items {
                        let min_ttl_str = item
                            .minimum_ttl
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".to_string());
                        let expiring_str = item
                            .expiring_entries_count
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".to_string());
                        let short_hash_str = item.short_wasm_hash.as_deref().unwrap_or("-");
                        println!(
                            "{:<w_alias$}  {:<w_contract_id$}  {:<w_health$}  {:>w_min_ttl$}  {:>w_expiring$}  {:<w_wasm_hash$}",
                            item.alias,
                            item.contract_id,
                            item.health,
                            min_ttl_str,
                            expiring_str,
                            short_hash_str
                        );
                    }
                }

                if evaluate_health_rollup_failure(&items, threshold) {
                    process::exit(1);
                }
            }
            ProjectCommand::Deploy {
                salt,
                skip_deployed,
                dry_run,
                identity,
                timeout,
                interval,
                no_verify,
                release_assurance,
                format,
            } => {
                let fmt = parse_format_str(&format);
                // Validate the polling pair before any network or identity work
                // (fail fast): `--interval 0` must be rejected before deployment.
                if let Err(msg) = validate_poll_pair(timeout, interval) {
                    eprintln!("Error: {msg}");
                    process::exit(2);
                }
                // Validate the salt before any network or identity work (fail fast).
                let salt_bytes = salt.as_deref().map(parse_salt_hex).transpose()?;
                let config = load_config();

                // Dry run branches before any signing key is loaded, before
                // the mutating RPC client is built, and before any record is
                // touched: the plan path only reads the identity's public key
                // and (with --skip-deployed) read-only ledger entries.
                if dry_run {
                    if let Err(e) = project_deploy_dry_run(
                        &config,
                        salt_bytes,
                        skip_deployed,
                        &identity,
                        &net,
                        fmt,
                    )
                    .await
                    {
                        eprintln!("Error: {}", e);
                        process::exit(1);
                    }
                    return Ok(());
                }

                // 4.1 — advisory lock check. If an `sdkt.lock` exists, warn
                // (non-fatally) when it has drifted from the current artifacts.
                // This never blocks deployment; it simply surfaces a stale-lock
                // signal so operators can re-run `sdkt build` if needed.
                let lock_report = sdkt_core::lock::verify_lock(Path::new("."), &config);
                if lock_report.present && !lock_report.consistent && fmt != OutputFormat::Json {
                    eprintln!("⚠ Warning: sdkt.lock is stale — run `sdkt build` to refresh it.");
                }

                let client = resolve_rpc_client_mutating(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                );

                // Resolve the effective network once so the record-file scope
                // and the signed network match the same passphrase.
                let network_config = resolve_network_config(
                    net.rpc_url.clone(),
                    net.network_passphrase.clone(),
                    net.network_profile.clone(),
                )?;

                // Determine network from passphrase
                let network = match network_config.passphrase.as_str() {
                    "Test SDF Network ; September 2015" => sdkt_xdr::sign::Network::Testnet,
                    "Public Global Stellar Network ; September 2015" => {
                        sdkt_xdr::sign::Network::Mainnet
                    }
                    "Test SDF Future Network ; October 2022" => sdkt_xdr::sign::Network::Futurenet,
                    other => sdkt_xdr::sign::Network::Custom(other.to_string()),
                };

                // Per-network scope for the deployment record. When
                // --network-passphrase is explicitly set it overrides whatever
                // profile was resolved, so the record key must be derived from
                // the resolved passphrase rather than the profile name.
                // Otherwise use the profile name (if any) for a stable,
                // human-readable key.
                let network_key = sdkt_core::deployment::network_key(
                    if net.network_passphrase.is_some() {
                        None
                    } else {
                        net.network_profile.as_deref()
                    },
                    &network_config.passphrase,
                );
                let record_path = Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE);
                let mut record_file =
                    match sdkt_core::deployment::DeploymentRecordFile::read(record_path) {
                        Ok(file) => file,
                        Err(e) => {
                            eprintln!("Error: {}", e);
                            process::exit(1);
                        }
                    };

                // Resolve and validate the selected identity before entering
                // the deployment loop. This ensures an unknown --identity fails
                // immediately — even when --skip-deployed would skip every
                // contract — and avoids a redundant store lookup per iteration.
                let identity_store = sdkt_storage::IdentityStore::new()
                    .map_err(|e| format!("Failed to access identity store: {}", e))?;
                let identity_obj = identity_store
                    .resolve_signing_identity(&identity)
                    .map_err(|e| format!("Failed to resolve signing identity: {}", e))?;
                let signing_key = identity_store
                    .load_signing_key(&identity_obj.name)
                    .map_err(|e| format!("Failed to load signing key: {}", e))?;
                let signer = sdkt_xdr::sign::Ed25519Signer::from_seed(&signing_key.to_bytes());
                let source_account = identity_obj.public_key.clone();

                // Write the record file and return whether it succeeded.
                // On failure, print the contract_id so the operator can
                // recover without repeating the deployment.
                let persist_records =
                    |record_file: &sdkt_core::deployment::DeploymentRecordFile,
                     contract_id: Option<&str>|
                     -> bool {
                        match record_file.write(record_path) {
                            Ok(()) => true,
                            Err(e) => {
                                if let Some(id) = contract_id {
                                    eprintln!(
                                    "✗ Failed to write deployment record: {e}\n  \
                                     Contract ID: {id} — save this value to recover without re-deploying."
                                );
                                } else {
                                    eprintln!("✗ Failed to write deployment record: {e}");
                                }
                                false
                            }
                        }
                    };

                match sdkt_core::project::resolve_project(&config) {
                    Ok(resolved) => {
                        // Contracts skipped via --skip-deployed (existing on-chain
                        // record) count toward the resolved total for reporting.
                        let total_planned = resolved.len();

                        if fmt != OutputFormat::Json {
                            println!(
                                "✓ Project dependency graph resolved. Deploying {} contract(s).",
                                total_planned
                            );
                        }

                        let mut results = std::collections::HashMap::new();
                        let mut failure: Option<String> = None;
                        // Post-deploy verification outcomes (#89), one entry
                        // per contract deployed in this run (contracts skipped
                        // via --skip-deployed are not re-verified and absent).
                        let mut verifications: std::collections::HashMap<
                            String,
                            DeployVerification,
                        > = std::collections::HashMap::new();
                        let mut verification_failed = false;
                        let network_name = verification_network_name(
                            net.network_profile.as_deref(),
                            &network_config.passphrase,
                        );

                        // Partition contracts after --skip-deployed filtering so
                        // --release-assurance preflights every deploying contract
                        // before any upload begins (#545).
                        let mut deploying = Vec::new();
                        for contract in resolved {
                            if skip_deployed {
                                if let Some(record) =
                                    record_file.record_for(&network_key, &contract.alias)
                                {
                                    match sdkt_rpc::storage::contract_exists(
                                        &client,
                                        &record.contract_id,
                                    )
                                    .await
                                    {
                                        Ok(true) => {
                                            if fmt != OutputFormat::Json {
                                                println!(
                                                    "  ✓ '{}' already deployed at {} (--skip-deployed)",
                                                    contract.alias, record.contract_id
                                                );
                                            }
                                            results.insert(
                                                contract.alias.clone(),
                                                record.contract_id.clone(),
                                            );
                                            continue;
                                        }
                                        Ok(false) => {
                                            if fmt != OutputFormat::Json {
                                                eprintln!(
                                                    "    ⚠ Recorded contract for '{}' is no longer on-chain; re-deploying.",
                                                    contract.alias
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            failure = Some(format!(
                                                "Failed to verify recorded contract for '{}': {}",
                                                contract.alias, e
                                            ));
                                            eprintln!("    ✗ {}", failure.as_ref().unwrap());
                                            break;
                                        }
                                    }
                                }
                            }
                            deploying.push(contract);
                        }

                        if failure.is_none() && release_assurance {
                            if let Err(preflight_err) = preflight_project_release_assurance(
                                &client,
                                &deploying,
                                &record_file,
                                &network_key,
                                &network_name,
                                fmt,
                            )
                            .await
                            {
                                eprintln!("Error: {preflight_err}");
                                process::exit(1);
                            }
                        }

                        for contract in deploying {
                            if failure.is_some() {
                                break;
                            }

                            if fmt != OutputFormat::Json {
                                println!(
                                    "  Deploying alias '{}' from '{}'...",
                                    contract.alias,
                                    contract.wasm_artifact.display()
                                );
                            }

                            let wasm_bytes = match fs::read(&contract.wasm_artifact) {
                                Ok(bytes) => bytes,
                                Err(e) => {
                                    failure = Some(format!(
                                        "Failed to read WASM for '{}': {}",
                                        contract.alias, e
                                    ));
                                    eprintln!("    ✗ {}", failure.as_ref().unwrap());
                                    break;
                                }
                            };

                            let poll_cfg = sdkt_rpc::PollConfig {
                                timeout: std::time::Duration::from_secs(timeout),
                                interval: std::time::Duration::from_secs(interval),
                            };

                            // Parse and validate constructor arguments before upload (fail fast).
                            // Convert TYPE:VALUE to base64 ScVal (same as single-deploy path).
                            let parsed_args = match parse_typed_args(&contract.ctor_args, false) {
                                Ok(args) => args,
                                Err(e) => {
                                    failure = Some(format!(
                                        "Invalid constructor argument for '{}': {}",
                                        contract.alias, e
                                    ));
                                    eprintln!("    ✗ {}", failure.as_ref().unwrap());
                                    break;
                                }
                            };

                            // Validate the converted ScVal args.
                            if let Err(e) = sdkt_xdr::parse_scval_args(&parsed_args) {
                                failure = Some(format!(
                                    "Invalid constructor argument for '{}': {}",
                                    contract.alias, e
                                ));
                                eprintln!("    ✗ {}", failure.as_ref().unwrap());
                                break;
                            }

                            match sdkt_rpc::deploy_contract_with_args(
                                &client,
                                &wasm_bytes,
                                &source_account,
                                &signer,
                                network.clone(),
                                salt_bytes,
                                parsed_args,
                                &poll_cfg,
                            )
                            .await
                            {
                                Ok(sdkt_rpc::DeployOutcome::Success(res)) => {
                                    if fmt != OutputFormat::Json {
                                        println!("    ✓ Contract ID: {}", res.contract_id);
                                    }
                                    // Persist the record BEFORE verification:
                                    // the contract is already on-chain, so an
                                    // interrupt during verification must not
                                    // lose its ID — a later --skip-deployed
                                    // run needs this record to skip the alias.
                                    // Exit nonzero if the write fails — the
                                    // contract is on-chain but the record is
                                    // not durable.
                                    let timestamp = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_secs())
                                        .unwrap_or(0);
                                    record_file.set_record(
                                        &network_key,
                                        &contract.alias,
                                        sdkt_core::deployment::DeploymentRecord {
                                            contract_id: res.contract_id.clone(),
                                            wasm_hash: res.wasm_hash.clone(),
                                            network: network_key.clone(),
                                            timestamp,
                                            salt: Some(res.salt.clone()),
                                        },
                                    );
                                    if !persist_records(&record_file, Some(&res.contract_id)) {
                                        process::exit(1);
                                    }
                                    results.insert(contract.alias.clone(), res.contract_id.clone());
                                    // Post-deploy verification (#89): the
                                    // same check as single deploy, reusing
                                    // the artifact bytes already read for
                                    // this contract — no second file read.
                                    // --no-verify records `skipped` and
                                    // makes no extra RPC call. A failed
                                    // verification does not stop the remaining
                                    // contracts: their deploys are unaffected.
                                    let verification = if no_verify {
                                        DeployVerification::skipped()
                                    } else {
                                        verify_deployed_wasm(
                                            &client,
                                            &res.contract_id,
                                            &wasm_bytes,
                                            &network_name,
                                        )
                                        .await
                                    };
                                    if fmt != OutputFormat::Json {
                                        match verification.status {
                                            DeployVerificationStatus::Verified => {
                                                println!(
                                                    "    Verified: on-chain WASM hash matches local artifact ✓"
                                                );
                                            }
                                            DeployVerificationStatus::Failed => {
                                                let recheck = format!(
                                                    "Re-run `sdkt verify --contract {} --wasm {}` on the same network ({network_name}) to re-check, or rebuild and redeploy if the code differs.",
                                                    res.contract_id,
                                                    contract.wasm_artifact.display()
                                                );
                                                print_verification_failure_warning(
                                                    &res.contract_id,
                                                    &verification,
                                                    &recheck,
                                                );
                                            }
                                            DeployVerificationStatus::Skipped => {}
                                        }
                                    }
                                    if verification.status == DeployVerificationStatus::Failed {
                                        verification_failed = true;
                                    }
                                    verifications.insert(contract.alias, verification);
                                }
                                Ok(sdkt_rpc::DeployOutcome::Partial(p)) => {
                                    failure = Some(p.error.clone());
                                    eprintln!(
                                        "    ⚠ Partial: upload succeeded, create failed: {}",
                                        p.error
                                    );
                                    break;
                                }
                                Ok(sdkt_rpc::DeployOutcome::Failure(e)) => {
                                    failure = Some(e.clone());
                                    eprintln!("    ✗ Failed: {}", e);
                                    break;
                                }
                                Err(e) => {
                                    failure = Some(e.to_string());
                                    eprintln!("Deployment failed for '{}': {}", contract.alias, e);
                                    break;
                                }
                            }
                        }

                        if let Some(err) = failure {
                            eprintln!(
                                "⚠ Deployment record written to {} ({} of {} deployed)",
                                sdkt_core::deployment::DEPLOYMENT_RECORD_FILE,
                                results.len(),
                                total_planned
                            );
                            eprintln!("Deployment failed: {}", err);
                            process::exit(1);
                        }

                        if fmt == OutputFormat::Json {
                            let json = serde_json::json!({
                                "status": "success",
                                "contracts_deployed": results,
                                "verification": verifications,
                            });
                            println!("{}", serde_json::to_string(&json).unwrap());
                        } else {
                            println!("✓ Project deployment complete.");
                        }
                        // Verification failure is not a deploy failure, but
                        // it must be machine-catchable: exit 3 (see
                        // EXIT_VERIFICATION_FAILED). Deploy failures above
                        // already exit 1 and take precedence.
                        if verification_failed {
                            process::exit(EXIT_VERIFICATION_FAILED);
                        }
                    }
                    Err(e) => {
                        eprintln!("Error resolving project: {}", e);
                        process::exit(1);
                    }
                }
            }
        },
        Commands::Plugin { action } => match action {
            // In JSON mode stdout carries only the JSON document; warnings and
            // notes stay on stderr exactly as in pretty mode, so the output can
            // be piped straight into a parser.
            PluginAction::Init {
                name,
                force,
                format,
            } => {
                use sdkt_core::scaffold::{generate_plugin_project, PluginScaffoldConfig};

                let fmt = parse_format_str(&format);
                let scaffold_cfg = PluginScaffoldConfig {
                    name: name.clone(),
                    force,
                };

                match generate_plugin_project(&scaffold_cfg) {
                    Ok(result) => {
                        if fmt == OutputFormat::Json {
                            let json = serde_json::json!({
                                "status": "created",
                                "plugin": name,
                                "files": result.files_created,
                            });
                            println!("{}", serde_json::to_string_pretty(&json)?);
                        } else {
                            println!("✓ Created plugin rule project '{}'", name);
                            for f in &result.files_created {
                                println!("  ✓ {}", f);
                            }
                            println!(
                                "✓ Ready — in the new project directory, run: cargo build --release --features plugins"
                            );
                        }
                    }
                    Err(e) => {
                        if fmt == OutputFormat::Json {
                            let json = serde_json::json!({
                                "status": "error",
                                "message": e.to_string(),
                            });
                            println!("{}", serde_json::to_string_pretty(&json)?);
                        } else {
                            eprintln!("Error: {}", e);
                        }
                        process::exit(1);
                    }
                }
            }
            PluginAction::List { format } => {
                let fmt = parse_format_str(&format);
                let plugins = sdkt_audit::plugin_store::list();
                if fmt == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&plugins)?);
                } else if plugins.is_empty() {
                    println!("No plugins installed.");
                } else {
                    for p in plugins {
                        println!("{}  v{}  ({})  {}", p.id, p.version, p.kind, p.description);
                    }
                }
            }
            PluginAction::Show { id, format } => {
                let fmt = parse_format_str(&format);
                match sdkt_audit::plugin_store::show(&id) {
                    Some(p) if fmt == OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&p)?);
                    }
                    Some(p) => {
                        println!("id: {}", p.id);
                        println!("name: {}", p.name);
                        println!("version: {}", p.version);
                        println!("author: {}", p.author);
                        println!("kind: {}", p.kind);
                        println!("artifact: {}", p.artifact);
                        println!("abi: {}.{}", p.abi_major, p.abi_minor);
                        println!("description: {}", p.description);
                    }
                    None => {
                        eprintln!("Error: plugin '{}' is not installed", id);
                        process::exit(1);
                    }
                }
            }
            PluginAction::Install {
                source,
                id,
                force,
                public_key,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let opts = sdkt_audit::plugin_store::InstallOpts { id, force };
                let path = std::path::Path::new(&source);
                let is_bundle = is_sdktplugin_bundle(path);
                if public_key.is_some() && !is_bundle {
                    eprintln!("Error: --public-key only applies to .sdktplugin bundles");
                    process::exit(1);
                }
                // `signed` is only known (and reported) for bundle installs.
                let result = if is_bundle {
                    let pubkey = public_key.as_deref().map(read_public_key_or_exit);
                    sdkt_audit::plugin_store::install_bundle_with_key(path, &opts, pubkey.as_ref())
                        .map(|v| (v.metadata, Some(v.signed)))
                } else {
                    sdkt_audit::plugin_store::install(path, &opts).map(|meta| (meta, None))
                };
                match result {
                    Ok((meta, signed)) => {
                        if meta.kind == "native" {
                            eprintln!(
                                    "Warning: native plugins run UNSANDBOXED. Only install from trusted sources."
                                );
                        }
                        if fmt == OutputFormat::Json {
                            let mut json =
                                serde_json::json!({ "status": "installed", "plugin": meta });
                            if let Some(signed) = signed {
                                json["signed"] = serde_json::Value::Bool(signed);
                            }
                            println!("{}", serde_json::to_string_pretty(&json)?);
                        } else {
                            println!(
                                "Installed plugin '{}' ({} v{})",
                                meta.id, meta.kind, meta.version
                            );
                            match signed {
                                Some(true) => println!("  signature: VERIFIED"),
                                Some(false) => println!("  signature: UNSIGNED"),
                                None => {}
                            }
                        }
                        if signed == Some(false) {
                            eprintln!("Note: bundle was NOT signed");
                        }
                    }
                    Err(e) => {
                        eprintln!("Error installing plugin: {}", e);
                        process::exit(1);
                    }
                }
            }
            PluginAction::Remove { id, format } => {
                let fmt = parse_format_str(&format);
                if let Err(e) = sdkt_audit::plugin_store::remove(&id) {
                    eprintln!("Error removing plugin: {}", e);
                    process::exit(1);
                }
                if fmt == OutputFormat::Json {
                    let json = serde_json::json!({ "status": "removed", "id": id });
                    println!("{}", serde_json::to_string_pretty(&json)?);
                } else {
                    println!("Removed plugin '{}' (if it was installed).", id);
                }
            }
            PluginAction::Update {
                id,
                source,
                public_key,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let path = std::path::Path::new(&source);
                let is_bundle = is_sdktplugin_bundle(path);
                if public_key.is_some() && !is_bundle {
                    eprintln!("Error: --public-key only applies to .sdktplugin bundles");
                    process::exit(1);
                }
                // Bundle updates verify (signature/integrity) before anything
                // is committed, with the same key rules as bundle install.
                let result = if is_bundle {
                    let pubkey = public_key.as_deref().map(read_public_key_or_exit);
                    sdkt_audit::plugin_store::update_with_key(&id, path, pubkey.as_ref())
                } else {
                    sdkt_audit::plugin_store::update(&id, path)
                };
                match result {
                    Ok(meta) => {
                        if meta.kind == "native" {
                            eprintln!(
                                    "Warning: native plugins run UNSANDBOXED. Only install from trusted sources."
                                );
                        }
                        if fmt == OutputFormat::Json {
                            let json = serde_json::json!({ "status": "updated", "plugin": meta });
                            println!("{}", serde_json::to_string_pretty(&json)?);
                        } else {
                            println!("Updated plugin '{}' to v{}", meta.id, meta.version);
                        }
                    }
                    Err(e) => {
                        eprintln!("Error updating plugin: {}", e);
                        process::exit(1);
                    }
                }
            }
            PluginAction::Pack {
                source,
                output,
                secret_key,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let src = std::path::Path::new(&source);
                let meta_path = src.join("plugin.toml");
                if !meta_path.exists() {
                    eprintln!(
                        "Error: plugin.toml not found in plugin directory '{}'",
                        source
                    );
                    process::exit(1);
                }
                let raw_meta = std::fs::read_to_string(&meta_path)
                    .map_err(|e| {
                        eprintln!("Error reading plugin.toml: {}", e);
                        process::exit(1);
                    })
                    .unwrap();
                let meta: sdkt_audit::plugin_store::PluginMeta =
                    match sdkt_audit::plugin_store::parse_meta(&raw_meta) {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Error parsing plugin.toml: {}", e);
                            process::exit(1);
                        }
                    };
                let artifact = src.join(&meta.artifact);
                if !artifact.exists() {
                    eprintln!(
                        "Error: artifact '{}' not found in plugin directory",
                        meta.artifact
                    );
                    process::exit(1);
                }
                let out =
                    output.unwrap_or_else(|| format!("{}-{}.sdktplugin", meta.id, meta.version));
                let signing_key = if let Some(key_path) = secret_key {
                    let bytes = std::fs::read(key_path)
                        .map_err(|e| {
                            eprintln!("Error reading secret key: {}", e);
                            process::exit(1);
                        })
                        .unwrap();
                    let arr: [u8; 32] = bytes
                        .try_into()
                        .map_err(|_| {
                            eprintln!("Error: secret key must be exactly 32 bytes");
                            process::exit(1);
                        })
                        .unwrap();
                    Some(sdkt_audit::plugin_store::ed25519_dalek::SigningKey::from_bytes(&arr))
                } else {
                    None
                };
                match sdkt_audit::plugin_store::pack_bundle(
                    std::path::Path::new(&out),
                    &meta,
                    &artifact,
                    signing_key.as_ref(),
                ) {
                    Ok(()) => {
                        if fmt == OutputFormat::Json {
                            let json = serde_json::json!({
                                "status": "packed",
                                "output": out,
                                "id": meta.id,
                                "version": meta.version,
                                "signed": signing_key.is_some(),
                            });
                            println!("{}", serde_json::to_string_pretty(&json)?);
                        } else {
                            println!("Packed plugin to '{}'", out);
                        }
                        if signing_key.is_none() {
                            eprintln!("Note: bundle was NOT signed (pass --secret-key to sign)");
                        }
                    }
                    Err(e) => {
                        eprintln!("Error packing plugin bundle: {}", e);
                        process::exit(1);
                    }
                }
            }
            PluginAction::VerifyBundle {
                bundle,
                public_key,
                format,
            } => {
                let fmt = parse_format_str(&format);
                let pubkey = public_key.as_deref().map(read_public_key_or_exit);
                let staging =
                    std::env::temp_dir().join(format!("sdkt-verify-bundle-{}", std::process::id()));
                match sdkt_audit::plugin_store::verify_bundle(
                    std::path::Path::new(&bundle),
                    &staging,
                    pubkey.as_ref(),
                ) {
                    Ok(result) if fmt == OutputFormat::Json => {
                        let json = serde_json::json!({
                            "valid": true,
                            "signed": result.signed,
                            "plugin": result.metadata,
                        });
                        println!("{}", serde_json::to_string_pretty(&json)?);
                    }
                    Ok(result) => {
                        println!("Bundle is valid.");
                        println!("  id: {}", result.metadata.id);
                        println!("  version: {}", result.metadata.version);
                        println!("  kind: {}", result.metadata.kind);
                        if result.signed {
                            println!("  signature: VERIFIED");
                        } else {
                            println!("  signature: UNSIGNED");
                        }
                    }
                    Err(e) => {
                        eprintln!("Error verifying bundle: {}", e);
                        process::exit(1);
                    }
                }
                let _ = std::fs::remove_dir_all(&staging);
            }
            PluginAction::Doctor {
                target,
                all,
                format,
            } => {
                let fmt = parse_format_str(&format);
                if all {
                    let plugins = sdkt_audit::plugin_store::list();
                    if plugins.is_empty() {
                        if fmt == OutputFormat::Json {
                            println!("{}", serde_json::json!({ "healthy": true, "reports": [] }));
                        } else {
                            println!("No plugins installed.");
                        }
                        process::exit(0);
                    }
                    let mut all_healthy = true;
                    let mut reports = Vec::new();
                    for p in &plugins {
                        let report = sdkt_audit::plugin_doctor::doctor_installed(&p.id);
                        if !report.healthy {
                            all_healthy = false;
                        }
                        reports.push(report);
                    }
                    if fmt == OutputFormat::Json {
                        let json =
                            serde_json::json!({ "healthy": all_healthy, "reports": reports });
                        println!("{}", serde_json::to_string_pretty(&json)?);
                    } else {
                        for (idx, report) in reports.iter().enumerate() {
                            if idx > 0 {
                                println!();
                            }
                            println!("=== Doctor: {} ===", report.target);
                            for (s_idx, stage) in report.stages.iter().enumerate() {
                                let tag = match stage.status {
                                    sdkt_audit::plugin_doctor::DoctorStageStatus::Passed => {
                                        "[PASS]"
                                    }
                                    sdkt_audit::plugin_doctor::DoctorStageStatus::Failed => {
                                        "[FAIL]"
                                    }
                                };
                                println!(
                                    "{} Stage {} ({}): {}",
                                    tag,
                                    s_idx + 1,
                                    stage.name,
                                    stage.detail
                                );
                            }
                            if report.healthy {
                                println!("Plugin '{}' is healthy.", report.target);
                            } else if let Some(failed) = report.failed_stage() {
                                eprintln!("Error: plugin doctor failed at stage '{}'", failed.name);
                            }
                        }
                    }
                    if !all_healthy {
                        process::exit(1);
                    }
                } else {
                    let target = target.expect("target is required when --all is not specified");
                    let report = sdkt_audit::plugin_doctor::doctor(&target);
                    if fmt == OutputFormat::Json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        for (s_idx, stage) in report.stages.iter().enumerate() {
                            let tag = match stage.status {
                                sdkt_audit::plugin_doctor::DoctorStageStatus::Passed => "[PASS]",
                                sdkt_audit::plugin_doctor::DoctorStageStatus::Failed => "[FAIL]",
                            };
                            println!(
                                "{} Stage {} ({}): {}",
                                tag,
                                s_idx + 1,
                                stage.name,
                                stage.detail
                            );
                        }
                        if report.healthy {
                            println!("Plugin '{}' is healthy.", report.target);
                        } else if let Some(failed) = report.failed_stage() {
                            eprintln!("Error: plugin doctor failed at stage '{}'", failed.name);
                        }
                    }
                    if !report.healthy {
                        process::exit(report.exit_code());
                    }
                }
            }
        },
        Commands::ReleaseAssurance {
            wasm,
            previous_wasm,
            fuzz_evidence,
            audit,
            disable,
            contract,
            network,
            format,
            max_size_bytes,
            max_growth_pct,
            net,
        } => {
            let fmt = parse_format_str(&format);
            // Validate policy inputs before doing any work: a requested check
            // that cannot be evaluated must fail loudly, never be skipped.
            if let Err(e) = validate_size_threshold_bytes(max_size_bytes, "--max-size-bytes") {
                eprintln!("Error: {e}");
                process::exit(1);
            }
            if let Err(e) = validate_size_threshold_pct(max_growth_pct, "--max-growth-pct") {
                eprintln!("Error: {e}");
                process::exit(1);
            }
            if max_growth_pct.is_some() && previous_wasm.is_none() {
                eprintln!(
                    "Error: --max-growth-pct requires --previous-wasm (growth is measured against \
                     the previous artifact; refusing to silently skip the requested check)"
                );
                process::exit(1);
            }
            // Read-only boundary: same resolution as `verify` / `health`
            // (`resolve_target_network`). The mutating mainnet guard does not
            // apply — release-assurance never signs, submits, or mutates.
            let target = match resolve_target_network(network.as_deref(), &net) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
            };
            let network_name = target.network_name;
            let report = match run_release_assurance(
                &target.client,
                &wasm,
                previous_wasm.as_deref(),
                &audit,
                &disable,
                contract.as_deref(),
                &network_name,
                fuzz_evidence.as_deref(),
            )
            .await
            {
                Ok(report) => report,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    process::exit(1);
                }
            };
            // Opt-in size policy, folded into the artifact section of the
            // finished report: a violation flips artifact to FAIL, which the
            // existing aggregation turns into release_status=FAIL (exit 1).
            // With no policy flags this is a no-op.
            let mut report = report;
            apply_size_policy_to_assurance(
                &mut report,
                previous_wasm.as_deref(),
                max_size_bytes,
                max_growth_pct,
            )?;
            match fmt {
                OutputFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_else(|e| {
                            eprintln!("Error serializing report: {}", e);
                            process::exit(1);
                        })
                    );
                }
                OutputFormat::Pretty => print_release_assurance_pretty(&report),
            }
            // Deterministic exit status: blocking failure → 1, else 0
            // (same convention as `sdkt doctor`).
            if report.release_status == "FAIL" {
                process::exit(1);
            }
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            // Wrap stdout so a consumer that closes the pipe early
            // (`sdkt completions bash | head`) yields EPIPE, which we treat as
            // success instead of letting clap_complete panic on it.
            let mut out = BrokenPipeOk(std::io::stdout());
            clap_complete::generate(shell, &mut cmd, "sdkt", &mut out);
        }
        Commands::Doctor { format, json } => {
            let fmt = if json {
                OutputFormat::Json
            } else {
                parse_format_str(&format)
            };
            run_doctor(fmt);
        }
        Commands::Fuzz(action) => match action {
            FuzzAction::Campaign {
                wasm,
                config,
                seed,
                cases,
                function,
                artifact_dir,
                auth,
                expect_success,
                expect_error,
                sequence_length,
                sequence_every,
                resource_limit_is_finding,
                budget_capped,
                replay,
                dry_run,
                format,
            } => {
                match commands::fuzz::run(
                    wasm,
                    config,
                    seed,
                    cases,
                    function,
                    artifact_dir,
                    auth,
                    expect_success,
                    expect_error,
                    sequence_length,
                    sequence_every,
                    resource_limit_is_finding,
                    budget_capped,
                    replay,
                    dry_run,
                    &format,
                ) {
                    // Findings exist → exit 1 (the only exit code that means
                    // "a declared rule was violated").
                    Ok(true) => process::exit(1),
                    Ok(false) => {}
                    // Usage/input error → exit 2, distinct from findings.
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(2);
                    }
                }
            }
            FuzzAction::Replay {
                artifact,
                wasm,
                format,
            } => match commands::fuzz::run_replay(&artifact, &wasm, &format) {
                Ok(true) => {}
                Ok(false) => process::exit(1),
                Err(commands::fuzz::ReplayCliError::Runtime(e)) => {
                    eprintln!("Error: {e}");
                    process::exit(1);
                }
                Err(commands::fuzz::ReplayCliError::Usage(e)) => {
                    eprintln!("Error: {e}");
                    process::exit(2);
                }
            },
            FuzzAction::Compare {
                baseline,
                new,
                format,
            } => {
                match commands::fuzz::run_compare(&baseline, &new, &format) {
                    // New findings exist → exit 1 (CI gate).
                    Ok(true) => process::exit(1),
                    Ok(false) => {}
                    // Usage/input error → exit 2, distinct from findings.
                    Err(e) => {
                        eprintln!("Error: {e}");
                        process::exit(2);
                    }
                }
            }
        },
        Commands::Token { action } => match action {
            TokenAction::Info {
                contract_id,
                format,
                net,
            } => {
                run_token_info(&contract_id, &format, &net).await?;
            }
        },
        Commands::Generate(action) => match action {
            GenerateAction::Client {
                wasm,
                contract,
                network,
                output,
                skip_unsupported,
                net,
            } => {
                let res = match (wasm.as_deref(), contract.as_deref()) {
                    (Some(wasm_path), None) => {
                        run_generate_client(wasm_path, output.as_deref(), skip_unsupported)
                    }
                    (None, Some(contract_id)) => {
                        run_generate_client_from_contract(
                            contract_id,
                            network.as_deref(),
                            &net,
                            output.as_deref(),
                            skip_unsupported,
                        )
                        .await
                    }
                    _ => Err(
                        "specify either a local <WASM> path or --contract <CONTRACT_ID>"
                            .to_string(),
                    ),
                };
                if let Err(e) = res {
                    eprintln!("Error: {e}");
                    process::exit(1);
                }
            }
        },
    }

    Ok(())
}

/// One metadata value from a read-only simulation: either the decoded
/// value, or `unavailable` with the reason. A failed simulation never
/// changes a presence verdict or `is_token`.
#[derive(Debug, Clone, serde::Serialize)]
struct TokenMetadataValue {
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl TokenMetadataValue {
    fn ok(value: serde_json::Value) -> Self {
        Self {
            value: Some(value),
            error: None,
        }
    }

    fn unavailable(reason: String) -> Self {
        Self {
            value: None,
            error: Some(reason),
        }
    }
}

/// Execute `sdkt token info`: classify a deployed contract against the
/// SEP-41 interface from its spec, then read the four metadata values by
/// read-only simulation.
///
/// Presence comes from the spec only. The seven methods that need address
/// arguments or authorization (`balance`, `allowance`, `transfer`,
/// `transfer_from`, `approve`, `burn`, `mint`) are never simulated. No
/// signing, no submission, no state change. Exit 2 when the contract's
/// WASM cannot be fetched or its spec cannot be parsed.
async fn run_token_info(
    contract_id: &str,
    format: &str,
    net: &NetworkArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let fmt = parse_format_str(format);
    let client = resolve_rpc_client(
        net.rpc_url.clone(),
        net.network_passphrase.clone(),
        net.network_profile.clone(),
    );

    // Reuse the inspect composition (inspect_contract -> get_wasm_bytecode
    // -> parse_contract_spec). Any failure here means the contract cannot
    // be classified at all: exit 2, never "not a token".
    let inspection = match inspect_contract(&client, contract_id).await {
        Ok(i) => i,
        Err(e) => {
            eprintln!("Error: cannot inspect contract '{contract_id}': {e}");
            process::exit(2);
        }
    };
    let wasm_bytes = match get_wasm_bytecode(&client, &inspection.wasm_hash).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "Error: cannot fetch WASM for contract '{contract_id}' (wasm_hash {}): {e}",
                inspection.wasm_hash
            );
            process::exit(2);
        }
    };
    let spec = match parse_contract_spec(&wasm_bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: cannot parse contract spec for '{contract_id}': {e}");
            process::exit(2);
        }
    };

    let methods = sdkt_wasm::classify_all(&spec);
    let is_token = sdkt_wasm::is_token(&spec);

    // Metadata values: only the four no-arg, no-auth methods, only when
    // present with a matching signature, each by read-only simulation.
    let mut metadata: Vec<(String, TokenMetadataValue)> = Vec::new();
    for name in sdkt_wasm::METADATA_METHODS {
        let presence = methods
            .iter()
            .find(|(m, _)| m.name == *name)
            .map(|(_, p)| *p)
            .unwrap_or(sdkt_wasm::MethodPresence::Absent);
        let value = match presence {
            sdkt_wasm::MethodPresence::Present => {
                simulate_metadata_value(&client, contract_id, name).await
            }
            sdkt_wasm::MethodPresence::Absent => {
                TokenMetadataValue::unavailable("method absent from contract spec".to_string())
            }
            sdkt_wasm::MethodPresence::SignatureMismatch => TokenMetadataValue::unavailable(
                "method signature does not match the SEP-41 signature".to_string(),
            ),
        };
        metadata.push((name.to_string(), value));
    }

    if fmt == OutputFormat::Json {
        let methods_json: Vec<serde_json::Value> = methods
            .iter()
            .map(|(m, p)| serde_json::json!({"name": m.name, "presence": p.as_str()}))
            .collect();
        let metadata_json: serde_json::Map<String, serde_json::Value> = metadata
            .iter()
            .map(|(name, v)| {
                (
                    name.clone(),
                    serde_json::to_value(v).expect("metadata value serializes"),
                )
            })
            .collect();
        let json = serde_json::json!({
            "contract": contract_id,
            "is_token": is_token,
            "methods": methods_json,
            "metadata": metadata_json,
        });
        println!("{}", serde_json::to_string(&json)?);
    } else {
        println!("Token info for {contract_id}");
        println!("  is_token: {is_token}");
        println!();
        println!("  SEP-41 methods:");
        for (m, p) in &methods {
            println!("    {:<14}{}", m.name, p.as_str());
        }
        println!();
        println!("  Metadata:");
        for (name, v) in &metadata {
            match (&v.value, &v.error) {
                (Some(value), _) => println!("    {name:<14}{}", render_metadata_json(value)),
                (None, Some(err)) => println!("    {name:<14}unavailable ({err})"),
                (None, None) => println!("    {name:<14}unavailable"),
            }
        }
    }

    Ok(())
}

/// Render a metadata JSON value the way the pretty printer shows it:
/// strings quoted, numbers bare.
fn render_metadata_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => format!("\"{s}\""),
        other => other.to_string(),
    }
}

/// Simulate one no-arg, no-auth metadata call (`name`, `symbol`,
/// `decimals`, `total_supply`) read-only, reusing the `sdkt call`
/// pattern: a zero-fake source account, sequence 0, fee 0, simulation
/// only — never signed, never submitted. Any failure is reported as
/// `unavailable` with the reason.
async fn simulate_metadata_value(
    client: &SorobanRpcClient,
    contract_id: &str,
    function: &str,
) -> TokenMetadataValue {
    use sdkt_rpc::simulate_transaction;
    use sdkt_xdr::scval_from_base64;

    let params = sdkt_xdr::builder::InvokeTransactionParams {
        source_account: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".into(),
        sequence: 0,
        fee: 0,
        contract_id: contract_id.to_string(),
        function: function.to_string(),
        args: vec![],
        memo: None,
    };
    let envelope = match sdkt_xdr::builder::build_invoke_transaction(&params) {
        Ok(e) => e,
        Err(e) => {
            return TokenMetadataValue::unavailable(format!(
                "failed to build invoke transaction: {e}"
            ));
        }
    };
    let resp = match simulate_transaction(client, &envelope).await {
        Ok(r) => r,
        Err(e) => return TokenMetadataValue::unavailable(format!("simulation failed: {e}")),
    };
    if let Some(err) = &resp.error {
        return TokenMetadataValue::unavailable(format!("simulation error: {err}"));
    }
    let raw = match resp.results.first() {
        Some(r) => r.xdr.clone(),
        None => {
            return TokenMetadataValue::unavailable("simulation returned no result".to_string());
        }
    };
    let scval = match scval_from_base64(&raw) {
        Some(v) => v,
        None => {
            return TokenMetadataValue::unavailable(
                "simulation result is not a decodable ScVal".to_string(),
            );
        }
    };
    match function {
        "name" | "symbol" => match scval {
            stellar_xdr::ScVal::String(s) => {
                TokenMetadataValue::ok(serde_json::Value::String(s.to_utf8_string_lossy()))
            }
            other => TokenMetadataValue::unavailable(format!(
                "unexpected return type: expected string, got {other:?}"
            )),
        },
        "decimals" => match scval {
            stellar_xdr::ScVal::U32(n) => TokenMetadataValue::ok(serde_json::Value::from(n)),
            other => TokenMetadataValue::unavailable(format!(
                "unexpected return type: expected u32, got {other:?}"
            )),
        },
        "total_supply" => match scval {
            // i128 as a decimal string: JSON numbers cannot hold it safely.
            stellar_xdr::ScVal::I128(p) => {
                TokenMetadataValue::ok(serde_json::Value::String(p.to_string()))
            }
            other => TokenMetadataValue::unavailable(format!(
                "unexpected return type: expected i128, got {other:?}"
            )),
        },
        _ => TokenMetadataValue::unavailable(format!("unknown metadata method '{function}'")),
    }
}

/// Execute `sdkt generate client`: parse the ContractSpec from a local WASM
/// and emit a deterministic typed Rust client (offline, no network).
fn run_generate_client(
    wasm_path: &str,
    output: Option<&str>,
    skip_unsupported: bool,
) -> Result<(), String> {
    let bytes = fs::read(wasm_path).map_err(|e| format!("cannot read WASM '{wasm_path}': {e}"))?;
    generate_client_from_wasm_bytes(&bytes, wasm_path, output, skip_unsupported)
}

/// Execute `sdkt generate client --contract <CONTRACT_ID>`: fetch the deployed
/// contract's WASM via `inspect_contract` -> `get_wasm_bytecode` (read-only),
/// then run the exact same spec-parse and client-generation pipeline.
async fn run_generate_client_from_contract(
    contract_id: &str,
    network: Option<&str>,
    net: &NetworkArgs,
    output: Option<&str>,
    skip_unsupported: bool,
) -> Result<(), String> {
    let target = resolve_target_network(network, net)?;
    let inspection = inspect_contract(&target.client, contract_id)
        .await
        .map_err(|e| format!("cannot inspect contract '{contract_id}': {e}"))?;
    let bytes = get_wasm_bytecode(&target.client, &inspection.wasm_hash)
        .await
        .map_err(|e| {
            format!(
                "cannot fetch WASM for contract '{contract_id}' (wasm_hash {}): {e}",
                inspection.wasm_hash
            )
        })?;
    generate_client_from_wasm_bytes(&bytes, contract_id, output, skip_unsupported)
}

fn generate_client_from_wasm_bytes(
    bytes: &[u8],
    source_label: &str,
    output: Option<&str>,
    skip_unsupported: bool,
) -> Result<(), String> {
    let spec = parse_contract_spec(bytes).map_err(|e| format!("{source_label}: {e}"))?;
    let options = sdkt_wasm::GenerateOptions { skip_unsupported };
    let code =
        sdkt_wasm::generate_client_with_options(&spec, &options).map_err(|e| e.to_string())?;
    match output {
        Some(path) => {
            fs::write(path, &code).map_err(|e| format!("cannot write '{path}': {e}"))?;
            println!("✓ Generated client ({} bytes) -> {}", code.len(), path);
        }
        None => print!("{}", code),
    }
    Ok(())
}

#[cfg(test)]
mod events_topic_unit_tests {
    use super::*;
    use sdkt_wasm::ContractSpec;

    fn spec_with_events(events: &[(&str, &[&str])]) -> ContractSpec {
        ContractSpec {
            env_meta: None,
            functions: vec![],
            custom_types: vec![],
            events: events
                .iter()
                .map(|(name, prefix)| sdkt_wasm::spec::ContractEvent {
                    name: name.to_string(),
                    doc: String::new(),
                    prefix_topics: prefix.iter().map(|p| p.to_string()).collect(),
                    params: vec![],
                    data_format: "single_value".to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn wire_topic_produces_no_warning() {
        // Prefix topic is the wire topic; an event without prefix falls back to its name.
        let spec = spec_with_events(&[("Transfer", &["transfer"]), ("Approval", &[])]);
        assert_eq!(unknown_event_topic_warning(&spec, "transfer"), None);
        assert_eq!(unknown_event_topic_warning(&spec, "Approval"), None);
    }

    #[test]
    fn abi_name_differing_from_prefix_suggests_prefix() {
        let spec = spec_with_events(&[("Transfer", &["transfer"])]);
        let w = unknown_event_topic_warning(&spec, "Transfer").expect("warning");
        assert!(w.contains("'Transfer' is the ABI name of an event"), "{w}");
        assert!(
            w.contains("did you mean 'transfer'? (the wire topic is the prefix topic)"),
            "{w}"
        );
        assert!(w.ends_with("Querying anyway."), "{w}");
    }

    #[test]
    fn abi_name_equal_to_prefix_produces_no_warning() {
        let spec = spec_with_events(&[("transfer", &["transfer"])]);
        assert_eq!(unknown_event_topic_warning(&spec, "transfer"), None);
    }

    #[test]
    fn unknown_symbol_warns_and_lists_wire_topics() {
        let spec = spec_with_events(&[("Transfer", &["transfer"]), ("Approval", &[])]);
        let w = unknown_event_topic_warning(&spec, "Mint").expect("warning");
        assert!(w.contains("'Mint' is not declared"), "{w}");
        assert!(w.contains("declared: transfer, Approval."), "{w}");
        assert!(!w.contains("did you mean"), "{w}");
    }

    #[test]
    fn case_mismatch_suggests_exact_symbol() {
        let spec = spec_with_events(&[("Approval", &["approval"])]);
        let w = unknown_event_topic_warning(&spec, "APPROVAL").expect("warning");
        assert!(w.contains("did you mean 'approval'?"), "{w}");
    }

    #[test]
    fn spec_without_events_warns() {
        let spec = spec_with_events(&[]);
        let w = unknown_event_topic_warning(&spec, "Transfer").expect("warning");
        assert!(w.contains("the ABI declares no events"), "{w}");
    }
}

#[cfg(test)]
mod doctor_unit_tests {
    use super::*;
    use std::ffi::OsString;

    // ── wasm_target_present: project contract-build target oracle ──

    #[test]
    fn wasm_target_accepts_unknown_unknown() {
        assert!(wasm_target_present("wasm32-unknown-unknown\n"));
        assert!(wasm_target_present(
            "x86_64-unknown-linux-gnu\nwasm32-unknown-unknown\n"
        ));
    }

    #[test]
    fn wasm_target_accepts_v1_none() {
        assert!(wasm_target_present("wasm32v1-none\n"));
    }

    #[test]
    fn wasm_target_rejects_only_wasip1() {
        // CI installs only wasm32-wasip1 (plugin/playground target). It is
        // NOT a contract build target — sdkt build hardcodes
        // wasm32-unknown-unknown — so the check must not be satisfied by it.
        assert!(!wasm_target_present("wasm32-wasip1\n"));
    }

    #[test]
    fn wasm_target_rejects_empty_and_unrelated() {
        assert!(!wasm_target_present(""));
        assert!(!wasm_target_present(
            "x86_64-unknown-linux-gnu\naarch64-apple-darwin\n"
        ));
    }

    #[test]
    fn wasm_target_handles_missing_trailing_newline() {
        assert!(wasm_target_present("wasm32-unknown-unknown"));
        assert!(wasm_target_present("  wasm32v1-none  \n"));
    }

    // ── path_contains_command: Windows-safe executable discovery ──

    fn with_path(dir: &std::path::Path) -> OsString {
        std::env::join_paths([dir.to_path_buf()]).unwrap()
    }

    #[test]
    fn path_finds_bare_executable() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join("cargo"), b"").unwrap();
        assert!(path_contains_command(&with_path(tmp.path()), "cargo"));
    }

    #[test]
    fn path_finds_exe_suffixed_executable() {
        // Windows exposes cargo.exe / rustc.exe on PATH. Discovery must try
        // the .exe form so doctor does not falsely report the toolchain as
        // missing on Windows.
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join("cargo.exe"), b"").unwrap();
        assert!(path_contains_command(&with_path(tmp.path()), "cargo"));
    }

    #[test]
    fn path_finds_rustc_exe() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join("rustc.exe"), b"").unwrap();
        assert!(path_contains_command(&with_path(tmp.path()), "rustc"));
    }

    #[test]
    fn path_rejects_missing_command() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(!path_contains_command(&with_path(tmp.path()), "cargo"));
        assert!(!path_contains_command(&with_path(tmp.path()), "rustc"));
    }

    #[test]
    fn path_rejects_directory_named_like_command() {
        // A directory named "cargo" on PATH is not an executable.
        let tmp = tempfile::TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("cargo")).unwrap();
        assert!(!path_contains_command(&with_path(tmp.path()), "cargo"));
    }

    #[test]
    fn path_rejects_unrelated_executable() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join("notcargo.exe"), b"").unwrap();
        fs::write(tmp.path().join("cargo.txt"), b"").unwrap();
        assert!(!path_contains_command(&with_path(tmp.path()), "cargo"));
    }

    // ── DoctorReport healthy aggregation ──

    #[test]
    fn report_healthy_when_only_warnings() {
        let report = DoctorReport::from_checks(vec![
            DoctorCheck::ok("a", "fine"),
            DoctorCheck::warn("b", "meh", "fix it"),
        ]);
        assert!(report.healthy);
    }

    #[test]
    fn report_unhealthy_with_any_error() {
        let report = DoctorReport::from_checks(vec![
            DoctorCheck::ok("a", "fine"),
            DoctorCheck::err("b", "broken", "fix it"),
        ]);
        assert!(!report.healthy);
    }

    #[test]
    fn report_json_shape_is_stable() {
        let report = DoctorReport::from_checks(vec![DoctorCheck::warn("x", "note", "hint")]);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["healthy"], false_or_true(&report));
        assert_eq!(json["checks"][0]["id"], "x");
        assert_eq!(json["checks"][0]["status"], "warning");
        assert_eq!(json["checks"][0]["message"], "note");
        assert_eq!(json["checks"][0]["remediation"], "hint");
    }

    fn false_or_true(r: &DoctorReport) -> serde_json::Value {
        serde_json::json!(r.healthy)
    }

    #[test]
    fn ok_check_omits_remediation_in_json() {
        let report = DoctorReport::from_checks(vec![DoctorCheck::ok("x", "fine")]);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["checks"][0].get("remediation").is_none());
    }
}

#[cfg(test)]
mod m22_tests {
    use super::*;

    #[test]
    fn verification_outcome_verified() {
        let (m, status, exp) = verification_outcome("abc123", Some(("abc123".to_string(), 4096)));
        assert_eq!(m, Some(true));
        assert_eq!(status, "Verified");
        assert!(exp.is_empty());
    }

    #[test]
    fn verification_outcome_mismatch() {
        let (m, status, exp) = verification_outcome("abc123", Some(("def456".to_string(), 4096)));
        assert_eq!(m, Some(false));
        assert_eq!(status, "Mismatch");
        assert!(exp.contains("abc123"));
        assert!(exp.contains("def456"));
    }

    #[test]
    fn verification_outcome_onchain_only() {
        let (m, status, exp) = verification_outcome("abc123", None);
        assert_eq!(m, None);
        assert_eq!(status, "OnChainOnly");
        assert!(exp.contains("No local WASM"));
    }

    #[test]
    fn verification_report_json_schema() {
        // Verified case
        let r = VerificationReport {
            contract_id: "CABCDEFG".to_string(),
            network: "testnet".to_string(),
            on_chain_wasm_hash: "abc123".to_string(),
            local_wasm_hash: Some("abc123".to_string()),
            local_wasm_size_bytes: Some(4096),
            matches: Some(true),
            verification_status: "Verified".to_string(),
            explanation: String::new(),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"contract_id\":\"CABCDEFG\""));
        assert!(json.contains("\"on_chain_wasm_hash\":\"abc123\""));
        assert!(json.contains("\"local_wasm_hash\":\"abc123\""));
        assert!(json.contains("\"local_wasm_size_bytes\":4096"));
        assert!(json.contains("\"match\":true"));
        assert!(json.contains("\"verification_status\":\"Verified\""));

        // OnChainOnly case — local fields must be absent (null/omitted)
        let r2 = VerificationReport {
            contract_id: "CABCDEFG".to_string(),
            network: "testnet".to_string(),
            on_chain_wasm_hash: "abc123".to_string(),
            local_wasm_hash: None,
            local_wasm_size_bytes: None,
            matches: None,
            verification_status: "OnChainOnly".to_string(),
            explanation: "No local WASM provided; reporting on-chain hash only.".to_string(),
        };
        let json2 = serde_json::to_string(&r2).unwrap();
        assert!(json2.contains("\"match\":null") || !json2.contains("\"match\""));
        assert!(!json2.contains("\"local_wasm_hash\":\"abc123\""));
    }

    #[test]
    fn deploy_verification_json_shape() {
        // Verified: camelCase keys, no reason field.
        let verified = DeployVerification {
            status: DeployVerificationStatus::Verified,
            on_chain_wasm_hash: Some("abc123".to_string()),
            local_wasm_hash: Some("abc123".to_string()),
            reason: None,
        };
        let json = serde_json::to_string(&verified).unwrap();
        assert!(json.contains("\"status\":\"verified\""));
        assert!(json.contains("\"onChainWasmHash\":\"abc123\""));
        assert!(json.contains("\"localWasmHash\":\"abc123\""));
        assert!(!json.contains("reason"));

        // Failed: reason present.
        let failed = DeployVerification {
            status: DeployVerificationStatus::Failed,
            on_chain_wasm_hash: Some("abc123".to_string()),
            local_wasm_hash: Some("def456".to_string()),
            reason: Some(
                "on-chain WASM hash abc123 does not match local artifact def456".to_string(),
            ),
        };
        let json = serde_json::to_string(&failed).unwrap();
        assert!(json.contains("\"status\":\"failed\""));
        assert!(json.contains(
            "\"reason\":\"on-chain WASM hash abc123 does not match local artifact def456\""
        ));

        // Skipped: status only, nothing else.
        assert_eq!(
            serde_json::to_string(&DeployVerification::skipped()).unwrap(),
            "{\"status\":\"skipped\"}"
        );
    }

    #[test]
    fn deploy_json_with_verification_is_additive() {
        let res = sdkt_rpc::DeployResult {
            wasm_hash: "aa".to_string(),
            contract_id: "CABCDEFG".to_string(),
            upload_hash: "u".to_string(),
            create_hash: "c".to_string(),
            status: "SUCCESS".to_string(),
            salt: "s".to_string(),
            upload_fee: 100,
            create_fee: 200,
            total_fee: 300,
        };
        let json = deploy_json_with_verification(&res, &DeployVerification::skipped());
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        // Existing deploy fields are untouched.
        assert_eq!(v["contractId"], "CABCDEFG");
        assert_eq!(v["status"], "SUCCESS");
        assert_eq!(v["totalFee"], 300);
        // The verification object is added.
        assert_eq!(v["verification"]["status"], "skipped");
    }

    #[test]
    fn verification_network_name_prefers_profile_then_passphrase() {
        assert_eq!(
            verification_network_name(Some("mocknet"), "Test SDF Network ; September 2015"),
            "mocknet"
        );
        assert_eq!(
            verification_network_name(None, "Test SDF Network ; September 2015"),
            "testnet"
        );
        assert_eq!(
            verification_network_name(None, "Public Global Stellar Network ; September 2015"),
            "mainnet"
        );
        assert_eq!(
            verification_network_name(None, "Test SDF Future Network ; October 2022"),
            "futurenet"
        );
        assert_eq!(
            verification_network_name(None, "Some Other Network ; 2026"),
            "custom"
        );
    }

    #[test]
    fn verification_failed_exit_code_is_distinct() {
        // 0 = success, 1 = deploy/IO failure, 2 = usage error: 3 must stay
        // the distinct "deploy settled, verification failed" signal.
        assert_eq!(EXIT_VERIFICATION_FAILED, 3);
    }
}

#[cfg(test)]
mod m23_tests {
    use super::*;

    #[test]
    fn derive_verdict_healthy() {
        let (h, reasons) = derive_verdict(Some(true), 0, 12, 17_280);
        assert_eq!(h, "healthy");
        assert!(reasons.is_empty());
    }

    #[test]
    fn derive_verdict_at_risk_expiring() {
        let (h, reasons) = derive_verdict(Some(true), 2, 12, 17_280);
        assert_eq!(h, "at_risk");
        let reason = reasons
            .iter()
            .find(|r| r.contains("2 storage entries"))
            .unwrap();
        let threshold_days = (u64::from(EXPIRING_SOON_LEDGERS) * 5).div_ceil(86_400);
        assert_eq!(threshold_days, 1);
        assert!(reason.contains(&format!("within ~{threshold_days} day)")));
    }

    #[test]
    fn derive_verdict_critical_mismatch() {
        // Mismatch wins over TTL, regardless of expiring count.
        let (h, reasons) = derive_verdict(Some(false), 5, 12, 17_280);
        assert_eq!(h, "critical");
        assert!(reasons.iter().any(|r| r.contains("does NOT match")));
    }

    #[test]
    fn derive_verdict_at_risk_empty() {
        let (h, reasons) = derive_verdict(None, 0, 0, 17_280);
        assert_eq!(h, "at_risk");
        assert!(reasons.iter().any(|r| r.contains("no storage entries")));
    }

    #[test]
    fn derive_verdict_onchain_only_healthy() {
        // No --wasm supplied (verified == None), nothing expiring → healthy.
        let (h, reasons) = derive_verdict(None, 0, 7, 17_280);
        assert_eq!(h, "healthy");
        assert!(reasons.is_empty());
    }

    #[test]
    fn health_report_json_schema() {
        // Healthy with --wasm verified
        let r = ContractHealthReport {
            contract_id: "CABCDEFG".to_string(),
            network: "testnet".to_string(),
            health: "healthy".to_string(),
            verified: Some(true),
            on_chain_wasm_hash: "abc123".to_string(),
            local_wasm_hash: Some("abc123".to_string()),
            local_wasm_size_bytes: Some(4096),
            storage: HealthStorage {
                total_entries: 12,
                instance_entries: 1,
                persistent_entries: 9,
                temporary_entries: 2,
                other_entries: 0,
                ttl: Some(HealthTtl {
                    minimum_ttl: 518400,
                    maximum_ttl: 518400,
                    average_ttl: 518400,
                    expiring_entries_count: 0,
                    estimated_rent_cost: Some(240000),
                }),
            },
            reasons: vec![],
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"health\":\"healthy\""));
        assert!(json.contains("\"verified\":true"));
        assert!(json.contains("\"on_chain_wasm_hash\":\"abc123\""));
        assert!(json.contains("\"storage\""));
        assert!(json.contains("\"total_entries\":12"));
        assert!(json.contains("\"ttl\""));
        assert!(json.contains("\"expiring_entries_count\":0"));

        // OnChainOnly (no --wasm) → verified/local fields null/omitted
        let r2 = ContractHealthReport {
            contract_id: "CABCDEFG".to_string(),
            network: "testnet".to_string(),
            health: "healthy".to_string(),
            verified: None,
            on_chain_wasm_hash: "abc123".to_string(),
            local_wasm_hash: None,
            local_wasm_size_bytes: None,
            storage: HealthStorage {
                total_entries: 7,
                instance_entries: 1,
                persistent_entries: 5,
                temporary_entries: 1,
                other_entries: 0,
                ttl: None,
            },
            reasons: vec![],
        };
        let json2 = serde_json::to_string(&r2).unwrap();
        assert!(json2.contains("\"verified\":null") || !json2.contains("\"verified\""));
    }
}

#[cfg(test)]
mod wasm_size_policy_tests {
    use super::*;

    // ---- threshold validation ----

    #[test]
    fn validates_byte_threshold_rejects_zero_and_accepts_none() {
        assert!(validate_size_threshold_bytes(None, "--max-size-bytes").is_ok());
        assert!(validate_size_threshold_bytes(Some(1), "--max-size-bytes").is_ok());
        let err = validate_size_threshold_bytes(Some(0), "--max-size-bytes").unwrap_err();
        assert!(err.contains("greater than 0"), "{err}");
    }

    #[test]
    fn validates_pct_threshold_rejects_negative_and_non_finite() {
        assert!(validate_size_threshold_pct(None, "--max-growth-pct").is_ok());
        assert!(validate_size_threshold_pct(Some(0.0), "--max-growth-pct").is_ok());
        assert!(validate_size_threshold_pct(Some(10.0), "--max-growth-pct").is_ok());
        let neg = validate_size_threshold_pct(Some(-1.0), "--max-growth-pct").unwrap_err();
        assert!(neg.contains("negative"), "{neg}");
        let nan = validate_size_threshold_pct(Some(f64::NAN), "--max-growth-pct").unwrap_err();
        assert!(nan.contains("finite"), "{nan}");
        let inf = validate_size_threshold_pct(Some(f64::INFINITY), "--max-growth-pct").unwrap_err();
        assert!(inf.contains("finite"), "{inf}");
    }

    // ---- policy evaluation: boundaries are inclusive (violation needs >) ----

    #[test]
    fn abs_policy_boundary_is_inclusive() {
        // size == max -> pass; size == max+1 -> violation.
        assert!(evaluate_size_policy(Some(1), 10542, Some(10542), None).is_empty());
        let v = evaluate_size_policy(Some(1), 10543, Some(10542), None);
        assert_eq!(v.len(), 1);
        assert!(
            v[0].contains("10543 bytes exceeds --max-size-bytes 10542"),
            "{v:?}"
        );
    }

    #[test]
    fn growth_policy_boundary_is_inclusive() {
        // 198 -> 530 is +167.7%; exactly 167.7 passes, 167.6 violates.
        assert!(evaluate_size_policy(Some(198), 530, None, Some(167.7)).is_empty());
        let v = evaluate_size_policy(Some(198), 530, None, Some(167.6));
        assert_eq!(v.len(), 1);
        assert!(
            v[0].contains("167.7% exceeds --max-growth-pct 167.6"),
            "{v:?}"
        );
    }

    #[test]
    fn negative_growth_never_violates_a_growth_cap() {
        // Shrinking is not a regression.
        assert!(evaluate_size_policy(Some(10543), 467, None, Some(0.0)).is_empty());
        assert!(evaluate_size_policy(Some(10543), 467, None, Some(10.0)).is_empty());
    }

    #[test]
    fn growth_policy_requires_a_baseline() {
        let v = evaluate_size_policy(None, 100, None, Some(10.0));
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("requires a previous artifact"), "{v:?}");
    }

    #[test]
    fn growth_policy_reports_zero_baseline_as_undefined_violation() {
        // 0-byte baseline with a non-empty candidate: undefined growth must be
        // an explicit violation, never a silent pass.
        let v = evaluate_size_policy(Some(0), 100, None, Some(10.0));
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("undefined (zero-byte baseline)"), "{v:?}");
        // Both artifacts empty is defined (0.0) and passes.
        assert!(evaluate_size_policy(Some(0), 0, None, Some(10.0)).is_empty());
    }

    #[test]
    fn no_policy_flags_means_no_violations() {
        // 22x growth must be fine when no policy is configured.
        assert!(evaluate_size_policy(Some(467), 10543, None, None).is_empty());
    }

    #[test]
    fn both_policies_can_violate_together() {
        let v = evaluate_size_policy(Some(467), 10543, Some(1000), Some(10.0));
        assert_eq!(v.len(), 2);
        assert!(v[0].contains("--max-size-bytes"), "{v:?}");
        assert!(v[1].contains("--max-growth-pct"), "{v:?}");
    }

    #[test]
    fn growth_value_renders_undefined_case() {
        assert_eq!(format_growth_pct(Some(12.3)), "12.3%");
        assert_eq!(format_growth_pct(None), "undefined (zero-byte baseline)");
    }
}

#[cfg(test)]
mod storage_read_key_tests {
    use super::*;
    use stellar_xdr::{ContractDataDurability, LedgerKey, ScVal};

    const CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

    fn args(vals: &[&str]) -> Vec<String> {
        vals.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rejects_no_key_source() {
        let err =
            resolve_storage_read_key(CONTRACT, None, None, &[], false, "persistent").unwrap_err();
        assert!(err.contains("provide a key"));
    }

    #[test]
    fn rejects_multiple_key_sources() {
        let err = resolve_storage_read_key(
            CONTRACT,
            Some("AAAA"),
            Some("bal"),
            &[],
            false,
            "persistent",
        )
        .unwrap_err();
        assert!(err.contains("only one of"));
    }

    #[test]
    fn rejects_key_arg_without_map_key() {
        let err =
            resolve_storage_read_key(CONTRACT, None, None, &args(&["u32:1"]), true, "persistent")
                .unwrap_err();
        assert!(err.contains("--key-arg requires --map-key"));
    }

    #[test]
    fn escape_hatch_passes_raw_key_through() {
        let raw = "AAAABQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let out =
            resolve_storage_read_key(CONTRACT, Some(raw), None, &[], false, "persistent").unwrap();
        assert_eq!(out, raw);
    }

    #[test]
    fn rejects_empty_key_xdr() {
        let err = resolve_storage_read_key(CONTRACT, Some("   "), None, &[], false, "persistent")
            .unwrap_err();
        assert!(err.contains("must not be empty"));
    }

    #[test]
    fn instance_builds_persistent_instance_key() {
        let out = resolve_storage_read_key(CONTRACT, None, None, &[], true, "persistent").unwrap();
        match sdkt_xdr::decode_ledger_key(&out).unwrap() {
            LedgerKey::ContractData(d) => {
                assert_eq!(d.key, ScVal::LedgerKeyContractInstance);
                assert_eq!(d.durability, ContractDataDurability::Persistent);
            }
            other => panic!("expected ContractData, got {other:?}"),
        }
    }

    #[test]
    fn typed_map_key_persistent_and_temporary_differ() {
        let persistent = resolve_storage_read_key(
            CONTRACT,
            None,
            Some("balances"),
            &args(&["u32:100"]),
            false,
            "persistent",
        )
        .unwrap();
        let temporary = resolve_storage_read_key(
            CONTRACT,
            None,
            Some("balances"),
            &args(&["u32:100"]),
            false,
            "temporary",
        )
        .unwrap();
        assert_ne!(persistent, temporary);

        match sdkt_xdr::decode_ledger_key(&persistent).unwrap() {
            LedgerKey::ContractData(d) => {
                assert_eq!(d.durability, ContractDataDurability::Persistent);
                match d.key {
                    ScVal::Vec(Some(v)) => {
                        assert_eq!(v.len(), 2);
                        assert_eq!(v[0], ScVal::Symbol("balances".try_into().unwrap()));
                        assert_eq!(v[1], ScVal::U32(100));
                    }
                    other => panic!("expected ScVec key, got {other:?}"),
                }
            }
            other => panic!("expected ContractData, got {other:?}"),
        }
    }

    #[test]
    fn typed_output_equals_raw_key_xdr_path() {
        // The typed path and the raw escape hatch must resolve to the same key:
        // feeding the typed output back as --key-xdr is a no-op.
        let typed = resolve_storage_read_key(
            CONTRACT,
            None,
            Some("bal"),
            &args(&["u32:7"]),
            false,
            "persistent",
        )
        .unwrap();
        let via_raw =
            resolve_storage_read_key(CONTRACT, Some(&typed), None, &[], false, "persistent")
                .unwrap();
        assert_eq!(typed, via_raw);
    }

    #[test]
    fn rejects_unknown_key_arg_type() {
        let err = resolve_storage_read_key(
            CONTRACT,
            None,
            Some("bal"),
            &args(&["weird:1"]),
            false,
            "persistent",
        )
        .unwrap_err();
        assert!(err.contains("unknown arg type"));
    }

    #[test]
    fn rejects_invalid_durability() {
        let err = resolve_storage_read_key(CONTRACT, None, Some("bal"), &[], false, "forever")
            .unwrap_err();
        assert!(err.contains("invalid durability"));
    }
}

#[cfg(test)]
mod storage_analyze_key_resolution_tests {
    use super::*;

    const CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

    fn args(vals: &[&str]) -> Vec<String> {
        vals.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn analyze_keys_empty_when_no_flags() {
        let keys = resolve_storage_analyze_keys(CONTRACT, &[], None, &[], "persistent").unwrap();
        assert!(keys.is_empty());
    }

    #[test]
    fn analyze_keys_rejects_key_arg_without_map_key() {
        let err =
            resolve_storage_analyze_keys(CONTRACT, &[], None, &args(&["u32:1"]), "persistent")
                .unwrap_err();
        assert!(err.contains("--key-arg requires --map-key"));
    }

    #[test]
    fn analyze_keys_rejects_empty_key_xdr() {
        let err = resolve_storage_analyze_keys(CONTRACT, &args(&["   "]), None, &[], "persistent")
            .unwrap_err();
        assert!(err.contains("--key-xdr must not be empty"));
    }

    #[test]
    fn analyze_keys_rejects_invalid_key_xdr() {
        let err = resolve_storage_analyze_keys(
            CONTRACT,
            &args(&["not-a-valid-base64-or-hex"]),
            None,
            &[],
            "persistent",
        )
        .unwrap_err();
        assert!(err.contains("invalid LedgerKey"));
    }

    #[test]
    fn analyze_keys_accepts_valid_raw_keys() {
        let raw = "AAAABQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let keys =
            resolve_storage_analyze_keys(CONTRACT, &args(&[raw]), None, &[], "persistent").unwrap();
        assert_eq!(keys, vec![raw]);
    }

    #[test]
    fn analyze_keys_accepts_typed_key() {
        let keys = resolve_storage_analyze_keys(
            CONTRACT,
            &[],
            Some("balances"),
            &args(&["u32:100"]),
            "temporary",
        )
        .unwrap();
        assert_eq!(keys.len(), 1);
        let decoded = sdkt_xdr::decode_ledger_key(&keys[0]).unwrap();
        match decoded {
            stellar_xdr::LedgerKey::ContractData(d) => {
                assert_eq!(d.durability, stellar_xdr::ContractDataDurability::Temporary);
            }
            other => panic!("expected ContractData, got {other:?}"),
        }
    }

    #[test]
    fn analyze_keys_merges_raw_and_typed_keys() {
        let raw = "AAAABQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let keys = resolve_storage_analyze_keys(
            CONTRACT,
            &args(&[raw]),
            Some("balances"),
            &args(&["u32:100"]),
            "persistent",
        )
        .unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], raw);
    }

    #[test]
    fn analyze_keys_rejects_invalid_durability() {
        let err = resolve_storage_analyze_keys(CONTRACT, &[], Some("balances"), &[], "forever")
            .unwrap_err();
        assert!(err.contains("invalid durability"));
    }

    #[test]
    fn analyze_keys_rejects_invalid_durability_without_map_key() {
        let err = resolve_storage_analyze_keys(CONTRACT, &[], None, &[], "forever").unwrap_err();
        assert!(err.contains("invalid durability"));
    }
}

#[cfg(test)]
mod project_deploy_salt_tests {
    use super::*;

    const SALT: &str = "00112233445566778899aabbccddeeff00112233";

    fn parse_project_deploy_salt(args: &[&str]) -> Option<String> {
        let cli = Cli::try_parse_from(args).expect("args should parse");
        match cli.command {
            Commands::Project {
                action: ProjectCommand::Deploy { salt, .. },
                ..
            } => salt,
            _ => panic!("expected `project deploy`"),
        }
    }

    #[test]
    fn explicit_salt_is_captured_and_parsed() {
        let salt = parse_project_deploy_salt(&["sdkt", "project", "deploy", "--salt", SALT]);
        assert_eq!(salt.as_deref(), Some(SALT));

        let bytes = parse_salt_hex(salt.as_deref().unwrap()).unwrap();
        assert_eq!(hex::encode(bytes), SALT);
    }

    #[test]
    fn omitted_salt_means_auto_generate() {
        assert_eq!(
            parse_project_deploy_salt(&["sdkt", "project", "deploy"]),
            None
        );
    }

    #[test]
    fn invalid_salt_is_rejected() {
        assert!(parse_salt_hex("deploy")
            .unwrap_err()
            .contains("Invalid --salt"));
        assert!(parse_salt_hex(&"z".repeat(40))
            .unwrap_err()
            .contains("not a hex digit"));
    }
}

#[cfg(test)]
mod diff_contract_tests {
    use super::*;

    const OLD_CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";
    const NEW_CONTRACT: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

    fn parse_diff(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    fn diff_command(cli: Cli) -> Commands {
        cli.command
    }

    #[test]
    fn old_contract_conflicts_with_old_wasm() {
        let err = parse_diff(&[
            "sdkt",
            "diff",
            "--old-contract",
            OLD_CONTRACT,
            "--old-wasm",
            "old.wasm",
            "--new-wasm",
            "new.wasm",
        ])
        .err()
        .expect("conflicting flags must fail to parse");
        let msg = err.to_string();
        assert!(
            msg.contains("--old-contract") && msg.contains("--old-wasm"),
            "conflict must name both flags, got: {msg}"
        );
        assert!(
            msg.contains("cannot be used with"),
            "clap conflict wording expected, got: {msg}"
        );
    }

    #[test]
    fn new_contract_conflicts_with_new_wasm() {
        let err = parse_diff(&[
            "sdkt",
            "diff",
            "--old-wasm",
            "old.wasm",
            "--new-contract",
            NEW_CONTRACT,
            "--new-wasm",
            "new.wasm",
        ])
        .err()
        .expect("conflicting flags must fail to parse");
        let msg = err.to_string();
        assert!(
            msg.contains("--new-contract") && msg.contains("--new-wasm"),
            "conflict must name both flags, got: {msg}"
        );
    }

    #[test]
    fn contract_sides_parse_with_network() {
        let cli = parse_diff(&[
            "sdkt",
            "diff",
            "--old-contract",
            OLD_CONTRACT,
            "--new-contract",
            NEW_CONTRACT,
            "--network",
            "testnet",
        ])
        .expect("contract-side diff must parse");
        match diff_command(cli) {
            Commands::Diff {
                old_contract,
                new_contract,
                network,
                old_wasm,
                new_wasm,
                ..
            } => {
                assert_eq!(old_contract.as_deref(), Some(OLD_CONTRACT));
                assert_eq!(new_contract.as_deref(), Some(NEW_CONTRACT));
                assert_eq!(network.as_deref(), Some("testnet"));
                assert!(old_wasm.is_none());
                assert!(new_wasm.is_none());
            }
            _ => panic!("expected `diff`"),
        }
    }

    #[test]
    fn mixed_file_and_contract_sides_parse() {
        let cli = parse_diff(&[
            "sdkt",
            "diff",
            "--old-wasm",
            "old.wasm",
            "--new-contract",
            NEW_CONTRACT,
            "--network",
            "testnet",
        ])
        .expect("mixed-side diff must parse");
        match diff_command(cli) {
            Commands::Diff {
                old_wasm,
                new_contract,
                ..
            } => {
                assert_eq!(old_wasm.as_deref(), Some("old.wasm"));
                assert_eq!(new_contract.as_deref(), Some(NEW_CONTRACT));
            }
            _ => panic!("expected `diff`"),
        }
    }

    #[test]
    fn two_file_diff_still_parses_with_optional_sources() {
        let cli = parse_diff(&[
            "sdkt",
            "diff",
            "--old-wasm",
            "old.wasm",
            "--new-wasm",
            "new.wasm",
        ])
        .expect("two-file diff must parse");
        match diff_command(cli) {
            Commands::Diff {
                old_wasm,
                new_wasm,
                old_contract,
                new_contract,
                network,
                ..
            } => {
                assert_eq!(old_wasm.as_deref(), Some("old.wasm"));
                assert_eq!(new_wasm.as_deref(), Some("new.wasm"));
                assert!(old_contract.is_none());
                assert!(new_contract.is_none());
                assert!(network.is_none());
            }
            _ => panic!("expected `diff`"),
        }
    }

    #[test]
    fn evaluate_network_fit_covers_fits_exact_exceeds_and_unavailable() {
        // Fits within limit -> Pass
        let fits = evaluate_network_fit(Some(1024), Some(65536), None);
        assert_eq!(fits.check.status, RaStatus::Pass);
        assert_eq!(fits.candidate_size_bytes, Some(1024));
        assert_eq!(fits.max_contract_size_bytes, Some(65536));

        // Exactly at limit -> Pass (inclusive)
        let exact = evaluate_network_fit(Some(65536), Some(65536), None);
        assert_eq!(exact.check.status, RaStatus::Pass);

        // Exceeds limit -> Fail naming both byte counts
        let exceeds = evaluate_network_fit(Some(70000), Some(65536), None);
        assert_eq!(exceeds.check.status, RaStatus::Fail);
        assert!(exceeds.check.detail.contains("70000"));
        assert!(exceeds.check.detail.contains("65536"));

        // Unavailable limit -> Skipped (never assumed 0 or Pass)
        let unavailable = evaluate_network_fit(Some(1024), None, Some("connection refused"));
        assert_eq!(unavailable.check.status, RaStatus::Skipped);
        assert!(unavailable.check.detail.contains("connection refused"));
        assert_eq!(unavailable.max_contract_size_bytes, None);
    }
}

#[cfg(test)]
mod project_health_tests {
    use super::*;

    fn dummy_row(alias: &str, health: &str) -> ProjectHealthRow {
        ProjectHealthRow {
            alias: alias.to_string(),
            contract_id: format!("C_{}", alias),
            network: "testnet".to_string(),
            health: health.to_string(),
            verdict: health.to_string(),
            verified: None,
            minimum_ttl: Some(100),
            expiring_entries_count: Some(0),
            on_chain_wasm_hash: Some("1234567890abcdef1234567890abcdef".to_string()),
            short_wasm_hash: Some("1234567890ab".to_string()),
            storage: None,
            reasons: vec![],
            report: None,
            error: None,
        }
    }

    #[test]
    fn project_health_cli_defaults() {
        let cli = Cli::try_parse_from(["sdkt", "project", "health"]).expect("args parse");
        match cli.command {
            Commands::Project {
                action: ProjectCommand::Health { fail_on, format },
                ..
            } => {
                assert_eq!(fail_on, "critical");
                assert_eq!(format, "pretty");
            }
            _ => panic!("expected `project health`"),
        }
    }

    #[test]
    fn project_health_cli_flags() {
        let cli = Cli::try_parse_from([
            "sdkt",
            "project",
            "health",
            "--fail-on",
            "at_risk",
            "--format",
            "json",
        ])
        .expect("args parse");
        match cli.command {
            Commands::Project {
                action: ProjectCommand::Health { fail_on, format },
                ..
            } => {
                assert_eq!(fail_on, "at_risk");
                assert_eq!(format, "json");
            }
            _ => panic!("expected `project health`"),
        }
    }

    #[test]
    fn rollup_ordering_critical_before_at_risk_before_healthy() {
        let mut items = vec![
            dummy_row("c_healthy", "healthy"),
            dummy_row("b_at_risk", "at_risk"),
            dummy_row("e_error", "error"),
            dummy_row("a_critical", "critical"),
            dummy_row("d_not_found", "not_found"),
        ];

        sort_project_health_rows(&mut items);

        let verdicts: Vec<&str> = items.iter().map(|r| r.health.as_str()).collect();
        assert_eq!(
            verdicts,
            vec!["critical", "not_found", "error", "at_risk", "healthy"],
            "critical and not_found must come first, then at_risk, then healthy"
        );
    }

    #[test]
    fn rollup_ordering_ties_broken_by_alias() {
        let mut items = vec![
            dummy_row("zeta", "critical"),
            dummy_row("alpha", "critical"),
            dummy_row("beta", "at_risk"),
        ];

        sort_project_health_rows(&mut items);

        let aliases: Vec<&str> = items.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(aliases, vec!["alpha", "zeta", "beta"]);
    }

    #[test]
    fn health_failure_gate_critical_threshold() {
        let healthy = vec![dummy_row("a", "healthy"), dummy_row("b", "healthy")];
        assert!(!evaluate_health_rollup_failure(
            &healthy,
            HealthFailOn::Critical
        ));

        let at_risk = vec![dummy_row("a", "healthy"), dummy_row("b", "at_risk")];
        assert!(!evaluate_health_rollup_failure(
            &at_risk,
            HealthFailOn::Critical
        ));

        let critical = vec![dummy_row("a", "critical"), dummy_row("b", "healthy")];
        assert!(evaluate_health_rollup_failure(
            &critical,
            HealthFailOn::Critical
        ));

        let not_found = vec![dummy_row("a", "not_found"), dummy_row("b", "healthy")];
        assert!(evaluate_health_rollup_failure(
            &not_found,
            HealthFailOn::Critical
        ));

        let error = vec![dummy_row("a", "error"), dummy_row("b", "healthy")];
        assert!(evaluate_health_rollup_failure(
            &error,
            HealthFailOn::Critical
        ));
    }

    #[test]
    fn health_failure_gate_at_risk_threshold() {
        let healthy = vec![dummy_row("a", "healthy")];
        assert!(!evaluate_health_rollup_failure(
            &healthy,
            HealthFailOn::AtRisk
        ));

        let at_risk = vec![dummy_row("a", "at_risk")];
        assert!(evaluate_health_rollup_failure(
            &at_risk,
            HealthFailOn::AtRisk
        ));

        let critical = vec![dummy_row("a", "critical")];
        assert!(evaluate_health_rollup_failure(
            &critical,
            HealthFailOn::AtRisk
        ));

        let not_found = vec![dummy_row("a", "not_found")];
        assert!(evaluate_health_rollup_failure(
            &not_found,
            HealthFailOn::AtRisk
        ));
    }

    #[test]
    fn short_hash_formatting() {
        assert_eq!(
            format_short_hash("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
            "0123456789ab"
        );
        assert_eq!(format_short_hash("short-hash"), "short-hash");
    }

    #[test]
    fn resolve_contract_ref_handles_alias_unknown_and_bare_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let record_path = dir.path().join(".sdkt-deployments.json");

        // Bare C... ID passes through untouched even when record file does not exist.
        let bare = resolve_contract_ref_from_path(
            "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC",
            "testnet",
            &record_path,
        )
        .expect("bare ID should pass through");
        assert_eq!(
            bare,
            ResolvedContractRef {
                contract_id: "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC".to_string(),
                alias: None,
            }
        );

        // Missing record file + @alias produces a one-line error naming alias and profile.
        let missing_file_err =
            resolve_contract_ref_from_path("@token", "testnet", &record_path).unwrap_err();
        assert!(missing_file_err.contains("@token"));
        assert!(missing_file_err.contains("testnet"));

        // Write a fixture record file and resolve a known alias.
        let mut file = sdkt_core::deployment::DeploymentRecordFile::default();
        file.set_record(
            "testnet",
            "token",
            sdkt_core::deployment::DeploymentRecord {
                contract_id: "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC".to_string(),
                wasm_hash: "00".repeat(32),
                network: "testnet".to_string(),
                timestamp: 1,
                salt: None,
            },
        );
        file.write(&record_path).expect("write record file");

        let resolved = resolve_contract_ref_from_path("@token", "testnet", &record_path)
            .expect("known alias should resolve");
        assert_eq!(
            resolved,
            ResolvedContractRef {
                contract_id: "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC".to_string(),
                alias: Some("token".to_string()),
            }
        );

        // Unknown alias on the same profile fails naming both alias and profile.
        let unknown_err =
            resolve_contract_ref_from_path("@vault", "testnet", &record_path).unwrap_err();
        assert!(unknown_err.contains("@vault"));
        assert!(unknown_err.contains("testnet"));
    }

    #[test]
    fn simulate_auth_summary_renders_source_account_and_address_entries() {
        use stellar_xdr::{
            AccountId, ContractId, Hash, InvokeContractArgs, PublicKey, ScAddress, ScSymbol,
            SorobanAddressCredentials, SorobanAuthorizationEntry, SorobanAuthorizedFunction,
            SorobanAuthorizedInvocation, SorobanCredentials, Uint256, VecM,
        };

        let source_entry = SorobanAuthorizationEntry {
            credentials: SorobanCredentials::SourceAccount,
            root_invocation: SorobanAuthorizedInvocation {
                function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                    contract_address: ScAddress::Contract(ContractId(Hash([0; 32]))),
                    function_name: ScSymbol::try_from("hello").unwrap(),
                    args: VecM::default(),
                }),
                sub_invocations: VecM::default(),
            },
        };

        let addr_entry = SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
                    [0; 32],
                )))),
                nonce: 42,
                signature_expiration_ledger: 1000,
                signature: stellar_xdr::ScVal::Void,
            }),
            root_invocation: SorobanAuthorizedInvocation {
                function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                    contract_address: ScAddress::Contract(ContractId(Hash([1; 32]))),
                    function_name: ScSymbol::try_from("transfer").unwrap(),
                    args: VecM::default(),
                }),
                sub_invocations: vec![SorobanAuthorizedInvocation {
                    function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                        contract_address: ScAddress::Contract(ContractId(Hash([2; 32]))),
                        function_name: ScSymbol::try_from("approve").unwrap(),
                        args: VecM::default(),
                    }),
                    sub_invocations: VecM::default(),
                }]
                .try_into()
                .unwrap(),
            },
        };

        let summaries = vec![
            summarize_auth_entry(&source_entry),
            summarize_auth_entry(&addr_entry),
        ];

        assert_eq!(summaries[0].credential, "source-account");
        assert_eq!(summaries[0].address, None);
        assert_eq!(summaries[0].function, "hello");
        assert_eq!(summaries[0].sub_invocations, 0);

        assert_eq!(summaries[1].credential, "address");
        assert_eq!(
            summaries[1].address.as_deref(),
            Some("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
        );
        assert_eq!(summaries[1].function, "transfer");
        assert_eq!(summaries[1].sub_invocations, 1);

        let pretty = format_sim_authorizations_pretty(&summaries);
        assert!(pretty.contains("Authorizations:"));
        assert!(pretty.contains("source account"));
        assert!(pretty.contains("hello"));
        assert!(pretty.contains("credential=source-account"));
        assert!(pretty.contains("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"));
        assert!(pretty.contains("transfer"));
        assert!(pretty.contains("credential=address"));
        assert!(pretty.contains("sub_invocations=1"));

        let empty_pretty = format_sim_authorizations_pretty(&[]);
        assert_eq!(empty_pretty, "  Authorizations: none required\n");
    }
}

/// Decoded summary of a `SorobanAuthorizationEntry` returned by `tx simulate --show-auths`.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct SimulatedAuthSummary {
    address: Option<String>,
    contract: String,
    function: String,
    credential: &'static str,
    sub_invocations: usize,
}

fn format_sc_address(addr: &stellar_xdr::ScAddress) -> String {
    match addr {
        stellar_xdr::ScAddress::Account(pk) => match &pk.0 {
            stellar_xdr::PublicKey::PublicKeyTypeEd25519(u) => {
                stellar_strkey::ed25519::PublicKey(u.0).to_string()
            }
        },
        stellar_xdr::ScAddress::Contract(c) => stellar_strkey::Contract(c.0 .0).to_string(),
        other => format!("{other:?}"),
    }
}

fn summarize_auth_entry(entry: &stellar_xdr::SorobanAuthorizationEntry) -> SimulatedAuthSummary {
    use stellar_xdr::{SorobanAuthorizedFunction, SorobanCredentials};

    let (credential, address) = match &entry.credentials {
        SorobanCredentials::SourceAccount => ("source-account", None),
        SorobanCredentials::Address(creds) => ("address", Some(format_sc_address(&creds.address))),
    };

    let (contract, function) = match &entry.root_invocation.function {
        SorobanAuthorizedFunction::ContractFn(args) => (
            format_sc_address(&args.contract_address),
            args.function_name.to_utf8_string_lossy(),
        ),
        SorobanAuthorizedFunction::CreateContractHostFn(_) => {
            ("<create-contract>".to_string(), "create_contract".to_string())
        }
        SorobanAuthorizedFunction::CreateContractV2HostFn(_) => (
            "<create-contract-v2>".to_string(),
            "create_contract_v2".to_string(),
        ),
    };

    SimulatedAuthSummary {
        address,
        contract,
        function,
        credential,
        sub_invocations: entry.root_invocation.sub_invocations.len(),
    }
}

fn decode_sim_authorizations(
    results: &[sdkt_rpc::SimulateOperationResult],
) -> Result<Vec<SimulatedAuthSummary>, String> {
    let mut out = Vec::new();
    for (op_idx, res) in results.iter().enumerate() {
        let entries = sdkt_xdr::parse_soroban_authorization_entries(&res.auth).map_err(|e| {
            format!("Failed to decode authorization entry in operation {op_idx}: {e}")
        })?;
        for entry in &entries {
            out.push(summarize_auth_entry(entry));
        }
    }
    Ok(out)
}

fn format_sim_authorizations_pretty(auths: &[SimulatedAuthSummary]) -> String {
    if auths.is_empty() {
        return "  Authorizations: none required\n".to_string();
    }
    let mut out = String::from("  Authorizations:\n");
    for a in auths {
        let signer = a.address.as_deref().unwrap_or("source account");
        out.push_str(&format!(
            "    - {} | {}::{} | credential={} | sub_invocations={}\n",
            signer, a.contract, a.function, a.credential, a.sub_invocations
        ));
    }
    out
}
