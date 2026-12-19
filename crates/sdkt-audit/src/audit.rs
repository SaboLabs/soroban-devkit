//! Audit engine: rule trait, AST scanner, and entry points.

use std::collections::{HashMap, HashSet};

use sdkt_wasm::ContractSpec;
use syn::visit::{self, Visit};
use syn::{Expr, ExprCall, ExprMethodCall, FnArg, Item, Local, Pat};

use crate::error::AuditError;
use crate::types::{AuditReport, Severity};

/// Context passed to every rule. `spec` is `Some` when an ABI is available,
/// allowing rules to cross-check source against the declared `ContractSpec`.
pub struct AuditContext<'a> {
    pub spec: Option<&'a ContractSpec>,
}

/// A single static-analysis rule.
///
/// Rules are pure: they receive a pre-scanned view of the program
/// (`&[FnScan]`) plus optional ABI context, and push findings into the report.
pub trait AuditRule {
    /// Stable identifier, e.g. `AUTH-001`. Used by `--disable`.
    fn id(&self) -> &'static str;
    /// Severity this rule emits at.
    fn severity(&self) -> Severity;
    /// Human-readable description of what the rule checks.
    fn description(&self) -> &'static str;
    /// The code pattern this rule flags, in prose. Shown by
    /// `sdkt audit --explain <RULE_ID>` under "Flags".
    ///
    /// The default keeps existing plugin rules compiling unchanged; they
    /// simply report "not documented" until their authors override it.
    fn flags(&self) -> &'static str {
        "not documented"
    }
    /// Minimal Soroban fragment this rule would flag. Shown by
    /// `sdkt audit --explain <RULE_ID>` as "Example (vulnerable)".
    ///
    /// The default keeps existing plugin rules compiling unchanged; they
    /// simply report "not documented" until their authors override it.
    fn example_vulnerable(&self) -> &'static str {
        "not documented"
    }
    /// The same fragment with the flagged pattern fixed, so this rule
    /// would pass it. Shown by `sdkt audit --explain <RULE_ID>` as
    /// "Example (fixed)".
    ///
    /// The default keeps existing plugin rules compiling unchanged; they
    /// simply report "not documented" until their authors override it.
    fn example_fixed(&self) -> &'static str {
        "not documented"
    }
    /// Run the rule over the scanned functions and record findings.
    fn check(&self, scans: &[FnScan], ctx: &AuditContext, report: &mut AuditReport);
}

/// Event types for CEI (Checks-Effects-Interactions) ordering tracking.
///
/// CEI-001 tracks these events in source order within a function to detect
/// reentrancy-precondition hazards: when an external contract invocation
/// appears before a state write in the same function.
///
/// See [`crate::rules::Cei001`] for heuristic scope and recognized patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderEvent {
    /// External contract invocation (invoke_contract, invoke_contract_light, etc.)
    ExternalCall,
    /// State write operation (storage().set, storage().write, etc.)
    StateWrite,
}

/// Per-function scan result.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FnScan {
    pub fn_name: String,
    pub require_auth: usize,
    pub invoke_contract: usize,
    /// Local bindings (let-bindings + parameters) eligible for move tracking.
    pub bound: HashSet<String>,
    /// Argument-usage count per bound local (move heuristic signal).
    pub usage: HashMap<String, usize>,
    /// True when a division result is subsequently multiplied in this function.
    #[serde(default)]
    pub division_before_multiplication: bool,
    /// True when a recognized external call precedes a recognized state write
    /// in source order within this function (CEI-001 heuristic hazard).
    ///
    /// This is a static-analysis signal only; it does not prove reentrancy or
    /// exploitability. See [`crate::rules::Cei001`] for heuristic scope and limitations.
    #[serde(default)]
    pub external_call_before_state_write: bool,
    /// Number of recognized state-write operations in this function.
    ///
    /// Uses the same recognized method names as CEI-001
    /// ([`FnVisitor::detect_state_write`]). A function with zero writes and
    /// zero external calls is a read-only accessor: it cannot be a
    /// missing-authorization defect, so AUTH-001/AUTH-004 demote it instead of
    /// reporting it at `critical`.
    #[serde(default)]
    pub state_writes: usize,
    /// True when the function is a contract entrypoint: a method inside a
    /// `#[contractimpl]` impl block. Soroban contracts only expose such
    /// methods to external callers; plain `fn` items and methods of
    /// un-annotated impls are internal helpers, and authorization is the
    /// responsibility of the entrypoint that calls them.
    #[serde(default)]
    pub is_entrypoint: bool,
    /// True when the declared return type carries a value (not absent, not `()`).
    /// Combined with zero side effects this is positive evidence of a
    /// read-only accessor.
    #[serde(default)]
    pub returns_value: bool,
    /// 1-based start line of the function signature in the audited source,
    /// from the `syn` span. `None` when unknown (e.g. scans constructed by
    /// plugin authors or deserialized from older payloads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
}

impl FnScan {
    fn new(fn_name: String) -> Self {
        Self {
            fn_name,
            require_auth: 0,
            invoke_contract: 0,
            bound: HashSet::new(),
            usage: HashMap::new(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: false,
            returns_value: false,
            start_line: None,
        }
    }

    /// True when the function mutates state or reaches an external contract.
    ///
    /// A pure accessor performs neither, so a name-based privileged match on
    /// such a function is not evidence of a missing-authorization defect.
    pub fn performs_side_effect(&self) -> bool {
        self.state_writes > 0 || self.invoke_contract > 0
    }

    /// Severity for a name-based privileged-match finding (AUTH-001/AUTH-004).
    ///
    /// Mapping (documented in `docs/reference/cli.md`):
    /// - not an entrypoint (plain `fn` / non-`#[contractimpl]` method) → `info`:
    ///   external callers cannot reach it; its caller entrypoint holds the auth
    ///   responsibility. The finding stays visible; nothing is deleted.
    /// - entrypoint with a recognized side effect (state write or external
    ///   call) → `critical` (current behavior, e.g. unguarded `mint`,
    ///   `set_admin`, `pause`).
    /// - entrypoint returning a value with no recognized side effect → `info`:
    ///   positive evidence of a read-only getter (`get_paused`, `admin_balance`).
    /// - entrypoint returning nothing with no *recognized* side effect →
    ///   `critical`: a setter may write through an unrecognized helper; staying
    ///   loud is the conservative choice.
    pub(crate) fn privileged_match_severity(&self) -> Severity {
        if !self.is_entrypoint {
            return Severity::Info;
        }
        if self.performs_side_effect() {
            return Severity::Critical;
        }
        if self.returns_value {
            return Severity::Info;
        }
        Severity::Critical
    }
}

/// Returns true for `require_auth` and its variants.
fn is_auth_fn(name: &str) -> bool {
    matches!(
        name,
        "require_auth" | "require_auth_for_args" | "require_auth_for_caller"
    )
}

/// Heuristic: does this function name look privileged/admin?
///
/// Name-only signal. Callers combine it with observed behavior
/// ([`FnScan::performs_side_effect`]) before assigning severity: a
/// read-only accessor whose name happens to contain one of these substrings
/// is not a missing-authorization defect.
pub(crate) fn is_privileged(name: &str) -> bool {
    let n = unqualified(name).to_lowercase();
    n == "initialize"
        || n.starts_with("initialize_")
        || n == "init"
        || n.starts_with("init_")
        // Admin setter shapes: `set_owner`, `set_fee`, `grant_role`,
        // `revoke_role` and friends are the common unguarded-write pattern
        // (issue #311 false-negative half).
        || n.starts_with("set_")
        || n.starts_with("grant_")
        || n.starts_with("revoke_")
        || [
            "admin",
            "mint",
            "burn",
            "pause",
            "unpause",
            "upgrade",
            "withdraw",
            "configure",
            "freeze",
            "ban",
            "set_admin",
            "owner_set",
            "transfer_ownership",
            "change_owner",
            "set_auth",
            "drain",
        ]
        .iter()
        .any(|p| n.contains(p))
}

/// Heuristic: does this name denote an initialize-style entrypoint?
pub(crate) fn is_initialize(name: &str) -> bool {
    let n = unqualified(name).to_lowercase();
    n == "initialize" || n.starts_with("initialize_") || n == "init" || n.starts_with("init_")
}

/// Strip a `Type::` prefix so heuristics match the bare method name.
pub(crate) fn unqualified(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// `syn` visitor that walks a function body and records auth/invoke calls and
/// argument usages of local bindings.
struct FnVisitor<'a> {
    scan: &'a mut FnScan,
    divided_bindings: HashSet<String>,
    /// Bindings currently known to hold a compile-time constant, so that
    /// `x /= 2` on a constant-only binding keeps the constant-division
    /// exemption.
    constant_bindings: HashSet<String>,
    /// Ordered sequence of CEI events (external calls and state writes) in source order.
    order_events: &'a mut Vec<OrderEvent>,
}

impl<'ast, 'a> Visit<'ast> for FnVisitor<'a> {
    fn visit_local(&mut self, node: &'ast Local) {
        if let Pat::Ident(pat) = &node.pat {
            let name = pat.ident.to_string();
            self.scan.bound.insert(name.clone());
            if let Some(init) = &node.init {
                if is_constant_expr(&init.expr) {
                    self.constant_bindings.insert(name.clone());
                } else {
                    self.constant_bindings.remove(&name);
                }
                if expr_contains_division(&init.expr)
                    || expr_uses_any(&init.expr, &self.divided_bindings)
                {
                    self.divided_bindings.insert(name);
                } else {
                    self.divided_bindings.remove(&name);
                }
            }
        }
        visit::visit_local(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        // Compound assignment (`x /= y`, `x *= y`). `syn` 2 models these as
        // `ExprBinary` with `DivAssign` / `MulAssign`.
        match node.op {
            syn::BinOp::DivAssign(_) => {
                if let Some(name) = assigned_ident(&node.left) {
                    let constant_only =
                        self.constant_bindings.contains(&name) && is_constant_expr(&node.right);
                    if constant_only {
                        // Constant-only division: exempt, like `5 / 2`.
                    } else {
                        self.divided_bindings.insert(name.clone());
                        self.constant_bindings.remove(&name);
                    }
                }
            }
            syn::BinOp::MulAssign(_) => {
                if expr_contains_division(&node.left)
                    || expr_contains_division(&node.right)
                    || expr_uses_any(&node.left, &self.divided_bindings)
                    || expr_uses_any(&node.right, &self.divided_bindings)
                {
                    self.scan.division_before_multiplication = true;
                }
                if let Some(name) = assigned_ident(&node.left) {
                    self.constant_bindings.remove(&name);
                }
            }
            _ => {}
        }
        if matches!(node.op, syn::BinOp::Mul(_))
            && (expr_contains_division(&node.left)
                || expr_contains_division(&node.right)
                || expr_uses_any(&node.left, &self.divided_bindings)
                || expr_uses_any(&node.right, &self.divided_bindings))
        {
            self.scan.division_before_multiplication = true;
        }
        visit::visit_expr_binary(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(p) = &*node.func {
            if let Some(seg) = p.path.segments.last() {
                let name = seg.ident.to_string();
                if is_auth_fn(&name) {
                    self.scan.require_auth += 1;
                }
            }
        }
        // Visit arguments first (to record nested events before this call).
        for arg in &node.args {
            self.count_ident(arg);
            visit::visit_expr(self, arg);
        }
        // Then record this call after its arguments are processed.
        if let Expr::Path(p) = &*node.func {
            if let Some(seg) = p.path.segments.last() {
                let name = seg.ident.to_string();
                if name == "invoke_contract" || name == "invoke_contract_light" {
                    self.scan.invoke_contract += 1;
                    self.order_events.push(OrderEvent::ExternalCall);
                }
            }
        }
        // Don't call visit::visit_expr_call since we've already visited arguments.
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if is_auth_fn(&method) {
            self.scan.require_auth += 1;
        }

        // Visit receiver first.
        visit::visit_expr(self, &node.receiver);
        // Visit arguments.
        for arg in &node.args {
            self.count_ident(arg);
            visit::visit_expr(self, arg);
        }

        // Now record the method call event after nested expressions are processed.
        if method == "invoke_contract" || method == "invoke_contract_light" {
            self.scan.invoke_contract += 1;
            self.order_events.push(OrderEvent::ExternalCall);
        }
        // Detect state write patterns: storage().set(...), storage().write(...), etc.
        self.detect_state_write(&method);
        // Don't call visit::visit_expr_method_call since we've manually visited children.
    }
}

/// Name of a plain local being assigned to (`x` in `x /= y`), if any.
fn assigned_ident(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(p) => p.path.get_ident().map(|i| i.to_string()),
        Expr::Paren(p) => assigned_ident(&p.expr),
        Expr::Group(g) => assigned_ident(&g.expr),
        _ => None,
    }
}

fn expr_contains_division(expr: &Expr) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
            if matches!(node.op, syn::BinOp::Div(_))
                && !(is_constant_expr(&node.left) && is_constant_expr(&node.right))
            {
                self.0 = true;
            }
            visit::visit_expr_binary(self, node);
        }
    }
    let mut finder = Finder(false);
    finder.visit_expr(expr);
    finder.0
}

fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(literal) => matches!(literal.lit, syn::Lit::Int(_)),
        Expr::Paren(paren) => is_constant_expr(&paren.expr),
        Expr::Group(group) => is_constant_expr(&group.expr),
        Expr::Unary(unary) => is_constant_expr(&unary.expr),
        Expr::Binary(binary) => is_constant_expr(&binary.left) && is_constant_expr(&binary.right),
        _ => false,
    }
}

fn expr_uses_any(expr: &Expr, names: &HashSet<String>) -> bool {
    struct Finder<'a> {
        names: &'a HashSet<String>,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Finder<'_> {
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            if let Some(name) = node.path.get_ident() {
                self.found |= self.names.contains(&name.to_string());
            }
            visit::visit_expr_path(self, node);
        }
    }
    let mut finder = Finder {
        names,
        found: false,
    };
    finder.visit_expr(expr);
    finder.found
}

impl<'a> FnVisitor<'a> {
    fn count_ident(&mut self, expr: &Expr) {
        if let Expr::Path(p) = expr {
            if let Some(ident) = p.path.get_ident() {
                let s = ident.to_string();
                if self.scan.bound.contains(&s) {
                    *self.scan.usage.entry(s).or_insert(0) += 1;
                }
            }
        }
    }

    /// Detect state write patterns and record them in the CEI order events.
    ///
    /// Recognized patterns (case-insensitive method names):
    /// - `set` - Direct storage writes
    /// - `write` - Alternative write method
    /// - `put` - Map/collection insertion
    /// - `remove` - Key removal
    /// - `delete` - Deletion operation
    /// - `extend` - Entry extension (e.g., ledger entries)
    ///
    /// Note: This is a heuristic based on method names only. Custom state-mutation
    /// patterns not matching these names will not be detected.
    fn detect_state_write(&mut self, method_name: &str) {
        // Common state write patterns in Soroban:
        // - storage().set(...), storage().write(...)
        // - map.set(...), map.put(...)
        // - set(...), put(...), write(...)
        let patterns = ["set", "write", "put", "remove", "delete", "extend"];
        if patterns.iter().any(|p| method_name.eq_ignore_ascii_case(p)) {
            self.order_events.push(OrderEvent::StateWrite);
            self.scan.state_writes += 1;
        }
    }
}

/// Scan every function in the AST into a `FnScan` per function.
///
/// Covers top-level `fn` items, methods inside `impl` blocks (Soroban
/// contract entrypoints are `impl` methods), and — recursively — every `fn`
/// and `impl` method inside `mod` blocks declared inline in the scanned
/// file. Functions inside a module keep their qualified path in
/// [`FnScan::fn_name`] (e.g. `inner::initialize`, `a::b::Vault::mint`), so
/// findings name the module they came from. External modules (`mod foo;`
/// pointing at another file) have no content in this AST and are skipped;
/// `use` declarations are never followed into other files. Methods of an
/// impl block annotated with `#[contractimpl]` are marked as entrypoints;
/// every other function is treated as an internal helper.
pub fn scan_all_functions(ast: &syn::File) -> Vec<FnScan> {
    let mut out = Vec::new();
    scan_items(&ast.items, "", &mut out);
    out
}

/// Recursively scan `items`, prefixing scanned function names with the
/// enclosing module path (`prefix`, empty at the top level).
fn scan_items(items: &[Item], prefix: &str, out: &mut Vec<FnScan>) {
    for item in items {
        match item {
            Item::Fn(f) => {
                let mut scan = fn_scan(&f.sig, &f.block);
                if !prefix.is_empty() {
                    scan.fn_name = format!("{}::{}", prefix, scan.fn_name);
                }
                out.push(scan);
            }
            Item::Impl(imp) => {
                // Best-effort type name for context in locations.
                let type_name = match &*imp.self_ty {
                    syn::Type::Path(p) => p
                        .path
                        .segments
                        .last()
                        .map(|s| s.ident.to_string())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                let is_contract_impl = has_contractimpl_attr(&imp.attrs);
                for inner in &imp.items {
                    if let syn::ImplItem::Fn(m) = inner {
                        let qual = if type_name.is_empty() {
                            m.sig.ident.to_string()
                        } else {
                            format!("{}::{}", type_name, m.sig.ident)
                        };
                        let qual = if prefix.is_empty() {
                            qual
                        } else {
                            format!("{}::{}", prefix, qual)
                        };
                        let mut scan = fn_scan(&m.sig, &m.block);
                        scan.fn_name = qual;
                        scan.is_entrypoint = is_contract_impl;
                        out.push(scan);
                    }
                }
            }
            Item::Mod(m) => {
                // Only inline modules declared in this file carry content;
                // `mod foo;` (external file) has none and is skipped, so the
                // scanner never leaves the audited file.
                if let Some((_, content)) = &m.content {
                    let mod_prefix = if prefix.is_empty() {
                        m.ident.to_string()
                    } else {
                        format!("{}::{}", prefix, m.ident)
                    };
                    scan_items(content, &mod_prefix, out);
                }
            }
            _ => {}
        }
    }
}

/// True when the attribute list contains `#[contractimpl]`
/// (e.g. `use soroban_sdk::contractimpl;` + `#[contractimpl]`, or the
/// fully-qualified `#[soroban_sdk::contractimpl]`).
fn has_contractimpl_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "contractimpl")
    })
}

/// True when a signature declares a return type that carries a value:
/// any `-> T` except `-> ()`.
///
/// `Result<(), E>` counts as returning a value because the reader cannot tell
/// a write-performing fallible setter from a pure accessor by the type alone;
/// the side-effect signal decides severity in that shape.
fn signature_returns_value(sig: &syn::Signature) -> bool {
    let syn::ReturnType::Type(_, ty) = &sig.output else {
        return false;
    };
    if let syn::Type::Tuple(tuple) = &**ty {
        return !tuple.elems.is_empty();
    }
    true
}

/// Build a `FnScan` for one function signature + body.
fn fn_scan(sig: &syn::Signature, block: &syn::Block) -> FnScan {
    let mut scan = FnScan::new(sig.ident.to_string());
    // Start line of the signature (`fn` keyword span). Requires
    // proc-macro2's `span-locations` feature (enabled in this crate's
    // Cargo.toml); without it every span reports line 1.
    let line = sig.fn_token.span.start().line;
    scan.start_line = (line > 0).then_some(line);
    scan.returns_value = signature_returns_value(sig);
    for input in &sig.inputs {
        if let FnArg::Typed(pt) = input {
            if let Pat::Ident(pat) = &*pt.pat {
                scan.bound.insert(pat.ident.to_string());
            }
        }
    }
    let mut order_events = Vec::new();
    let mut visitor = FnVisitor {
        scan: &mut scan,
        divided_bindings: HashSet::new(),
        constant_bindings: HashSet::new(),
        order_events: &mut order_events,
    };
    visitor.visit_block(block);

    // Check if any external call precedes any later state write (CEI hazard).
    // Detect the pattern: external_call → ... → state_write
    let mut found_external_call = false;
    for event in order_events {
        match event {
            OrderEvent::ExternalCall => {
                found_external_call = true;
            }
            OrderEvent::StateWrite if found_external_call => {
                // An external call appeared before this state write.
                scan.external_call_before_state_write = true;
                break;
            }
            _ => {}
        }
    }

    scan
}

/// Scan source directly from a `&str` (parsing errors yield `None`).
/// Convenience wrapper around [`scan_all_functions`] for plugin authors who
/// receive raw source rather than an already-parsed AST.
pub fn scan_all_functions_str(src: &str) -> Option<Vec<FnScan>> {
    let ast = syn::parse_file(src).ok()?;
    Some(scan_all_functions(&ast))
}

/// All built-in rules, in the same order [`crate::registry::RuleRegistry::register_builtin_rules`]
/// registers them.
///
/// This is the single source of truth for the built-in rule set. The CLI uses
/// it to describe the rule set (`--list-rules`) and to report how many rules
/// ran. Keeping it in one place prevents the listing from drifting away from
/// what the registry actually executes.
///
/// The rules are returned as `Send + Sync` boxes because the registry stores
/// them in a process-wide `OnceLock<Mutex<_>>`; every built-in rule is
/// `Send + Sync`, and callers that need plain `Box<dyn AuditRule>` can coerce
/// each element.
pub fn all_rules() -> Vec<Box<dyn AuditRule + Send + Sync>> {
    vec![
        Box::new(crate::rules::Auth001),
        Box::new(crate::rules::Auth002),
        Box::new(crate::rules::Auth003),
        Box::new(crate::rules::Auth004),
        Box::new(crate::rules::Move001),
        Box::new(crate::rules::Math001),
        Box::new(crate::rules::Cei001),
    ]
}

fn run_rules(
    ast: &syn::File,
    ctx: &AuditContext,
    disabled: &[&str],
) -> Result<AuditReport, AuditError> {
    let scans = scan_all_functions(ast);
    let mut report = AuditReport::default();
    // Execute rules through the registry (built-ins + any linked plugins),
    // preserving registration order so output stays identical to .
    crate::registry::run_registered(&scans, ctx, disabled, &mut report);
    Ok(report)
}

/// Audit Rust source with no ABI context.
pub fn audit_source(src: &str) -> Result<AuditReport, AuditError> {
    audit_source_with(src, &[])
}

/// Audit Rust source, skipping any rule whose id is in `disabled`.
pub fn audit_source_with(src: &str, disabled: &[&str]) -> Result<AuditReport, AuditError> {
    let ast = syn::parse_file(src).map_err(AuditError::Parse)?;
    let ctx = AuditContext { spec: None };
    run_rules(&ast, &ctx, disabled)
}

pub fn audit_source_with_registry(
    src: &str,
    reg: &crate::registry::RuleRegistry,
    disabled: &[&str],
) -> Result<AuditReport, AuditError> {
    let ast = syn::parse_file(src).map_err(AuditError::Parse)?;
    let ctx = AuditContext { spec: None };
    let scans = scan_all_functions(&ast);
    let mut report = AuditReport::default();
    reg.run_all(&scans, &ctx, disabled, &mut report);
    Ok(report)
}

/// Audit Rust source with an accompanying `ContractSpec` for cross-checking.
pub fn audit_source_with_spec(
    src: &str,
    spec: &ContractSpec,
    disabled: &[&str],
) -> Result<AuditReport, AuditError> {
    let ast = syn::parse_file(src).map_err(AuditError::Parse)?;
    let ctx = AuditContext { spec: Some(spec) };
    run_rules(&ast, &ctx, disabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{Auth001, Auth002, Auth003, Move001};
    use sdkt_wasm::spec::ContractFunction;

    fn report_for(src: &str) -> AuditReport {
        audit_source(src).unwrap()
    }

    fn has(rep: &AuditReport, id: &str) -> bool {
        rep.findings.iter().any(|f| f.rule_id == id)
    }

    #[test]
    fn audit_source_with_registry_uses_supplied_registry() {
        struct Stub {
            id: &'static str,
        }
        impl AuditRule for Stub {
            fn id(&self) -> &'static str {
                self.id
            }
            fn severity(&self) -> Severity {
                Severity::Info
            }
            fn description(&self) -> &'static str {
                "stub"
            }
            fn check(&self, _scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
                report.add(crate::types::Finding {
                    file: None,
                    rule_id: self.id.to_string(),
                    severity: Severity::Info,
                    message: "stub fired".into(),
                    location: None,
                    line: None,
                });
            }
        }

        let mut reg = crate::registry::RuleRegistry::new();
        reg.register_builtin_rules();
        reg.register_rule(Box::new(Stub { id: "REG-TEST" }) as crate::registry::BoxedRule);
        let rep = audit_source_with_registry("pub fn mint() { }", &reg, &["AUTH-001"]).unwrap();
        assert!(rep.findings.iter().any(|f| f.rule_id == "REG-TEST"));
    }

    #[test]
    fn auth001_fires_on_privileged_without_auth() {
        let src = "pub fn mint_token(to: Address) { /* no auth */ }";
        let rep = report_for(src);
        assert!(has(&rep, "AUTH-001"));
    }

    #[test]
    fn auth001_silent_when_auth_present() {
        let src = "pub fn mint_token(to: Address) { require_auth(); }";
        let rep = report_for(src);
        assert!(!has(&rep, "AUTH-001"));
    }

    #[test]
    fn auth001_disabled_is_silent() {
        let src = "pub fn mint_token(to: Address) { }";
        let rep = audit_source_with(src, &["AUTH-001"]).unwrap();
        assert!(!has(&rep, "AUTH-001"));
    }

    #[test]
    fn auth001_negative_on_normal_fn() {
        let src = "pub fn balance_of(who: Address) -> u32 { 0 }";
        let rep = report_for(src);
        assert!(!has(&rep, "AUTH-001"));
    }

    #[test]
    fn auth002_fires_on_invoke_without_auth() {
        let src = "pub fn relay() { env.invoke_contract(&addr, sym, vec![]); }";
        let rep = report_for(src);
        assert!(has(&rep, "AUTH-002"));
    }

    #[test]
    fn auth002_silent_when_auth_present() {
        let src = "pub fn relay() { require_auth(); env.invoke_contract(&addr, sym, vec![]); }";
        let rep = report_for(src);
        assert!(!has(&rep, "AUTH-002"));
    }

    #[test]
    fn auth003_fires_on_unguarded_initialize() {
        let src = "pub fn initialize(admin: Address) { /* no auth */ }";
        let rep = report_for(src);
        assert!(has(&rep, "AUTH-003"));
    }

    #[test]
    fn auth003_silent_when_initialize_has_auth() {
        let src = "pub fn initialize(admin: Address) { require_auth(); }";
        let rep = report_for(src);
        assert!(!has(&rep, "AUTH-003"));
    }

    #[test]
    fn auth003_matches_qualified_impl_method_against_unqualified_spec() {
        let src = "impl Token { pub fn initialize(admin: Address) { } }";
        let spec = ContractSpec {
            env_meta: None,
            functions: vec![ContractFunction {
                name: "initialize".into(),
                doc: String::new(),
                parameters: vec![],
                outputs: vec![],
            }],
            custom_types: vec![],
            events: vec![],
        };
        let rep = audit_source_with_spec(src, &spec, &[]).unwrap();
        assert!(has(&rep, "AUTH-003"));
    }

    #[test]
    fn move001_fires_on_double_arg_use() {
        let src = "pub fn foo(a: Address) { bar(a); baz(a); }";
        let rep = report_for(src);
        assert!(has(&rep, "MOVE-001"));
    }

    #[test]
    fn move001_silent_on_single_use() {
        let src = "pub fn foo(a: Address) { bar(a); }";
        let rep = report_for(src);
        assert!(!has(&rep, "MOVE-001"));
    }

    #[test]
    fn math001_detects_direct_and_intermediate_division_before_multiplication() {
        for src in [
            "pub fn quote(amount: i128, bps: i128) -> i128 { amount / 10_000 * bps }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { (amount / 10_000) * (bps + 1) }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { let divided = amount / 10_000; divided * bps }",
        ] {
            let report = report_for(src);
            let finding = report
                .findings
                .iter()
                .find(|finding| finding.rule_id == "MATH-001")
                .expect("division before multiplication should be reported");
            assert_eq!(finding.severity, Severity::Warning);
            assert_eq!(finding.location.as_deref(), Some("quote"));
            assert!(finding.message.contains("divides before multiplying"));
        }
    }

    #[test]
    fn math001_ignores_unrelated_or_non_multiplicative_arithmetic() {
        for src in [
            "pub fn quote(amount: i128, bps: i128) -> i128 { amount * bps }",
            "pub fn quote(bps: i128) -> i128 { 5 / 2 * bps }",
            "pub fn quote(amount: i128) -> i128 { amount / 10_000 }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { amount / 10_000 + bps }",
            "pub fn quote(amount: i128, other: i128, bps: i128) -> i128 { amount / 10_000 + other * bps }",
            "pub fn quote(amount: i128, other: i128, bps: i128) -> i128 { let divided = amount / 10_000; other * bps + divided }",
        ] {
            assert!(
                !has(&report_for(src), "MATH-001"),
                "unexpected math finding for {src}"
            );
        }
    }

    #[test]
    fn math001_detects_compound_assignment_division_before_multiplication() {
        for src in [
            "pub fn quote(amount: i128, bps: i128) -> i128 { let mut amount = amount; amount /= 10_000; amount * bps }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { let d = amount / 10_000; let mut d = d; d *= bps; d }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { let mut d = amount; d /= 10_000; d *= bps; d }",
            "pub fn quote(amount: i128, y: i128) -> i128 { let mut x = amount; x /= 10_000; x * y }",
            "pub fn quote(amount: i128, bps: i128) -> i128 { let mut d = amount; d /= 10_000; let r = d; r * bps }",
        ] {
            let report = report_for(src);
            let found: Vec<_> = report
                .findings
                .iter()
                .filter(|finding| finding.rule_id == "MATH-001")
                .collect();
            assert_eq!(found.len(), 1, "expected exactly one MATH-001 for {src}");
            assert_eq!(found[0].severity, Severity::Warning);
            assert_eq!(found[0].location.as_deref(), Some("quote"));
            assert!(found[0].message.contains("divides before multiplying"));
        }
    }

    #[test]
    fn math001_ignores_compound_assignment_without_divide_then_multiply() {
        for src in [
            // `/=` with no later multiplication.
            "pub fn quote(amount: i128) -> i128 { let mut a = amount; a /= 10_000; a }",
            // `*=` with no prior division.
            "pub fn quote(amount: i128, bps: i128) -> i128 { let mut a = amount; a *= bps; a }",
            // `/=` of constants only keeps the constant-division exemption.
            "pub fn quote(bps: i128) -> i128 { let mut c = 10; c /= 2; c * bps }",
            "pub fn quote(bps: i128) -> i128 { let mut c = 10; c /= 2; let mut d = bps; d *= c; d }",
            // `/=` on one binding does not taint an unrelated one.
            "pub fn quote(amount: i128, x: i128, bps: i128) -> i128 { let mut a = amount; a /= 10_000; x * bps + a }",
        ] {
            assert!(
                !has(&report_for(src), "MATH-001"),
                "unexpected math finding for {src}"
            );
        }
    }

    #[test]
    fn math001_can_be_disabled() {
        let src = "pub fn quote(amount: i128, bps: i128) -> i128 { amount / 10_000 * bps }";
        assert!(!has(
            &audit_source_with(src, &["MATH-001"]).unwrap(),
            "MATH-001"
        ));
    }

    #[test]
    fn cei001_fires_on_external_call_before_state_write() {
        let src = r#"
            pub fn swap(env: Env, to: Address) {
                env.invoke_contract(&pool, sym!("withdraw"), args);
                env.storage().set(key, value);
            }
        "#;
        let rep = report_for(src);
        assert!(has(&rep, "CEI-001"));
    }

    #[test]
    fn cei001_detects_nested_invoke_in_set_argument() {
        // set(..., invoke_contract(...)) — the invoke is nested inside set args
        // Arguments are evaluated before the outer call, so invoke happens before set's effect
        let src = r#"
            pub fn swap(env: Env) {
                env.storage().set(key, env.invoke_contract(&pool, sym, args));
            }
        "#;
        let rep = report_for(src);
        // The invoke is inside the set's arguments and is evaluated before set's effect.
        assert!(
            has(&rep, "CEI-001"),
            "invoke in set args happens before set's effect"
        );
    }

    #[test]
    fn cei001_detects_invoke_wrapping_set_argument() {
        // invoke_contract(..., storage().set(...)) — set is nested inside invoke args
        // Arguments are evaluated before the outer call, so set happens before invoke's effect
        let src = r#"
            pub fn swap(env: Env) {
                env.invoke_contract(&pool, sym, env.storage().set(key, value));
            }
        "#;
        let rep = report_for(src);
        // The set happens in the arguments before invoke's effect.
        // This should NOT flag because set comes BEFORE the external call's effect.
        assert!(
            !has(&rep, "CEI-001"),
            "set in invoke args happens before invoke's effect"
        );
    }

    #[test]
    fn cei001_detects_write_call_write_pattern() {
        // write → invoke → write: has both patterns, should flag on the second write
        let src = r#"
            pub fn swap(env: Env) {
                env.storage().set(key1, value1);
                env.invoke_contract(&pool, sym!("withdraw"), args);
                env.storage().set(key2, value2);
            }
        "#;
        let rep = report_for(src);
        // The first set should not cause a flag (no prior call).
        // The invoke should set found_external_call = true.
        // The second set should flag because found_external_call is true.
        assert!(
            has(&rep, "CEI-001"),
            "write → call → write should flag on second write"
        );
    }

    #[test]
    fn cei001_still_emits_one_finding_per_function() {
        // Multiple write → call → write patterns should still emit only one finding.
        let src = r#"
            pub fn swap(env: Env) {
                env.storage().set(key1, value1);
                env.invoke_contract(&pool, sym!("withdraw"), args);
                env.storage().set(key2, value2);
                env.invoke_contract(&pool2, sym!("transfer"), args);
                env.storage().set(key3, value3);
            }
        "#;
        let rep = report_for(src);
        let cei_findings: Vec<_> = rep
            .findings
            .iter()
            .filter(|f| f.rule_id == "CEI-001")
            .collect();
        assert_eq!(
            cei_findings.len(),
            1,
            "should emit only one CEI-001 finding per function"
        );
    }

    #[test]
    fn cei001_silent_on_state_write_before_external_call() {
        let src = r#"
            pub fn swap_safe(env: Env, to: Address) {
                env.storage().set(key, value);
                env.invoke_contract(&pool, sym!("withdraw"), args);
            }
        "#;
        let rep = report_for(src);
        assert!(!has(&rep, "CEI-001"));
    }

    #[test]
    fn cei001_silent_on_only_external_call() {
        let src = r#"
            pub fn relay(env: Env) {
                env.invoke_contract(&addr, sym, args);
            }
        "#;
        let rep = report_for(src);
        assert!(!has(&rep, "CEI-001"));
    }

    #[test]
    fn cei001_silent_on_only_state_write() {
        let src = r#"
            pub fn set_state(env: Env) {
                env.storage().set(key, value);
            }
        "#;
        let rep = report_for(src);
        assert!(!has(&rep, "CEI-001"));
    }

    #[test]
    fn cei001_can_be_disabled() {
        let src = r#"
            pub fn swap(env: Env) {
                env.invoke_contract(&addr, sym, args);
                env.storage().set(key, value);
            }
        "#;
        assert!(
            !has(&audit_source_with(src, &["CEI-001"]).unwrap(), "CEI-001"),
            "CEI-001 should be suppressible"
        );
    }

    #[test]
    fn clean_source_reports_no_findings() {
        let src = "pub fn hello(name: String) -> String { require_auth(); hello_helper(name) }";
        let rep = report_for(src);
        assert!(rep.is_clean());
        assert_eq!(rep.summary.total, 0);
    }

    #[test]
    fn parse_error_is_reported() {
        let res = audit_source("this is not valid rust @@@");
        assert!(matches!(res, Err(AuditError::Parse(_))));
    }

    /// Issue #528: every built-in rule documents a vulnerable and a fixed
    /// example for `sdkt audit --explain`, and the snippets are honest —
    /// the vulnerable one is flagged by its own rule and the fixed one
    /// passes it.
    #[test]
    fn all_rules_have_flagged_vulnerable_and_passing_fixed_examples() {
        let rules = all_rules();
        assert_eq!(rules.len(), 7, "expected the seven built-in rules");
        for rule in &rules {
            let vulnerable = rule.example_vulnerable();
            let fixed = rule.example_fixed();
            for (label, snippet) in [("vulnerable", vulnerable), ("fixed", fixed)] {
                assert!(
                    !snippet.trim().is_empty() && snippet != "not documented",
                    "{} {label} example must be documented",
                    rule.id()
                );
                let lines = snippet.lines().count();
                assert!(
                    (5..=15).contains(&lines),
                    "{} {label} example must be 5-15 lines, got {lines}",
                    rule.id()
                );
            }
            assert_ne!(
                vulnerable,
                fixed,
                "{} vulnerable and fixed examples must differ",
                rule.id()
            );
            assert!(
                !rule.flags().trim().is_empty() && rule.flags() != "not documented",
                "{} flags explanation must be documented",
                rule.id()
            );
            assert!(
                has(&report_for(vulnerable), rule.id()),
                "{} vulnerable example must be flagged by its own rule:\n{vulnerable}",
                rule.id()
            );
            assert!(
                !has(&report_for(fixed), rule.id()),
                "{} fixed example must pass its own rule:\n{fixed}",
                rule.id()
            );
        }
    }

    /// Issue #528 non-negotiable: a plugin rule written against the old
    /// trait (id/severity/description/check only) still compiles and gets
    /// "not documented" defaults for the explanation methods.
    #[test]
    fn legacy_rule_without_examples_gets_not_documented_defaults() {
        struct Legacy;
        impl AuditRule for Legacy {
            fn id(&self) -> &'static str {
                "LEGACY-001"
            }
            fn severity(&self) -> Severity {
                Severity::Info
            }
            fn description(&self) -> &'static str {
                "legacy plugin rule"
            }
            fn check(&self, _scans: &[FnScan], _ctx: &AuditContext, _report: &mut AuditReport) {}
        }
        let rule = Legacy;
        assert_eq!(rule.flags(), "not documented");
        assert_eq!(rule.example_vulnerable(), "not documented");
        assert_eq!(rule.example_fixed(), "not documented");
    }

    // Compile-time guarantee that the rule structs implement the trait.
    #[test]
    fn rules_implement_trait() {
        fn assert_rule(_r: &dyn AuditRule) {}
        assert_rule(&Auth001);
        assert_rule(&Auth002);
        assert_rule(&Auth003);
        assert_rule(&Move001);
    }

    #[test]
    fn scanner_records_function_start_line() {
        // `mint` signature is on line 5, `helper` on line 7 (1-based).
        let src =
            "// header\n\n#[contractimpl]\nimpl Vault {\n    pub fn mint() {}\n}\nfn helper() {}\n";
        let scans = scan_all_functions_str(src).unwrap();
        let mint = scans.iter().find(|s| s.fn_name == "Vault::mint").unwrap();
        assert_eq!(mint.start_line, Some(5), "mint starts on line 5");
        let helper = scans.iter().find(|s| s.fn_name == "helper").unwrap();
        assert_eq!(helper.start_line, Some(7), "helper starts on line 7");
    }

    #[test]
    fn builtin_finding_carries_scanned_start_line() {
        let src = "\n\npub fn mint_token() {}\n";
        let rep = report_for(src);
        let f = rep
            .findings
            .iter()
            .find(|f| f.rule_id == "AUTH-001")
            .unwrap();
        assert_eq!(f.line, Some(3), "mint_token starts on line 3");
    }
}
