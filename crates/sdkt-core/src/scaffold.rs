use std::fs;
use std::io;
use std::path::Path;

/// The exact `soroban-sdk` version `sdkt init` writes into a generated
/// `Cargo.toml` (#111). Bump only to a release verified to give a project where
/// `cargo check`, `cargo test` and `sdkt build` all succeed.
///
/// `28.0.0` is the first stable release targeting Protocol 28 (spec shaking v2
/// always on, contract data migration, executable references). Because shaking is
/// build-system-driven, a generated contract must be compiled with
/// `stellar contract build` — which is exactly the path `sdkt build` selects for
/// a `soroban-sdk >= 28` manifest.
const SCAFFOLD_SOROBAN_SDK_VERSION: &str = "28.0.0";

/// Minimum Rust for the generated project. `soroban-sdk` 28.0.0 declares
/// `rust-version = "1.91.0"` (crates.io metadata), above this workspace's own
/// MSRV, so 1.91 remains correct.
const SCAFFOLD_RUST_VERSION: &str = "1.91";

/// Configuration for project scaffolding.
#[derive(Debug, Clone)]
pub struct ScaffoldConfig {
    /// Project name (also used as directory name).
    pub name: String,
    /// If true, generate only Cargo.toml, src/lib.rs, .sdkt.toml.
    pub minimal: bool,
    /// If true, overwrite existing directory.
    pub force: bool,
    /// Template to generate: `hello` (the default) or `token`.
    pub template: String,
}

/// Result of a successful scaffold operation.
#[derive(Debug)]
pub struct ScaffoldResult {
    /// Files that were created.
    pub files_created: Vec<String>,
}

/// Generate a new Soroban contract project.
///
/// Creates the directory structure and all template files.
/// Returns an error if the directory exists and `force` is false.
pub fn generate_project(config: &ScaffoldConfig) -> io::Result<ScaffoldResult> {
    let root = Path::new(&config.name);

    // Extract just the directory name for the Rust package name
    let package_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid project name"))?
        .to_string();

    if root.exists() && !config.force {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "directory '{}' already exists (use --force to overwrite)",
                config.name
            ),
        ));
    }

    fs::create_dir_all(root.join("src"))?;

    let mut created = Vec::new();

    // --- Always generated ---

    let crate_name = package_name.replace('-', "_");
    let token_template = match config.template.as_str() {
        "hello" => false,
        "token" => true,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown template '{other}' (expected hello or token)"),
            ))
        }
    };

    // Pinned exactly (#111): a floating requirement let the resolver pick a
    // `soroban-env-host` whose open `ed25519-dalek` range breaks `testutils`.
    // `lib` next to `cdylib` lets `tests/basic.rs` link the crate.
    let cargo_toml = format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"
rust-version = "{rust}"

[dependencies]
soroban-sdk = "={sdk}"

[dev-dependencies]
soroban-sdk = {{ version = "={sdk}", features = ["testutils"] }}

[lib]
crate-type = ["lib", "cdylib"]

[profile.release]
opt-level = "z"
overflow-checks = true
debug = 0
strip = "symbols"
debug-assertions = false
panic = "abort"
codegen-units = 1
lto = true
"#,
        name = package_name,
        rust = SCAFFOLD_RUST_VERSION,
        sdk = SCAFFOLD_SOROBAN_SDK_VERSION,
    );
    write_template(root, "Cargo.toml", &cargo_toml, &mut created)?;

    let lib_rs = if token_template {
        r#"#![no_std]
use soroban_sdk::{contract, contractimpl, contracttype, Address, Env, String};

#[derive(Clone)]
#[contracttype]
enum DataKey {
    Admin,
    Balance(Address),
    Name,
    Symbol,
    Decimals,
}

#[contract]
pub struct Token;

#[contractimpl]
impl Token {
    /// Initialize the starter token's administrator and metadata once.
    pub fn initialize(env: Env, admin: Address, name: String, symbol: String, decimals: u32) {
        assert!(!env.storage().instance().has(&DataKey::Admin), "already initialized");
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Name, &name);
        env.storage().instance().set(&DataKey::Symbol, &symbol);
        env.storage().instance().set(&DataKey::Decimals, &decimals);
    }

    /// Mint tokens. The configured administrator must authorize the call.
    pub fn mint(env: Env, to: Address, amount: i128) {
        assert!(amount >= 0, "amount must not be negative");
        let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
        admin.require_auth();
        let balance = Self::balance_of(env.clone(), to.clone());
        env.storage().persistent().set(&DataKey::Balance(to), &(balance + amount));
    }

    /// Transfer tokens from the caller to another address.
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        assert!(amount >= 0, "amount must not be negative");
        from.require_auth();
        let from_balance = Self::balance_of(env.clone(), from.clone());
        assert!(from_balance >= amount, "insufficient balance");
        if from == to {
            return;
        }
        let to_balance = Self::balance_of(env.clone(), to.clone());
        env.storage().persistent().set(&DataKey::Balance(from), &(from_balance - amount));
        env.storage().persistent().set(&DataKey::Balance(to), &(to_balance + amount));
    }

    pub fn balance_of(env: Env, who: Address) -> i128 {
        env.storage().persistent().get(&DataKey::Balance(who)).unwrap_or(0)
    }

    pub fn name(env: Env) -> String { env.storage().instance().get(&DataKey::Name).unwrap() }
    pub fn symbol(env: Env) -> String { env.storage().instance().get(&DataKey::Symbol).unwrap() }
    pub fn decimals(env: Env) -> u32 { env.storage().instance().get(&DataKey::Decimals).unwrap() }
}
"#
    } else {
        r#"#![no_std]
use soroban_sdk::{contract, contractimpl, Env};

#[contract]
pub struct Contract;

#[contractimpl]
impl Contract {
 /// Returns a greeting number.
    pub fn hello(_env: Env) -> u32 {
        42
    }
}
"#
    };
    write_template(root, "src/lib.rs", lib_rs, &mut created)?;

    let sdkt_toml = r#"[network]
rpc_url = "https://soroban-testnet.stellar.org"
passphrase = "Test SDF Network ; September 2015"

[contracts.main]
path = "."
# Optional: constructor arguments passed at create time
# ctor_args = ["address:G...", "u32:100"]
"#;
    write_template(root, ".sdkt.toml", sdkt_toml, &mut created)?;

    // --- Full mode only ---

    if !config.minimal {
        let readme = if token_template {
            format!(
                "# {name}\n\nA minimal fungible-token starter for Soroban. This is a starting point, not a production or audited token, and it does not claim SEP-41 compliance.\n\n## Build\n\n```\nsdkt build\n```\n\n## Test\n\n```\ncargo test\n```\n\nCall `initialize` once to set the administrator and metadata. The administrator can then call `mint`; token holders authorize `transfer`. The starter exposes `balance_of`, `name`, `symbol`, and `decimals`.\n",
                name = package_name,
            )
        } else {
            format!(
            "# {name}\n\nA Soroban smart contract project.\n\n## Build\n\n```\nsdkt build\n```\n\n## Test\n\n```\ncargo test\n```\n\n## Deploy to Testnet\n\nCreate and fund a test identity, then deploy the compiled contract:\n\n```\nsdkt identity generate my-dev\nsdkt network add testnet --rpc-url https://soroban-testnet.stellar.org --passphrase \"Test SDF Network ; September 2015\" --friendbot https://friendbot.stellar.org\nsdkt identity fund my-dev --network-profile testnet\nsdkt deploy --wasm target/wasm32v1-none/release/{crate_name}.wasm --identity my-dev --network-profile testnet\n```\n\n### Constructor Arguments\n\nIf your contract requires initialization parameters, pass them with `--arg`:\n\n```\nsdkt deploy --wasm target/wasm32v1-none/release/{crate_name}.wasm --identity my-dev --network-profile testnet --arg address:G... --arg u32:100\n```\n\nFor multi-contract projects, declare constructor arguments in `.sdkt.toml`:\n\n```toml\n[contracts.main]\npath = \".\"\nctor_args = [\"address:G...\", \"u32:100\"]\n```\n\n## Invoke\n\nReplace `<CONTRACT_ID>` with the deployed contract address:\n\n```\nsdkt call <CONTRACT_ID> hello --network-profile testnet\nsdkt invoke <CONTRACT_ID> hello --identity my-dev --network-profile testnet\n```\n",
            name = package_name,
            crate_name = crate_name,
            )
        };
        write_template(root, "README.md", &readme, &mut created)?;

        write_template(root, ".gitignore", "/target\n", &mut created)?;

        fs::create_dir_all(root.join("tests"))?;

        let stale_test = if token_template {
            "basic.rs"
        } else {
            "token.rs"
        };
        match fs::remove_file(root.join("tests").join(stale_test)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let basic_test = if token_template {
            format!(
                r#"#![cfg(test)]

use {crate_name}::{{Token, TokenClient}};
use soroban_sdk::{{testutils::Address as _, Address, Env, String}};

#[test]
fn token_mint_transfer_and_over_balance_failure() {{
    let env = Env::default();
    let admin = Address::generate(&env);
    let alice = Address::generate(&env);
    let bob = Address::generate(&env);
    let contract_id = env.register(Token, ());
    let client = TokenClient::new(&env, &contract_id);
    env.mock_all_auths();
    client.initialize(&admin, &String::from_str(&env, "Starter Token"), &String::from_str(&env, "STRT"), &7);

    client.mint(&alice, &100);
    assert_eq!(client.balance_of(&alice), 100);
    client.transfer(&alice, &alice, &40);
    assert_eq!(client.balance_of(&alice), 100);
    client.transfer(&alice, &bob, &40);
    assert_eq!(client.balance_of(&alice), 60);
    assert_eq!(client.balance_of(&bob), 40);
    let _ = client.try_transfer(&alice, &bob, &61).unwrap_err();
}}

#[test]
fn initialize_requires_admin_authorization() {{
    let env = Env::default();
    let admin = Address::generate(&env);
    let contract_id = env.register(Token, ());
    let client = TokenClient::new(&env, &contract_id);

    let result = client.try_initialize(
        &admin,
        &String::from_str(&env, "Starter Token"),
        &String::from_str(&env, "STRT"),
        &7,
    );
    assert!(result.is_err());
}}
"#,
                crate_name = crate_name,
            )
        } else {
            format!(
                r#"#![cfg(test)]

use {crate_name}::{{Contract, ContractClient}};
use soroban_sdk::Env;

#[test]
fn test_hello() {{
    let env = Env::default();
    let contract_id = env.register(Contract, ());
    let client = ContractClient::new(&env, &contract_id);
    assert_eq!(client.hello(), 42);
}}
"#,
                crate_name = crate_name,
            )
        };
        write_template(
            root,
            if token_template {
                "tests/token.rs"
            } else {
                "tests/basic.rs"
            },
            &basic_test,
            &mut created,
        )?;
    }

    Ok(ScaffoldResult {
        files_created: created,
    })
}

/// Configuration for plugin-rule scaffolding.
#[derive(Debug, Clone)]
pub struct PluginScaffoldConfig {
    /// Plugin project name (also used as directory name).
    pub name: String,
    /// If true, overwrite existing directory.
    pub force: bool,
}

/// The exact set of files `sdkt plugin init` generates. Pinned by a test so the
/// documented layout cannot silently drift.
pub const PLUGIN_SCAFFOLD_FILES: &[&str] = &[
    "Cargo.toml",
    "src/lib.rs",
    "src/plugin_abi.rs",
    "src/plugin_abi_wasm.rs",
    "plugin/plugin.toml",
    "plugin-wasm/plugin.toml",
    "README.md",
    "tests/rule_test.rs",
    ".gitignore",
];

/// The version of `sdkt-audit` a scaffolded plugin depends on.
///
/// The scaffolded crate is standalone (outside this workspace), so it cannot
/// use a `path` dependency; it consumes the published crate instead. This is
/// forwarded from the workspace version so it tracks release bumps; the crate
/// must be published before the workspace version moves past it.
const PLUGIN_AUDIT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Sanitize a crate name into a valid Rust library identifier
/// (`-` → `_`). Used for the `[lib] name` and derived identifiers.
fn plugin_lib_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Derive a unique rule id from a project name, e.g. `my-rule` → `MY-RULE-001`
/// (mirrors the reference rule `EXAMPLE-001`).
fn plugin_rule_id(name: &str) -> String {
    let base: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("{}-001", base)
}

/// Upper-camel identifier for the generated rule struct, e.g.
/// `my-rule` → `MyRule`.
fn plugin_struct_name(name: &str) -> String {
    let identifier: String = name
        .split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(|seg| {
            let mut it = seg.chars();
            let head = it.next().map(|c| c.to_ascii_uppercase()).unwrap_or('X');
            head.to_string() + &it.collect::<String>()
        })
        .collect();
    // `Self` is a reserved Rust identifier, so a project named `self` must not
    // emit `pub struct Self;`. Prefix it; all other names stay unchanged.
    if identifier == "Self" {
        format!("Plugin{identifier}")
    } else {
        identifier
    }
}

/// Human-readable plugin name, e.g. `my-rule` → `My Rule`.
fn plugin_display_name(name: &str) -> String {
    name.split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(|seg| {
            let mut it = seg.chars();
            let head = it.next().map(|c| c.to_ascii_uppercase()).unwrap_or('X');
            head.to_string() + &it.collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn validate_plugin_name(name: &str) -> io::Result<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic())
            .unwrap_or(false)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid plugin rule name '{}': use only letters, digits, '-' and '_', \
                 starting with a letter",
                name
            ),
        ));
    }
    Ok(())
}

/// Generate a new standalone `sdkt-audit` plugin rule crate.
///
/// The scaffold delivers a buildable rule derived from the in-tree reference
/// implementation (`crates/sdkt-audit-example-rule`): a `Cargo.toml` with the
/// correct `plugins`/`wasm-plugins` feature wiring, a placeholder `AuditRule`
/// whose id is derived from the project name, the native C-ABI and WASM ABI
/// exports, a `plugin/plugin.toml` for the pack/install flow, and a README
/// documenting build → pack → install → audit.
///
/// The crate is intentionally standalone (empty `[workspace]`, like
/// `crates/sdkt-playground`) so `cargo build --release --features plugins`
/// works out of the box wherever it is placed.
pub fn generate_plugin_project(config: &PluginScaffoldConfig) -> io::Result<ScaffoldResult> {
    let root = Path::new(&config.name);

    let package_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid project name"))?
        .to_string();
    validate_plugin_name(&package_name)?;

    if root.exists() && !config.force {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "directory '{}' already exists (use --force to overwrite)",
                config.name
            ),
        ));
    }

    let lib_name = plugin_lib_name(&package_name);
    let struct_name = plugin_struct_name(&package_name);
    let display_name = plugin_display_name(&package_name);
    let rule_id = plugin_rule_id(&package_name);
    let trigger = format!("sdkt_{lib_name}_trigger");
    let description = format!(
        "{rule_id}: TODO - replace the placeholder logic. Placeholder fires on functions named `{trigger}`."
    );
    let audit_version = PLUGIN_AUDIT_VERSION;

    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("plugin"))?;
    fs::create_dir_all(root.join("plugin-wasm"))?;
    fs::create_dir_all(root.join("tests"))?;

    let mut created = Vec::new();

    let cargo_toml = format!(
        r#"[package]
name = "{package_name}"
version = "0.1.0"
edition = "2021"
description = "{description}"
publish = false

[dependencies]
extism-pdk = {{ version = "1.4.1", optional = true }}
serde = {{ version = "1", optional = true, features = ["derive"] }}
serde_json = {{ version = "1", optional = true }}

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
sdkt-audit = {{ version = "{audit_version}" }}

[target.'cfg(not(target_arch = "wasm32"))'.dev-dependencies]
sdkt-audit = {{ version = "{audit_version}" }}

[features]
# Native shared-library plugin (Phase B): builds a loadable .so/.dylib/.dll.
plugins = ["sdkt-audit/plugins"]

# WebAssembly plugin (Phase C): builds a sandboxed .wasm module.
wasm-plugins = ["dep:extism-pdk", "dep:serde", "dep:serde_json", "sdkt-audit/wasm-plugins"]

[lib]
name = "{lib_name}"
# rlib for the compiled-in register() path, cdylib for the loadable artifact.
crate-type = ["rlib", "cdylib"]

# Standalone crate: opts out of any enclosing workspace so `cargo build` works
# from anywhere the project is placed (mirrors crates/sdkt-playground).
[workspace]
"#,
        package_name = package_name,
        description = description,
        lib_name = lib_name,
        audit_version = audit_version,
    );
    write_template(root, "Cargo.toml", &cargo_toml, &mut created)?;

    let lib_rs = format!(
        r#"//! {struct_name} — an `sdkt-audit` plugin rule scaffolded by `sdkt plugin init`.
//!
//! Demonstrates the plugin author workflow from `docs/plugins/plugin-authoring.md`:
//! 1. Implement the [`sdkt_audit::AuditRule`] trait.
//! 2. Register the rule via [`register`] (or the `sdkt_audit::register_rule!` macro).
//! 3. Emit a [`sdkt_audit::Finding`] when the rule's condition holds.
//!
//! Build the loadable native artifact with:
//!
//! ```bash
//! cargo build --release --features plugins
//! ```

#[cfg(not(target_arch = "wasm32"))]
use sdkt_audit::{{
    register_rule, AuditContext, AuditReport, AuditRule, BoxedRule, Finding, FnScan, Severity,
}};

/// {rule_id} — placeholder rule.
///
/// TODO: replace the scaffolded detection below with your real rule once the
/// crate builds and loads.
#[cfg(not(target_arch = "wasm32"))]
pub struct {struct_name};

#[cfg(not(target_arch = "wasm32"))]
impl AuditRule for {struct_name} {{
    fn id(&self) -> &'static str {{
        "{rule_id}"
    }}
    fn severity(&self) -> Severity {{
        Severity::Info
    }}
    fn description(&self) -> &'static str {{
        "{description}"
    }}

    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {{
        // TODO: implement your real detection logic here. The placeholder below
        // deliberately fires on any function whose name contains "{trigger}" so
        // the C-ABI / WASM wiring can be validated end-to-end before you replace
        // it with a real check.
        for s in scans {{
            if s.fn_name.contains("{trigger}") {{
                report.add(Finding {{
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    message: format!("{{}} matched trigger function `{{}}`", "{rule_id}", s.fn_name),
                    location: Some(s.fn_name.clone()),
                    line: None,
                }});
            }}
        }}
    }}
}}

/// Register this plugin's rule into the process-wide registry (Phase A).
#[cfg(not(target_arch = "wasm32"))]
pub fn register() {{
    register_rule(Box::new({struct_name}) as BoxedRule);
}}

/// C-ABI exports for native dynamic loading (Phase B).
#[cfg(all(feature = "plugins", not(target_arch = "wasm32")))]
mod plugin_abi;

/// JSON-ABI exports for sandboxed WASM loading (Phase C).
#[cfg(all(feature = "wasm-plugins", target_arch = "wasm32"))]
mod plugin_abi_wasm;
"#,
        struct_name = struct_name,
        rule_id = rule_id,
        description = description,
        trigger = trigger,
    );
    write_template(root, "src/lib.rs", &lib_rs, &mut created)?;

    let plugin_abi_rs = format!(
        r#"//! C-ABI exports for the {struct_name} plugin (Phase B dynamic loading).
//!
//! Compiled only with the `plugins` feature, turning this crate into a loadable
//! shared library (.so/.dylib/.dll). Reuses the in-crate rule logic through the
//! public `sdkt_audit` API — no rule duplication.

use std::ffi::{{CStr, CString}};
use std::os::raw::c_char;
use std::sync::Mutex;

use sdkt_audit::plugin_abi::{{
    abi_version_pack, SdktAuditFindingC, SdktAuditReportC, MAX_FINDINGS, SEVERITY_INFO,
}};
use sdkt_audit::{{AuditReport, AuditRule}};

use crate::{struct_name};

/// Source to analyze, refreshed on every [`sdkt_plugin_init`] call.
///
/// `Mutex<Option<String>>` instead of `OnceLock` so the plugin always operates
/// on the source supplied for the *current* audit execution, not a stale value
/// from a previous run.
static SOURCE: Mutex<Option<String>> = Mutex::new(None);

/// Plugin ABI version (must match the host's `SDKT_AUDIT_ABI_MAJOR`).
///
/// # Safety
/// Standard C-ABI export; returns a packed `u32`. No pointers touched.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_abi_version() -> u32 {{
    abi_version_pack()
}}

/// Rule id `{rule_id}`.
///
/// # Safety
/// Returns a static C string with static lifetime — valid for the program.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_id() -> *const c_char {{
    static ID: &[u8] = b"{rule_id}\0";
    ID.as_ptr() as *const c_char
}}

/// Severity: info.
///
/// # Safety
/// Returns a constant `u32`.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_severity() -> u32 {{
    SEVERITY_INFO
}}

/// Human-readable description.
///
/// # Safety
/// Returns a static C string with static lifetime.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_description() -> *const c_char {{
    static DESC: &[u8] = b"{description}\0";
    DESC.as_ptr() as *const c_char
}}

/// Cache the contract source to be analyzed.
///
/// # Safety
/// `src` must be a valid NUL-terminated C string for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_init(src: *const c_char) -> i32 {{
    if src.is_null() {{
        return 1;
    }}
    match unsafe {{ CStr::from_ptr(src) }}.to_str() {{
        Ok(s) => {{
            if let Ok(mut lock) = SOURCE.lock() {{
                *lock = Some(s.to_string());
                0
            }} else {{
                1
            }}
        }}
        Err(_) => 1,
    }}
}}

/// Run this plugin's rule over the cached source and write findings into `report`.
///
/// # Safety
/// `report` must point to a valid, mutable `SdktAuditReportC`.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_check(report: *mut SdktAuditReportC) -> i32 {{
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {{
        if report.is_null() {{
            return 1;
        }}

        let src = {{
            let lock = match SOURCE.lock() {{
                Ok(l) => l,
                Err(_) => return 2,
            }};
            match &*lock {{
                Some(s) => s.clone(),
                None => return 2,
            }}
        }};

        // Run ONLY this plugin's own rule (via the in-crate `{struct_name}`),
        // never the global registry, to avoid re-entrant recursion when the host
        // invokes this symbol during an `audit_source_with` run.
        let scans = match sdkt_audit::scan_all_functions_str(&src) {{
            Some(s) => s,
            None => return 3,
        }};
        let ctx = sdkt_audit::AuditContext {{ spec: None }};
        let mut local = AuditReport::default();
        {struct_name}.check(&scans, &ctx, &mut local);

        let out = unsafe {{ &mut *report }};
        out.count = 0;
        for f in local.findings {{
            if out.count >= MAX_FINDINGS {{
                break;
            }}
            let rule_id = match CString::new(f.rule_id) {{
                Ok(c) => c,
                Err(_) => continue,
            }};
            let message = match CString::new(f.message) {{
                Ok(c) => c,
                Err(_) => continue,
            }};
            let location = f
                .location
                .as_ref()
                .and_then(|l| CString::new(l.clone()).ok());
            let slot: &mut SdktAuditFindingC = &mut out.findings[out.count];
            slot.rule_id = rule_id.into_raw() as *const c_char;
            slot.severity = match f.severity {{
                sdkt_audit::Severity::Critical => 0,
                sdkt_audit::Severity::Info => 2,
                sdkt_audit::Severity::Warning => 1,
            }};
            slot.message = message.into_raw() as *const c_char;
            slot.location = location
                .map(|c| c.into_raw() as *const c_char)
                .unwrap_or(std::ptr::null());
            out.count += 1;
        }}
        0
    }}));

    res.unwrap_or(4)
}}

/// Optional cleanup (no-op: `SOURCE` is dropped at process exit).
///
/// # Safety
/// Standard C-ABI export.
#[no_mangle]
pub unsafe extern "C" fn sdkt_plugin_free() {{}}
"#,
        struct_name = struct_name,
        rule_id = rule_id,
        description = description,
    );
    write_template(root, "src/plugin_abi.rs", &plugin_abi_rs, &mut created)?;

    let plugin_abi_wasm_rs = format!(
        r#"//! Extism PDK exports for the WASM plugin architecture (Phase C).
//!
//! When built for wasm32, this module exports the required ABI functions so the
//! `sdkt-audit` host can load it.
//!
//! Deliberately self-contained: it does NOT import from `sdkt-audit` to keep
//! the dependency graph free of host-side crates (syn, sdkt-wasm, etc.) that do
//! not compile cleanly for wasm32-unknown-unknown.

use extism_pdk::*;
use serde::{{Deserialize, Serialize}};

// Mirror of host-side ABI constants (kept local to avoid importing sdkt-audit).
const SDKT_AUDIT_WASM_ABI_MAJOR: i64 = 1;
const SEVERITY_INFO: u32 = 2;

// ── Wire types (must match host's WasmCheckInput / WasmFinding) ────────────

/// Minimal projection of `FnScan` — only what the rule needs.
#[derive(Deserialize)]
pub struct FnScanInput {{
    pub fn_name: String,
}}

#[derive(Deserialize)]
pub struct WasmCheckInput {{
    pub scans: Vec<FnScanInput>,
}}

#[derive(Serialize)]
pub struct WasmFinding {{
    pub rule_id: String,
    pub severity: u32,
    pub message: String,
    pub location: Option<String>,
}}

// ── ABI exports ─────────────────────────────────────────────────────────────

#[plugin_fn]
pub fn sdkt_plugin_abi_version() -> FnResult<i64> {{
    Ok(SDKT_AUDIT_WASM_ABI_MAJOR)
}}

#[plugin_fn]
pub fn sdkt_plugin_id() -> FnResult<String> {{
    Ok("{rule_id}".to_string())
}}

#[plugin_fn]
pub fn sdkt_plugin_severity() -> FnResult<i64> {{
    Ok(SEVERITY_INFO as i64)
}}

#[plugin_fn]
pub fn sdkt_plugin_description() -> FnResult<String> {{
    Ok("{description}".into())
}}

#[plugin_fn]
pub fn sdkt_plugin_check(input_json: String) -> FnResult<String> {{
    let input: WasmCheckInput = serde_json::from_str(&input_json)?;

    let findings: Vec<WasmFinding> = input
        .scans
        .iter()
        .filter(|s| s.fn_name.contains("{trigger}"))
        .map(|s| WasmFinding {{
            rule_id: "{rule_id}".to_string(),
            severity: SEVERITY_INFO,
            message: format!("{{}} matched trigger function `{{}}`", "{rule_id}", s.fn_name),
            location: Some(s.fn_name.clone()),
        }})
        .collect();

    Ok(serde_json::to_string(&findings)?)
}}
"#,
        rule_id = rule_id,
        description = description,
        trigger = trigger,
    );
    write_template(
        root,
        "src/plugin_abi_wasm.rs",
        &plugin_abi_wasm_rs,
        &mut created,
    )?;

    // Name the artifact for the host platform (libmy_rule.so on Linux,
    // libmy_rule.dylib on macOS, my_rule.dll on Windows) so the generated
    // plugin.toml and README point at the file `cargo build` actually produces.
    let artifact = format!(
        "{}{lib_name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let plugin_toml = format!(
        r#"id = "{lib_name}"
name = "{display_name}"
version = "0.1.0"
author = "your-name"
description = "{description}"
kind = "native"
artifact = "{artifact}"
abi_major = 1
abi_minor = 0
"#,
        lib_name = lib_name,
        display_name = display_name,
        description = description,
        artifact = artifact,
    );
    write_template(root, "plugin/plugin.toml", &plugin_toml, &mut created)?;

    // The same rule also targets WASM (Phase C): `--features wasm-plugins`
    // produces a sandboxed .wasm module, so stage a matching manifest with the
    // correct kind/extension. Otherwise pack/install of the .wasm artifact
    // would fail the store's kind-vs-extension validation.
    let wasm_plugin_toml = format!(
        r#"id = "{lib_name}"
name = "{display_name}"
version = "0.1.0"
author = "your-name"
description = "{description}"
kind = "wasm"
artifact = "{lib_name}.wasm"
abi_major = 1
abi_minor = 0
"#,
        lib_name = lib_name,
        display_name = display_name,
        description = description,
    );
    write_template(
        root,
        "plugin-wasm/plugin.toml",
        &wasm_plugin_toml,
        &mut created,
    )?;

    let readme = format!(
        r#"# {display_name}

A scaffolded [`sdkt-audit`](https://crates.io/crates/sdkt-audit) plugin rule
(rule id `{rule_id}`, plugin id `{lib_name}`), generated by `sdkt plugin init`.

This crate builds as:

- an **rlib** by default, for the compiled-in `register()` path (Phase A), and
- a **cdylib** shared library with `--features plugins` (native, Phase B), or
- a **wasm32** module with `--features wasm-plugins` (WASM, Phase C).

## Layout

- `src/lib.rs` — the [`AuditRule`] implementation with a TODO-marked `check()`.
- `src/plugin_abi.rs` — native C-ABI exports (`plugins` feature).
- `src/plugin_abi_wasm.rs` — WASM JSON-ABI exports (`wasm-plugins` feature).
- `plugin/plugin.toml` — metadata for the pack/install flow (native).
- `plugin-wasm/plugin.toml` — metadata for the pack/install flow (WASM).

## Workflow

### 1. Build the rule

```bash
cargo build --release --features plugins
```

Produces `target/release/{artifact}`.

### 2. Stage the artifact next to `plugin.toml`

```bash
mkdir -p plugin
cp target/release/{artifact} plugin/
```

### 3. Pack a portable bundle (optional)

```bash
sdkt plugin pack plugin/ --output {lib_name}-0.1.0.sdktplugin
```

### 4. Install into the local store

```bash
sdkt plugin install plugin/{artifact}
```

### 5. Run the rule against a contract

```bash
sdkt audit path/to/contract.rs --rules {lib_name}
```

`--rules {lib_name}` resolves the plugin id to the installed artifact. You can
also point it at the artifact directly: `--rules plugin/{artifact}`.

### 6. WASM plugin (Phase C, optional)

The same rule also builds as a sandboxed `.wasm` module. Build it and stage the
artifact next to the pre-staged WASM manifest (`plugin-wasm/plugin.toml`,
`kind = "wasm"`):

```bash
rustup target add wasm32-wasip1
cargo build --release --target wasm32-wasip1 --features wasm-plugins
mkdir -p plugin-wasm
cp target/wasm32-wasip1/release/{lib_name}.wasm plugin-wasm/
```

Then pack or install exactly as above, passing `plugin-wasm/` instead of
`plugin/`:

```bash
sdkt plugin pack plugin-wasm/ --output {lib_name}-wasm-0.1.0.sdktplugin
sdkt plugin install plugin-wasm/{lib_name}.wasm
```

## Testing

```bash
cargo test --features plugins
```

The scaffold ships `tests/rule_test.rs` which proves the placeholder rule is
wired: it must produce exactly one finding when a function name contains
`{trigger}`, and stay silent otherwise. Replace that logic with your real check,
then update the test.

See `docs/plugins/plugin-authoring.md` in the Soroban DevKit repository for the full
authoring guide.
"#,
        display_name = display_name,
        rule_id = rule_id,
        lib_name = lib_name,
        trigger = trigger,
        artifact = artifact,
    );
    write_template(root, "README.md", &readme, &mut created)?;

    let rule_test = format!(
        r#"//! Integration test for the scaffolded plugin rule.
//!
//! Proves the placeholder rule is wired end-to-end: a trivially matching
//! function name produces a finding, while a non-matching name stays silent.
//! Run with `cargo test --features plugins`.

use {lib_name}::{struct_name};
use sdkt_audit::{{AuditContext, AuditReport, AuditRule, FnScan}};

/// A function whose name contains the trigger word must produce exactly one
/// finding carrying the rule id.
#[test]
fn rule_fires_on_trigger_function() {{
    let scans = vec![FnScan {{
        fn_name: format!("{{}}_admin", "{trigger}"),
        require_auth: 0,
        invoke_contract: 0,
        bound: Default::default(),
        usage: Default::default(),
        division_before_multiplication: false,
        external_call_before_state_write: false,
        state_writes: 0,
        is_entrypoint: true,
        returns_value: false,
        start_line: None,
    }}];
    let ctx = AuditContext {{ spec: None }};
    let mut report = AuditReport::default();
    {struct_name}.check(&scans, &ctx, &mut report);
    assert_eq!(
        report.summary.total, 1,
        "placeholder rule must fire on a matching function"
    );
    assert_eq!(report.findings[0].rule_id, "{rule_id}");
}}

/// A function whose name does **not** contain the trigger word must produce
/// zero findings.
#[test]
fn rule_silent_on_normal_function() {{
    let scans = vec![FnScan {{
        fn_name: "balance_of".to_string(),
        require_auth: 0,
        invoke_contract: 0,
        bound: Default::default(),
        usage: Default::default(),
        division_before_multiplication: false,
        external_call_before_state_write: false,
        state_writes: 0,
        is_entrypoint: true,
        returns_value: false,
        start_line: None,
    }}];
    let ctx = AuditContext {{ spec: None }};
    let mut report = AuditReport::default();
    {struct_name}.check(&scans, &ctx, &mut report);
    assert!(report.is_clean());
}}
"#,
        lib_name = lib_name,
        struct_name = struct_name,
        rule_id = rule_id,
        trigger = trigger,
    );
    write_template(root, "tests/rule_test.rs", &rule_test, &mut created)?;

    write_template(root, ".gitignore", "/target\n/.sdkt\n/plugin/*.so\n/plugin/*.dylib\n/plugin/*.dll\n/plugin/*.wasm\n/plugin-wasm/*.wasm\n*.sdktplugin\n", &mut created)?;

    Ok(ScaffoldResult {
        files_created: created,
    })
}

fn write_template(
    root: &Path,
    rel_path: &str,
    content: &str,
    created: &mut Vec<String>,
) -> io::Result<()> {
    fs::write(root.join(rel_path), content)?;
    created.push(rel_path.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DevKitConfig;
    use std::path::PathBuf;

    fn tmp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("sdkt_test_{}", name));
        let _ = fs::remove_dir_all(&p);
        p
    }

    fn cfg(path: &Path, minimal: bool, force: bool) -> ScaffoldConfig {
        ScaffoldConfig {
            name: path.to_string_lossy().to_string(),
            minimal,
            force,
            template: "hello".to_string(),
        }
    }

    #[test]
    fn full_scaffold_creates_all_files() {
        let p = tmp_dir("full");
        let res = generate_project(&cfg(&p, false, false)).unwrap();
        assert!(p.join("Cargo.toml").exists());
        assert!(p.join("src/lib.rs").exists());
        assert!(p.join(".sdkt.toml").exists());
        assert!(p.join("README.md").exists());
        assert!(p.join(".gitignore").exists());
        assert!(p.join("tests/basic.rs").exists());
        assert_eq!(res.files_created.len(), 6);
        let config = DevKitConfig::from_file(p.join(".sdkt.toml")).unwrap();
        assert_eq!(
            config.network.rpc_url,
            "https://soroban-testnet.stellar.org"
        );
        assert_eq!(
            config.network.passphrase,
            "Test SDF Network ; September 2015"
        );
        let readme = fs::read_to_string(p.join("README.md")).unwrap();
        assert!(readme.contains("## Deploy to Testnet"));
        assert!(readme.contains("sdkt identity generate my-dev"));
        assert!(readme
            .contains("sdkt network add testnet --rpc-url https://soroban-testnet.stellar.org"));
        assert!(readme.contains("sdkt invoke <CONTRACT_ID> hello"));
        assert_eq!(
            config.contracts.get("main").map(|c| c.path.as_str()),
            Some(".")
        );
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn token_scaffold_creates_token_files_and_functions() {
        let p = tmp_dir("token");
        let res = generate_project(&ScaffoldConfig {
            name: p.to_string_lossy().to_string(),
            minimal: false,
            force: false,
            template: "token".to_string(),
        })
        .unwrap();

        assert!(p.join("tests/token.rs").exists());
        assert!(!p.join("tests/basic.rs").exists());
        assert_eq!(res.files_created.len(), 6);
        let lib = fs::read_to_string(p.join("src/lib.rs")).unwrap();
        for function in [
            "mint",
            "transfer",
            "balance_of",
            "name",
            "symbol",
            "decimals",
        ] {
            assert!(
                lib.contains(&format!("fn {function}")),
                "missing {function}"
            );
        }
        let readme = fs::read_to_string(p.join("README.md")).unwrap();
        assert!(readme.contains("not a production or audited token"));
        assert!(!readme.contains("SEP-41 compliant"));
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn force_regeneration_from_hello_to_token_removes_only_stale_test() {
        let p = tmp_dir("force-hello-to-token");
        generate_project(&cfg(&p, false, false)).unwrap();
        generate_project(&ScaffoldConfig {
            name: p.to_string_lossy().to_string(),
            minimal: false,
            force: true,
            template: "token".to_string(),
        })
        .unwrap();

        assert!(!p.join("tests/basic.rs").exists());
        assert!(p.join("tests/token.rs").exists());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn force_regeneration_from_token_to_hello_removes_only_stale_test() {
        let p = tmp_dir("force-token-to-hello");
        generate_project(&ScaffoldConfig {
            name: p.to_string_lossy().to_string(),
            minimal: false,
            force: false,
            template: "token".to_string(),
        })
        .unwrap();
        generate_project(&cfg(&p, false, true)).unwrap();

        assert!(p.join("tests/basic.rs").exists());
        assert!(!p.join("tests/token.rs").exists());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn minimal_scaffold_omits_extras() {
        let p = tmp_dir("minimal");
        let res = generate_project(&cfg(&p, true, false)).unwrap();
        assert!(p.join("Cargo.toml").exists());
        assert!(p.join("src/lib.rs").exists());
        assert!(p.join(".sdkt.toml").exists());
        assert!(!p.join("README.md").exists());
        assert!(!p.join(".gitignore").exists());
        assert!(!p.join("tests").exists());
        assert_eq!(res.files_created.len(), 3);
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn rejects_existing_dir() {
        let p = tmp_dir("exists");
        fs::create_dir_all(&p).unwrap();
        let err = generate_project(&cfg(&p, false, false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn force_overwrites_existing() {
        let p = tmp_dir("force");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("user_file.txt"), "keep me").unwrap();
        let res = generate_project(&cfg(&p, false, true)).unwrap();
        assert!(res.files_created.len() >= 6);
        // User file not deleted
        assert!(p.join("user_file.txt").exists());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn cargo_toml_has_no_std_profile() {
        let p = tmp_dir("profile");
        generate_project(&cfg(&p, true, false)).unwrap();
        let content = fs::read_to_string(p.join("Cargo.toml")).unwrap();
        assert!(content.contains("[profile.release]"));
        assert!(content.contains("panic = \"abort\""));
        let _ = fs::remove_dir_all(&p);
    }

    /// Protocol 28: the generated manifest must target `soroban-sdk` 28.x and
    /// therefore route through the canonical `stellar contract build` path that
    /// `sdkt build` selects for v28 contracts. The README must also point at the
    /// real artifact directory (`wasm32v1-none`), not the legacy
    /// `wasm32-unknown-unknown`.
    #[test]
    fn scaffold_targets_protocol_28_and_routes_to_canonical_build() {
        let p = tmp_dir("protocol28");
        generate_project(&cfg(&p, false, false)).unwrap();
        let cargo = fs::read_to_string(p.join("Cargo.toml")).unwrap();

        assert!(
            cargo.contains(&format!(
                "soroban-sdk = \"={SCAFFOLD_SOROBAN_SDK_VERSION}\""
            )),
            "{cargo}"
        );
        assert_eq!(
            SCAFFOLD_SOROBAN_SDK_VERSION.split('.').next(),
            Some("28"),
            "generated projects must target Protocol 28"
        );

        // The generated manifest is what `sdkt build` reads to pick a build
        // system: a >= 28 requirement must select the canonical v28 path.
        assert!(
            crate::build::requires_v28_build_system(&p),
            "generated project must require the Protocol 28 build path"
        );

        let readme = fs::read_to_string(p.join("README.md")).unwrap();
        assert!(
            readme.contains("target/wasm32v1-none/release/"),
            "README must point at the real artifact dir: {readme}"
        );
        assert!(
            !readme.contains("wasm32-unknown-unknown"),
            "README must not reference the legacy wasm target: {readme}"
        );

        let _ = fs::remove_dir_all(&p);
    }

    /// #111: the generated manifest must pin the verified soroban-sdk exactly
    /// (a caret requirement floats onto a `soroban-env-host` whose open
    /// `ed25519-dalek` range breaks `cargo test`), and build a `lib` so the
    /// generated integration test can link the crate.
    #[test]
    fn cargo_toml_pins_verified_sdk_and_links_for_tests() {
        let p = tmp_dir("sdkpin");
        generate_project(&cfg(&p, false, false)).unwrap();
        let cargo = fs::read_to_string(p.join("Cargo.toml")).unwrap();
        let pinned = format!("soroban-sdk = \"={SCAFFOLD_SOROBAN_SDK_VERSION}\"");
        let dev_pinned = format!(
            "soroban-sdk = {{ version = \"={SCAFFOLD_SOROBAN_SDK_VERSION}\", features = [\"testutils\"] }}"
        );
        assert!(cargo.contains(&pinned), "{cargo}");
        assert!(cargo.contains(&dev_pinned), "{cargo}");
        assert!(
            cargo.contains("crate-type = [\"lib\", \"cdylib\"]"),
            "{cargo}"
        );
        let rust = format!("rust-version = \"{SCAFFOLD_RUST_VERSION}\"");
        assert!(cargo.contains(&rust), "{cargo}");

        let test = fs::read_to_string(p.join("tests/basic.rs")).unwrap();
        assert!(test.contains("env.register(Contract, ())"), "{test}");
        assert!(
            !test.contains("register_contract"),
            "deprecated since soroban-sdk 22"
        );
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn lib_rs_is_no_std() {
        let p = tmp_dir("nostd");
        generate_project(&cfg(&p, true, false)).unwrap();
        let content = fs::read_to_string(p.join("src/lib.rs")).unwrap();
        assert!(content.contains("#![no_std]"));
        assert!(content.contains("soroban_sdk"));
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn hyphenated_name_produces_valid_crate() {
        let p = tmp_dir("hyphen-test");
        generate_project(&cfg(&p, false, false)).unwrap();
        let test_content = fs::read_to_string(p.join("tests/basic.rs")).unwrap();
        // Rust crate names use underscores
        assert!(test_content.contains("sdkt_test_hyphen_test"));
        let _ = fs::remove_dir_all(&p);
    }

    fn pcfg(path: &Path, force: bool) -> PluginScaffoldConfig {
        PluginScaffoldConfig {
            name: path.to_string_lossy().to_string(),
            force,
        }
    }

    /// Temp dir whose *basename* is exactly `name` (the plugin scaffold derives
    /// the package name from the directory name, so a `sdkt_test_` prefix would
    /// leak into the generated crate).
    fn tmp_plugin(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn plugin_scaffold_creates_documented_layout() {
        let p = tmp_dir("plugin-layout");
        let res = generate_plugin_project(&pcfg(&p, false)).unwrap();
        for f in PLUGIN_SCAFFOLD_FILES {
            assert!(p.join(f).exists(), "missing scaffolded file: {f}");
        }
        assert_eq!(
            res.files_created, PLUGIN_SCAFFOLD_FILES,
            "scaffolded file set must match the documented layout"
        );
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_scaffold_derives_rule_id_from_name() {
        let p = tmp_plugin("plugin-rule-id");
        generate_plugin_project(&pcfg(&p, false)).unwrap();
        let lib = fs::read_to_string(p.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("PLUGIN-RULE-ID-001"),
            "rule id derived from project name"
        );
        assert!(lib.contains("pub struct PluginRuleId;"));
        let abi = fs::read_to_string(p.join("src/plugin_abi.rs")).unwrap();
        assert!(abi.contains("PLUGIN-RULE-ID-001\\0"));
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_scaffold_wires_standalone_cargo_toml() {
        let p = tmp_plugin("plugin-cargo");
        generate_plugin_project(&pcfg(&p, false)).unwrap();
        let cargo = fs::read_to_string(p.join("Cargo.toml")).unwrap();
        // Standalone crate: must opt out of any enclosing workspace.
        assert!(cargo.contains("[workspace]"));
        assert!(cargo.contains("sdkt-audit"));
        assert!(cargo.contains("plugins = [\"sdkt-audit/plugins\"]"));
        assert!(cargo.contains("crate-type = [\"rlib\", \"cdylib\"]"));
        assert!(cargo.contains("name = \"plugin_cargo\""));
        let toml = fs::read_to_string(p.join("plugin/plugin.toml")).unwrap();
        assert!(toml.contains("id = \"plugin_cargo\""));
        let artifact = format!(
            "{}{}{}",
            std::env::consts::DLL_PREFIX,
            "plugin_cargo",
            std::env::consts::DLL_SUFFIX
        );
        assert!(toml.contains(&format!("artifact = \"{artifact}\"")));
        // WASM manifest mirrors the native one but with kind/extension matched.
        let wasm = fs::read_to_string(p.join("plugin-wasm/plugin.toml")).unwrap();
        assert!(wasm.contains("kind = \"wasm\""));
        assert!(wasm.contains("artifact = \"plugin_cargo.wasm\""));
        assert!(wasm.contains("abi_major = 1"));
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_scaffold_rejects_existing_dir() {
        let p = tmp_dir("plugin-exists");
        fs::create_dir_all(&p).unwrap();
        let err = generate_plugin_project(&pcfg(&p, false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_scaffold_force_overwrites_existing() {
        let p = tmp_dir("plugin-force");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("user_file.txt"), "keep me").unwrap();
        let res = generate_plugin_project(&pcfg(&p, true)).unwrap();
        assert!(p.join("Cargo.toml").exists());
        // User file not deleted
        assert!(p.join("user_file.txt").exists());
        assert_eq!(res.files_created.len(), PLUGIN_SCAFFOLD_FILES.len());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_scaffold_rejects_invalid_names() {
        let p = tmp_plugin("plugin bad name");
        let err = generate_plugin_project(&pcfg(&p, false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // First char must be a letter.
        let p2 = tmp_plugin("9bad");
        assert!(generate_plugin_project(&pcfg(&p2, false)).is_err());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn plugin_struct_name_avoids_reserved_identifier() {
        // `self` must not yield `pub struct Self;` (Self is a Rust keyword).
        assert_eq!(plugin_struct_name("self"), "PluginSelf");
        // All other names keep their existing derived identifier.
        assert_eq!(plugin_struct_name("self-rule"), "SelfRule");
        assert_eq!(plugin_struct_name("my-rule"), "MyRule");
        assert_eq!(plugin_struct_name("snake_case_rule"), "SnakeCaseRule");
    }

    #[test]
    fn plugin_scaffold_readme_documents_workflow() {
        let p = tmp_dir("plugin-readme");
        generate_plugin_project(&pcfg(&p, false)).unwrap();
        let readme = fs::read_to_string(p.join("README.md")).unwrap();
        assert!(readme.contains("cargo build --release --features plugins"));
        assert!(readme.contains("sdkt plugin pack"));
        assert!(readme.contains("sdkt plugin install"));
        assert!(readme.contains("sdkt audit path/to/contract.rs --rules"));
        let _ = fs::remove_dir_all(&p);
    }
}
