//! Built-in audit rules. Each implements [`crate::audit::AuditRule`].

use crate::audit::{AuditContext, AuditRule, FnScan};
use crate::types::{AuditReport, Finding, Severity};

/// AUTH-001 — Missing `require_auth()` on a privileged/admin function.
pub struct Auth001;

impl AuditRule for Auth001 {
    fn id(&self) -> &'static str {
        "AUTH-001"
    }
    fn severity(&self) -> Severity {
        Severity::Critical
    }
    fn description(&self) -> &'static str {
        "Privileged/admin function must call require_auth()"
    }
    fn flags(&self) -> &'static str {
        "A privileged/admin-named function (e.g. mint, pause, set_admin, \
         grant_role) whose body never calls require_auth(), \
         require_auth_for_args(), or require_auth_for_caller()."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn mint(env: Env, to: Address, amount: i128) {
        let balance = read_balance(&env, &to);
        env.storage().persistent().set(&to, &(balance + amount));
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn mint(env: Env, admin: Address, to: Address, amount: i128) {
        admin.require_auth();
        let balance = read_balance(&env, &to);
        env.storage().persistent().set(&to, &(balance + amount));
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for s in scans {
            if crate::audit::is_privileged(&s.fn_name) && s.require_auth == 0 {
                // Severity comes from observed behavior, not the name alone:
                // internal helpers and read-only accessors are reported at
                // `info`, unguarded privileged writes stay `critical`.
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: s.privileged_match_severity(),
                    message: format!(
                        "Function `{}` looks privileged but does not call require_auth()",
                        s.fn_name
                    ),
                    location: Some(s.fn_name.clone()),
                    line: s.start_line,
                });
            }
        }
    }
}

/// AUTH-002 — `invoke_contract()` without `require_auth()` in the same function.
pub struct Auth002;

impl AuditRule for Auth002 {
    fn id(&self) -> &'static str {
        "AUTH-002"
    }
    fn severity(&self) -> Severity {
        Severity::Critical
    }
    fn description(&self) -> &'static str {
        "Cross-contract invoke_contract() must be guarded by require_auth()"
    }
    fn flags(&self) -> &'static str {
        "A function that calls invoke_contract() or invoke_contract_light() \
         without any require_auth() call in the same function."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Vault {
    pub fn relay(env: Env, pool: Address, amount: i128) -> i128 {
        let args = vec![&env, amount.into_val(&env)];
        env.invoke_contract(&pool, &symbol_short!("deposit"), args)
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Vault {
    pub fn relay(env: Env, caller: Address, pool: Address, amount: i128) -> i128 {
        caller.require_auth();
        let args = vec![&env, amount.into_val(&env)];
        env.invoke_contract(&pool, &symbol_short!("deposit"), args)
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for s in scans {
            if s.invoke_contract > 0 && s.require_auth == 0 {
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    message: format!(
                        "Function `{}` calls invoke_contract() without require_auth()",
                        s.fn_name
                    ),
                    location: Some(s.fn_name.clone()),
                    line: s.start_line,
                });
            }
        }
    }
}

/// AUTH-003 — Unguarded `initialize()` entrypoint.
pub struct Auth003;

impl AuditRule for Auth003 {
    fn id(&self) -> &'static str {
        "AUTH-003"
    }
    fn severity(&self) -> Severity {
        Severity::Critical
    }
    fn description(&self) -> &'static str {
        "initialize()-style entrypoint must call require_auth()"
    }
    fn flags(&self) -> &'static str {
        "An initialize()/init()-style entrypoint with no require_auth() \
         call; when a contract spec is available, only exported \
         initialize-style functions are flagged."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn initialize(env: Env, admin: Address) {
        env.storage().instance().set(&symbol_short!("ADMIN"), &admin);
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn initialize(env: Env, admin: Address) {
        admin.require_auth();
        env.storage().instance().set(&symbol_short!("ADMIN"), &admin);
    }
}"#
    }
    fn check(&self, scans: &[FnScan], ctx: &AuditContext, report: &mut AuditReport) {
        for s in scans {
            let is_init = crate::audit::is_initialize(&s.fn_name);
            if !is_init || s.require_auth > 0 {
                continue;
            }
            // When an ABI is available, only flag if the function is actually
            // exported (reuses sdkt-wasm ContractSpec). Without a spec we fall
            // back to the name heuristic.
            let exported = match ctx.spec {
                Some(spec) => spec.functions.iter().any(|f| {
                    f.name
                        .eq_ignore_ascii_case(crate::audit::unqualified(&s.fn_name))
                }),
                None => true,
            };
            if exported {
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    message: format!(
                        "initialize-style function `{}` has no require_auth() guard",
                        s.fn_name
                    ),
                    location: Some(s.fn_name.clone()),
                    line: s.start_line,
                });
            }
        }
    }
}

/// AUTH-004 — Token transfer without `require_auth()` on source/destination.
pub struct Auth004;

impl AuditRule for Auth004 {
    fn id(&self) -> &'static str {
        "AUTH-004"
    }
    fn severity(&self) -> Severity {
        Severity::Critical
    }
    fn description(&self) -> &'static str {
        "Token transfer function must call require_auth() on source or destination"
    }
    fn flags(&self) -> &'static str {
        "A function named transfer, transfer_from, transferfrom, withdraw, \
         or burn whose body never calls require_auth() on the source or \
         destination account."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        let from_balance = read_balance(&env, &from);
        let to_balance = read_balance(&env, &to);
        env.storage().persistent().set(&from, &(from_balance - amount));
        env.storage().persistent().set(&to, &(to_balance + amount));
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Token {
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        let from_balance = read_balance(&env, &from);
        let to_balance = read_balance(&env, &to);
        env.storage().persistent().set(&from, &(from_balance - amount));
        env.storage().persistent().set(&to, &(to_balance + amount));
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for s in scans {
            // Match on the unqualified name so a transfer-style function
            // inside a module (`inner::transfer`) or an impl block
            // (`Vault::transfer`) is treated exactly like a top-level
            // `transfer`; the location/message below still carry the
            // qualified name.
            let name = crate::audit::unqualified(&s.fn_name).to_lowercase();
            let is_transfer = matches!(
                name.as_str(),
                "transfer" | "transfer_from" | "transferfrom" | "withdraw" | "burn"
            );
            if is_transfer && s.require_auth == 0 {
                // The name alone is not evidence of a token transfer; severity
                // follows the same behavior-based mapping as AUTH-001.
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: s.privileged_match_severity(),
                    message: format!(
                        "Transfer-style function `{}` does not call require_auth()",
                        s.fn_name
                    ),
                    location: Some(s.fn_name.clone()),
                    line: s.start_line,
                });
            }
        }
    }
}

/// MOVE-001 — Suspicious move-after-use heuristic (Warning only).
pub struct Move001;

impl AuditRule for Move001 {
    fn id(&self) -> &'static str {
        "MOVE-001"
    }
    fn severity(&self) -> Severity {
        Severity::Warning
    }
    fn description(&self) -> &'static str {
        "Local used as a call argument multiple times (possible move-after-use)"
    }
    fn flags(&self) -> &'static str {
        "The same bound local (parameter or let-binding) passed directly as \
         a call argument two or more times in one function — the first use \
         may move it, leaving the later uses invalid."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Registry {
    pub fn register(env: Env, owner: Address) {
        owner.require_auth();
        save_owner(&env, owner);
        notify_owner(&env, owner);
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Registry {
    pub fn register(env: Env, owner: Address) {
        owner.require_auth();
        save_owner(&env, owner.clone());
        notify_owner(&env, owner);
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for s in scans {
            // `usage` is a HashMap, so iterate a name-sorted snapshot:
            // finding order must be deterministic across runs (#309).
            let mut usage: Vec<(&String, &usize)> = s.usage.iter().collect();
            usage.sort_by(|a, b| a.0.cmp(b.0));
            for (name, count) in usage {
                if *count >= 2 {
                    report.add(Finding {
                        file: None,
                        rule_id: self.id().to_string(),
                        severity: self.severity(),
                        message: format!(
                            "Local `{}` in `{}` is used as a call argument {} times — possible move-after-use",
                            name, s.fn_name, count
                        ),
                        location: Some(format!("{}:{}", s.fn_name, name)),
                        line: s.start_line,
                    });
                }
            }
        }
    }
}

/// MATH-001 — Division before multiplication can truncate precision.
pub struct Math001;

impl AuditRule for Math001 {
    fn id(&self) -> &'static str {
        "MATH-001"
    }
    fn severity(&self) -> Severity {
        Severity::Warning
    }
    fn description(&self) -> &'static str {
        "Division before multiplication may truncate numeric precision"
    }
    fn flags(&self) -> &'static str {
        "A division whose result is subsequently multiplied in the same \
         function (directly, through a let-binding, or via /= followed by \
         *=); integer division truncates before the multiplication can \
         restore scale. Constant-only division is exempt."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Fees {
    pub fn fee_quote(amount: i128, fee_bps: i128) -> i128 {
        let fee = amount / 10_000 * fee_bps;
        fee
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Fees {
    pub fn fee_quote(amount: i128, fee_bps: i128) -> i128 {
        let fee = amount * fee_bps / 10_000;
        fee
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for scan in scans {
            if scan.division_before_multiplication {
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    message: format!(
                        "Function `{}` divides before multiplying; division may truncate precision",
                        scan.fn_name
                    ),
                    location: Some(scan.fn_name.clone()),
                    line: scan.start_line,
                });
            }
        }
    }
}

/// CEI-001 — External contract invocation precedes state write (Checks-Effects-Interactions hazard).
///
/// ## Heuristic Scope
///
/// This rule is a **static-analysis heuristic** that flags source-order hazards where a
/// recognized external contract invocation appears before a recognized state-write operation
/// in the same function. The detection is based on method names only; it does **not**:
/// - Prove reentrancy vulnerability or exploitability
/// - Track control flow or data dependencies
/// - Analyze custom/unrecognized state mutation patterns
/// - Detect interprocedural reentrancy
/// - Provide runtime guarantees
///
/// A CEI-001 finding is an ordering signal requiring manual security review.
///
/// ## Recognized Patterns
///
/// **External Calls:**
/// - `invoke_contract`
/// - `invoke_contract_light`
///
/// **State-Write Methods:**
/// - `set` - Direct storage writes
/// - `write` - Alternative write method
/// - `put` - Map/collection insertion
/// - `remove` - Key removal
/// - `delete` - Deletion operation
/// - `extend` - Entry extension (e.g., ledger entries)
///
/// ## Example
///
/// **Vulnerable (CEI-001 warning):**
/// ```ignore
/// pub fn swap(env: Env) {
///     env.invoke_contract(&pool, sym!("withdraw"), args);  // ← Recognized external call
///     env.storage().set(key, value);                        // ← Recognized state write AFTER
/// }
/// ```
///
/// **Safe (no finding):**
/// ```ignore
/// pub fn swap_safe(env: Env) {
///     env.storage().set(key, value);                        // ← State write first
///     env.invoke_contract(&pool, sym!("withdraw"), args);  // ← External call after
/// }
/// ```
///
/// ## Limitations
///
/// - Unrecognized custom state-mutation methods are not detected
/// - Method names are matched case-insensitively but must be exact
/// - Only source-order heuristic; does not track actual execution flow
/// - May produce false positives if external calls are deterministic (e.g., read-only)
/// - May produce false negatives if custom patterns or indirect mutations are used
pub struct Cei001;

impl AuditRule for Cei001 {
    fn id(&self) -> &'static str {
        "CEI-001"
    }
    fn severity(&self) -> Severity {
        Severity::Warning
    }
    fn description(&self) -> &'static str {
        "External invocation before state write — reordering may prevent reentrancy"
    }
    fn flags(&self) -> &'static str {
        "A recognized external invocation (invoke_contract or \
         invoke_contract_light) that appears before a recognized state \
         write (set, write, put, remove, delete, or extend) in source \
         order within the same function."
    }
    fn example_vulnerable(&self) -> &'static str {
        r#"#[contractimpl]
impl Vault {
    pub fn withdraw(env: Env, user: Address, pool: Address, amount: i128) -> i128 {
        user.require_auth();
        let args = vec![&env, amount.into_val(&env)];
        let payout = env.invoke_contract(&pool, &symbol_short!("withdraw"), args);
        env.storage().persistent().set(&user, &0_i128);
        payout
    }
}"#
    }
    fn example_fixed(&self) -> &'static str {
        r#"#[contractimpl]
impl Vault {
    pub fn withdraw(env: Env, user: Address, pool: Address, amount: i128) -> i128 {
        user.require_auth();
        env.storage().persistent().set(&user, &0_i128);
        let args = vec![&env, amount.into_val(&env)];
        env.invoke_contract(&pool, &symbol_short!("withdraw"), args)
    }
}"#
    }
    fn check(&self, scans: &[FnScan], _ctx: &AuditContext, report: &mut AuditReport) {
        for scan in scans {
            if scan.external_call_before_state_write {
                report.add(Finding {
                    file: None,
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    message: format!(
                        "Function `{}` calls an external contract before writing state — \
                        reorder to Checks → Effects → Interactions to prevent reentrancy",
                        scan.fn_name
                    ),
                    location: Some(scan.fn_name.clone()),
                    line: scan.start_line,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AuditReport;

    fn has(report: &AuditReport, rule_id: &str) -> bool {
        report.findings.iter().any(|f| f.rule_id == rule_id)
    }

    #[test]
    fn auth001_flags_mint_without_auth() {
        let scans = vec![FnScan {
            fn_name: "mint_token".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-001"),
            "mint_token without auth should trigger AUTH-001"
        );
    }

    #[test]
    fn auth001_flags_initialize_without_auth() {
        let scans = vec![FnScan {
            fn_name: "initialize".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-001"),
            "initialize without auth should trigger AUTH-001"
        );
    }

    #[test]
    fn auth001_does_not_flag_non_privileged() {
        let scans = vec![FnScan {
            fn_name: "balance_of".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-001"),
            "balance_of should not trigger AUTH-001"
        );
    }

    #[test]
    fn auth001_does_not_flag_privileged_with_auth() {
        let scans = vec![FnScan {
            fn_name: "mint_token".into(),
            require_auth: 1,
            invoke_contract: 0,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-001"),
            "mint_token with auth should not trigger AUTH-001"
        );
    }

    #[test]
    fn auth002_flags_invoke_contract_without_auth() {
        let scans = vec![FnScan {
            fn_name: "cross_call".into(),
            require_auth: 0,
            invoke_contract: 1,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Auth002.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-002"),
            "invoke_contract without auth should trigger AUTH-002"
        );
    }

    #[test]
    fn auth002_does_not_flag_invoke_contract_with_auth() {
        let scans = vec![FnScan {
            fn_name: "cross_call".into(),
            require_auth: 1,
            invoke_contract: 1,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Auth002.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-002"),
            "invoke_contract with auth should not trigger AUTH-002"
        );
    }

    #[test]
    fn auth002_does_not_flag_without_invoke_contract() {
        let scans = vec![FnScan {
            fn_name: "local_call".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth002.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-002"),
            "no invoke_contract should not trigger AUTH-002"
        );
    }

    #[test]
    fn auth003_flags_initialize_without_auth() {
        let scans = vec![FnScan {
            fn_name: "initialize".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth003.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-003"),
            "initialize without auth should trigger AUTH-003"
        );
    }

    #[test]
    fn auth003_flags_init_token_without_auth() {
        let scans = vec![FnScan {
            fn_name: "init_token".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth003.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-003"),
            "init_token without auth should trigger AUTH-003"
        );
    }

    #[test]
    fn auth003_does_not_flag_initialize_with_auth() {
        let scans = vec![FnScan {
            fn_name: "initialize".into(),
            require_auth: 1,
            invoke_contract: 0,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Auth003.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-003"),
            "initialize with auth should not trigger AUTH-003"
        );
    }

    #[test]
    fn auth003_does_not_flag_non_initialize() {
        let scans = vec![FnScan {
            fn_name: "transfer".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth003.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-003"),
            "non-initialize function should not trigger AUTH-003"
        );
    }

    #[test]
    fn move001_flags_reused_local() {
        use std::collections::HashMap;
        let mut usage = HashMap::new();
        usage.insert("amount".to_string(), 2);
        let scans = vec![FnScan {
            fn_name: "do_swap".into(),
            require_auth: 0,
            invoke_contract: 0,
            bound: Default::default(),
            usage,
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Move001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "MOVE-001"),
            "local used 2x as arg should trigger MOVE-001"
        );
    }

    #[test]
    fn move001_does_not_flag_single_use() {
        use std::collections::HashMap;
        let mut usage = HashMap::new();
        usage.insert("amount".to_string(), 1);
        let scans = vec![FnScan {
            fn_name: "do_swap".into(),
            require_auth: 0,
            invoke_contract: 0,
            bound: Default::default(),
            usage,
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Move001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "MOVE-001"),
            "local used once should not trigger MOVE-001"
        );
    }

    #[test]
    fn move001_does_not_flag_no_usage() {
        let scans = vec![FnScan {
            fn_name: "do_nothing".into(),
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
        }];
        let mut rep = AuditReport::default();
        Move001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "MOVE-001"),
            "no usage should not trigger MOVE-001"
        );
    }
    #[test]
    fn auth004_flags_transfer_from_without_auth() {
        let scans = vec![FnScan {
            fn_name: "transfer_from".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "AUTH-004"),
            "transfer_from without auth should trigger AUTH-004"
        );
    }

    #[test]
    fn auth004_does_not_flag_transfer_with_auth() {
        let scans = vec![FnScan {
            fn_name: "transfer".into(),
            require_auth: 1,
            invoke_contract: 0,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-004"),
            "transfer with auth should not trigger AUTH-004"
        );
    }

    #[test]
    fn auth004_does_not_flag_non_transfer() {
        let scans = vec![FnScan {
            fn_name: "balance_of".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-004"),
            "non-transfer function should not trigger AUTH-004"
        );
    }

    #[test]
    fn auth004_does_not_flag_transfer_ownership() {
        // `transfer_ownership` is an admin-management function, not a token
        // transfer — it must not trigger AUTH-004.
        let scans = vec![FnScan {
            fn_name: "transfer_ownership".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-004"),
            "transfer_ownership should not trigger AUTH-004"
        );
    }

    #[test]
    fn auth004_does_not_flag_admin_transfer() {
        let scans = vec![FnScan {
            fn_name: "admin_transfer".into(),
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
        }];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "AUTH-004"),
            "admin_transfer should not trigger AUTH-004"
        );
    }

    #[test]
    fn cei001_flags_external_call_before_state_write() {
        let scans = vec![FnScan {
            fn_name: "swap".into(),
            require_auth: 0,
            invoke_contract: 1,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: true,
            state_writes: 1,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Cei001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            has(&rep, "CEI-001"),
            "external call before state write should trigger CEI-001"
        );
    }

    #[test]
    fn cei001_does_not_flag_state_write_before_external_call() {
        let scans = vec![FnScan {
            fn_name: "swap_safe".into(),
            require_auth: 0,
            invoke_contract: 1,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Cei001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "CEI-001"),
            "state write before external call should not trigger CEI-001"
        );
    }

    #[test]
    fn cei001_does_not_flag_only_external_call() {
        let scans = vec![FnScan {
            fn_name: "relay".into(),
            require_auth: 0,
            invoke_contract: 1,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: 0,
            is_entrypoint: true,
            returns_value: false,
            start_line: None,
        }];
        let mut rep = AuditReport::default();
        Cei001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "CEI-001"),
            "only external call should not trigger CEI-001"
        );
    }

    #[test]
    fn cei001_does_not_flag_only_state_write() {
        let scans = vec![FnScan {
            fn_name: "set_state".into(),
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
        }];
        let mut rep = AuditReport::default();
        Cei001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(
            !has(&rep, "CEI-001"),
            "only state write should not trigger CEI-001"
        );
    }

    // ── Issue #311: severity follows observed behavior, not the name alone ──

    /// Build an entrypoint scan (the default for contract methods) with an
    /// explicit behavior profile.
    fn scan(name: &str, writes: usize, entry: bool, returns: bool) -> FnScan {
        FnScan {
            fn_name: name.into(),
            require_auth: 0,
            invoke_contract: 0,
            bound: Default::default(),
            usage: Default::default(),
            division_before_multiplication: false,
            external_call_before_state_write: false,
            state_writes: writes,
            is_entrypoint: entry,
            returns_value: returns,
            start_line: None,
        }
    }

    fn severity_of(rep: &AuditReport, rule_id: &str) -> Option<Severity> {
        rep.findings
            .iter()
            .find(|f| f.rule_id == rule_id)
            .map(|f| f.severity)
    }

    #[test]
    fn auth001_read_only_accessor_is_not_critical() {
        // Issue #311 false positive: `admin_balance` returns a value and writes
        // nothing, so it cannot be a missing-authorization defect.
        for name in ["get_paused", "admin_balance", "burn_supply", "mint_supply"] {
            let scans = vec![scan(name, 0, true, true)];
            let mut rep = AuditReport::default();
            Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
            assert_eq!(
                severity_of(&rep, "AUTH-001"),
                Some(Severity::Info),
                "{name} is a read-only accessor and must not be critical"
            );
        }
    }

    #[test]
    fn auth004_read_only_transfer_is_not_critical() {
        let scans = vec![scan("transfer", 0, true, true)];
        let mut rep = AuditReport::default();
        Auth004.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert_eq!(
            severity_of(&rep, "AUTH-004"),
            Some(Severity::Info),
            "a value-returning `transfer` with no side effect must not be critical"
        );
    }

    #[test]
    fn auth001_unguarded_privileged_setter_is_critical() {
        // Issue #311 false negative: admin setters are the shape that matters.
        for name in [
            "set_owner",
            "set_fee",
            "set_treasury",
            "grant_role",
            "revoke_role",
            "drain",
        ] {
            let scans = vec![scan(name, 1, true, false)];
            let mut rep = AuditReport::default();
            Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
            assert_eq!(
                severity_of(&rep, "AUTH-001"),
                Some(Severity::Critical),
                "{name} writes state without auth and must stay critical"
            );
        }
    }

    #[test]
    fn auth001_guarded_privileged_setter_is_not_reported() {
        let mut s = scan("set_owner", 1, true, false);
        s.require_auth = 1;
        let scans = vec![s];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert!(!has(&rep, "AUTH-001"), "guarded setter must stay clean");
    }

    #[test]
    fn auth001_internal_helper_is_not_critical() {
        // The liquidity_pool false positive: a private helper named
        // `burn_shares` is not reachable by external callers; its entrypoint
        // holds the auth responsibility.
        let scans = vec![scan("burn_shares", 1, false, false)];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert_eq!(
            severity_of(&rep, "AUTH-001"),
            Some(Severity::Info),
            "an internal helper must not be reported as critical"
        );
    }

    #[test]
    fn auth001_unrecognized_write_setter_stays_critical() {
        // Conservative direction: a setter whose write goes through an
        // unrecognized helper has no side-effect signal, so it stays loud
        // rather than being silently demoted.
        let scans = vec![scan("set_owner", 0, true, false)];
        let mut rep = AuditReport::default();
        Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
        assert_eq!(
            severity_of(&rep, "AUTH-001"),
            Some(Severity::Critical),
            "a void-returning setter with no detected write must stay critical"
        );
    }

    #[test]
    fn auth001_preserved_controls_still_critical() {
        // Regression: functions the pre-change implementation flagged must keep
        // their rule id and severity.
        for name in [
            "mint",
            "pause",
            "set_admin",
            "initialize",
            "withdraw",
            "burn",
        ] {
            let scans = vec![scan(name, 1, true, false)];
            let mut rep = AuditReport::default();
            Auth001.check(&scans, &crate::audit::AuditContext { spec: None }, &mut rep);
            assert_eq!(
                severity_of(&rep, "AUTH-001"),
                Some(Severity::Critical),
                "{name} must keep its critical AUTH-001 finding"
            );
        }
    }
}
