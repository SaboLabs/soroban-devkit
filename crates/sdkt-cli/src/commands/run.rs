//! `sdkt run <SCENARIO.toml>` — scripted multi-step contract scenario runner.
//!
//! Executes an ordered `[[steps]]` list of `call` (read-only simulation) and
//! `invoke` (simulate → sign → submit → poll) steps against one or more
//! contracts, with `${steps.<id>.result}` / `${steps.<id>.tx_hash}` value
//! passing and JSON-pointer `[[steps.assert]]` assertions.
//!
//! Exit codes:
//! - `0`: every step and assertion passed (or `--dry-run` succeeded).
//! - `1`: a step failed at runtime or an assertion failed (naming the step).
//! - `2`: usage / validation error (unreadable file, malformed TOML, invalid
//!   step ID, unknown step/field reference, unresolvable alias, malformed args,
//!   or invalid CLI flags).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use sdkt_rpc::{invoke_contract, simulate_transaction, PollConfig, SorobanRpcClient};
use sdkt_xdr::builder::{build_invoke_transaction, InvokeTransactionParams};
use sdkt_xdr::sign::{Ed25519Signer, Network};
use sdkt_xdr::{json_args_to_base64, scval_from_base64};
use stellar_xdr::ScVal;

/// Error classification for `sdkt run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunCliError {
    /// Usage or validation error → exit 2.
    Usage(String),
    /// Runtime step execution or assertion failure → exit 1.
    StepFailed {
        step_id: String,
        message: String,
        report: Option<ScenarioSummary>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Call,
    Invoke,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn as_vec(&self) -> Vec<String> {
        match self {
            StringOrVec::One(s) => vec![s.clone()],
            StringOrVec::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioFile {
    #[serde(default)]
    pub steps: Vec<ScenarioStep>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioStep {
    pub id: String,
    pub kind: StepKind,
    pub contract: String,
    pub function: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    args_json: Option<StringOrVec>,
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub no_wait: bool,
    #[serde(default, rename = "assert")]
    pub assertions: Vec<StepAssertion>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepAssertion {
    pub path: String,
    #[serde(default)]
    pub equals: Option<Value>,
    #[serde(default)]
    pub exists: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssertionOutcome {
    pub path: String,
    pub passed: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StepOutcome {
    pub id: String,
    pub kind: StepKind,
    pub contract: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub function: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<AssertionOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScenarioSummary {
    pub scenario: String,
    pub dry_run: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    pub steps: Vec<StepOutcome>,
}

/// Recorded outputs from a completed step, used for `${steps.<id>.<field>}` substitution.
#[derive(Debug, Clone, Default)]
pub struct StepOutputs {
    pub result: Option<Value>,
    pub tx_hash: Option<String>,
}

#[derive(Debug, Clone)]
struct ValidatedStep {
    raw: ScenarioStep,
    resolved_contract: crate::ResolvedContractRef,
    args_json_list: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunFormat {
    Pretty,
    Json,
}

fn parse_run_format(s: &str) -> Result<RunFormat, RunCliError> {
    match s.to_lowercase().as_str() {
        "pretty" => Ok(RunFormat::Pretty),
        "json" => Ok(RunFormat::Json),
        _ => Err(RunCliError::Usage(format!(
            "invalid format '{s}' (expected pretty or json)"
        ))),
    }
}

fn is_valid_step_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Resolve a contract reference (`C...` ID or workspace alias via `.sdkt-deployments.json`).
fn resolve_scenario_contract(
    raw: &str,
    network_key: &str,
    record_path: &Path,
) -> Result<crate::ResolvedContractRef, String> {
    if let Some(alias) = raw.strip_prefix('@') {
        return lookup_alias(alias, network_key, record_path);
    }
    // Stellar contract StrKeys start with 'C' and are 56 base32 characters.
    if raw.starts_with('C')
        && raw.len() == 56
        && raw.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Ok(crate::ResolvedContractRef {
            contract_id: raw.to_string(),
            alias: None,
        });
    }
    lookup_alias(raw, network_key, record_path)
}

fn lookup_alias(
    alias: &str,
    network_key: &str,
    record_path: &Path,
) -> Result<crate::ResolvedContractRef, String> {
    if alias.is_empty() {
        return Err(format!(
            "Unknown deployment alias '' for network profile '{network_key}'"
        ));
    }
    let record_file = sdkt_core::deployment::DeploymentRecordFile::read(record_path)?;
    match record_file.record_for(network_key, alias) {
        Some(record) => Ok(crate::ResolvedContractRef {
            contract_id: record.contract_id.clone(),
            alias: Some(alias.to_string()),
        }),
        None => Err(format!(
            "Unknown deployment alias '{alias}' for network profile '{network_key}' (not found in {})",
            record_path.display()
        )),
    }
}

/// Extract all `${...}` placeholder expressions from a string.
fn extract_placeholders(input: &str) -> Result<Vec<(usize, usize, String)>, String> {
    let mut out = Vec::new();
    let mut search_from = 0;
    while let Some(rel_start) = input[search_from..].find("${") {
        let start = search_from + rel_start;
        let after_open = start + 2;
        let Some(rel_end) = input[after_open..].find('}') else {
            return Err(format!(
                "unterminated placeholder starting at byte {start} in '{input}'"
            ));
        };
        let end = after_open + rel_end;
        let expr = input[after_open..end].to_string();
        out.push((start, end + 1, expr));
        search_from = end + 1;
    }
    Ok(out)
}

/// Validate a `${steps.<id>.<field>}` expression against earlier steps.
fn validate_placeholder_expr(
    step_id: &str,
    expr: &str,
    prior_steps: &HashMap<String, StepKind>,
) -> Result<(String, String), String> {
    let parts: Vec<&str> = expr.split('.').collect();
    if parts.len() != 3 || parts[0] != "steps" || parts[1].is_empty() || parts[2].is_empty() {
        return Err(format!(
            "step '{step_id}': invalid placeholder '${{{expr}}}' (expected ${{steps.<id>.result}} or ${{steps.<id>.tx_hash}})"
        ));
    }
    let ref_id = parts[1];
    let field = parts[2];
    let Some(ref_kind) = prior_steps.get(ref_id) else {
        return Err(format!(
            "step '{step_id}': references unknown or not-yet-executed step '{ref_id}' in '${{{expr}}}'"
        ));
    };
    let valid_field = match (ref_kind, field) {
        (StepKind::Call, "result") => true,
        (StepKind::Invoke, "tx_hash") => true,
        _ => false,
    };
    if !valid_field {
        let kind_name = match ref_kind {
            StepKind::Call => "call",
            StepKind::Invoke => "invoke",
        };
        return Err(format!(
            "step '{step_id}': step '{ref_id}' ({kind_name}) does not produce field '{field}' in '${{{expr}}}'"
        ));
    }
    Ok((ref_id.to_string(), field.to_string()))
}

fn format_output_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// Substitute `${steps.<id>.<field>}` placeholders in `input` using recorded outputs.
pub fn substitute_placeholders(
    step_id: &str,
    input: &str,
    outputs: &HashMap<String, StepOutputs>,
) -> Result<String, String> {
    let placeholders = extract_placeholders(input)?;
    if placeholders.is_empty() {
        return Ok(input.to_string());
    }
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;
    for (start, end, expr) in placeholders {
        result.push_str(&input[cursor..start]);
        let parts: Vec<&str> = expr.split('.').collect();
        if parts.len() != 3 || parts[0] != "steps" {
            return Err(format!(
                "step '{step_id}': invalid placeholder '${{{expr}}}'"
            ));
        }
        let ref_id = parts[1];
        let field = parts[2];
        let Some(step_out) = outputs.get(ref_id) else {
            return Err(format!(
                "step '{step_id}': references unknown step '{ref_id}' in '${{{expr}}}'"
            ));
        };
        let replacement = match field {
            "result" => step_out
                .result
                .as_ref()
                .map(format_output_value)
                .ok_or_else(|| {
                    format!("step '{step_id}': step '{ref_id}' has no 'result' output")
                })?,
            "tx_hash" => step_out.tx_hash.clone().ok_or_else(|| {
                format!("step '{step_id}': step '{ref_id}' has no 'tx_hash' output")
            })?,
            other => {
                return Err(format!(
                    "step '{step_id}': step '{ref_id}' does not produce field '{other}'"
                ));
            }
        };
        result.push_str(&replacement);
        cursor = end;
    }
    result.push_str(&input[cursor..]);
    Ok(result)
}

/// Parse and validate a scenario TOML string (without network I/O).
pub fn parse_and_validate_scenario(
    toml_text: &str,
    scenario_path: &Path,
    network_key: &str,
    deployment_record_path: &Path,
) -> Result<Vec<ValidatedStep>, String> {
    let parsed: ScenarioFile = toml::from_str(toml_text).map_err(|e| {
        format!(
            "cannot parse scenario '{}': {e}",
            scenario_path.display()
        )
    })?;
    if parsed.steps.is_empty() {
        return Err(format!(
            "scenario '{}' has no [[steps]] entries",
            scenario_path.display()
        ));
    }

    let mut seen_ids = HashSet::new();
    let mut prior_steps: HashMap<String, StepKind> = HashMap::new();
    let mut validated = Vec::with_capacity(parsed.steps.len());

    for (idx, step) in parsed.steps.into_iter().enumerate() {
        if !is_valid_step_id(&step.id) {
            return Err(format!(
                "step #{} has invalid id '{}' (must match [A-Za-z0-9_-]+)",
                idx + 1,
                step.id
            ));
        }
        if !seen_ids.insert(step.id.clone()) {
            return Err(format!("duplicate step id '{}'", step.id));
        }
        if step.function.trim().is_empty() {
            return Err(format!("step '{}' has empty function name", step.id));
        }

        let resolved_contract =
            resolve_scenario_contract(&step.contract, network_key, deployment_record_path)
                .map_err(|e| format!("step '{}': {e}", step.id))?;

        let args_json_list = step
            .args_json
            .as_ref()
            .map(StringOrVec::as_vec)
            .unwrap_or_default();

        for arg in &step.args {
            let placeholders =
                extract_placeholders(arg).map_err(|e| format!("step '{}': {e}", step.id))?;
            if placeholders.is_empty() {
                crate::parse_typed_args(std::slice::from_ref(arg), true)
                    .map_err(|e| format!("step '{}': invalid arg '{arg}': {e}", step.id))?;
            } else {
                for (_, _, expr) in placeholders {
                    validate_placeholder_expr(&step.id, &expr, &prior_steps)?;
                }
            }
        }

        for json_str in &args_json_list {
            let placeholders =
                extract_placeholders(json_str).map_err(|e| format!("step '{}': {e}", step.id))?;
            if placeholders.is_empty() {
                json_args_to_base64(json_str)
                    .map_err(|e| format!("step '{}': invalid args_json: {e}", step.id))?;
            } else {
                for (_, _, expr) in placeholders {
                    validate_placeholder_expr(&step.id, &expr, &prior_steps)?;
                }
            }
        }

        for assertion in &step.assertions {
            if !assertion.path.is_empty() && !assertion.path.starts_with('/') {
                return Err(format!(
                    "step '{}': assertion path '{}' must be a JSON pointer starting with '/'",
                    step.id, assertion.path
                ));
            }
            if assertion.equals.is_none() && assertion.exists.is_none() {
                return Err(format!(
                    "step '{}': assertion at '{}' must specify 'equals' or 'exists'",
                    step.id, assertion.path
                ));
            }
        }

        prior_steps.insert(step.id.clone(), step.kind);
        validated.push(ValidatedStep {
            raw: step,
            resolved_contract,
            args_json_list,
        });
    }

    Ok(validated)
}

/// Convert a decoded `ScVal` into a `serde_json::Value` for recorded step output and value passing.
pub fn scval_to_json_value(val: &ScVal) -> Value {
    match val {
        ScVal::Void => Value::Null,
        ScVal::Bool(b) => Value::Bool(*b),
        ScVal::U32(n) => Value::from(*n),
        ScVal::I32(n) => Value::from(*n),
        ScVal::U64(n) => Value::from(*n),
        ScVal::I64(n) => Value::from(*n),
        ScVal::Timepoint(t) => Value::from(t.0),
        ScVal::Duration(d) => Value::from(d.0),
        ScVal::U128(v) => Value::String(v.to_string()),
        ScVal::I128(v) => Value::String(v.to_string()),
        ScVal::U256(v) => Value::String(v.to_string()),
        ScVal::I256(v) => Value::String(v.to_string()),
        ScVal::String(s) => Value::String(s.to_utf8_string_lossy()),
        ScVal::Symbol(s) => Value::String(s.to_utf8_string_lossy()),
        ScVal::Bytes(b) => Value::String(hex::encode(b.as_slice())),
        ScVal::Address(a) => Value::String(a.to_string()),
        ScVal::Vec(items) => {
            let arr = items
                .as_ref()
                .map(|v| v.iter().map(scval_to_json_value).collect())
                .unwrap_or_default();
            Value::Array(arr)
        }
        ScVal::Map(entries) => {
            let mut map = serde_json::Map::new();
            if let Some(entries) = entries.as_ref() {
                for entry in entries.iter() {
                    let key = format_output_value(&scval_to_json_value(&entry.key));
                    map.insert(key, scval_to_json_value(&entry.val));
                }
            }
            Value::Object(map)
        }
        other => Value::String(sdkt_xdr::envelope::render_scval(other)),
    }
}

fn evaluate_assertions(assertions: &[StepAssertion], output: &Value) -> (bool, Vec<AssertionOutcome>) {
    let mut all_passed = true;
    let mut outcomes = Vec::with_capacity(assertions.len());
    for a in assertions {
        let pointed = output.pointer(&a.path);
        let mut passed = true;
        let mut reasons = Vec::new();

        if let Some(want_exists) = a.exists {
            let actual_exists = pointed.is_some();
            if actual_exists != want_exists {
                passed = false;
                reasons.push(format!(
                    "expected exists={want_exists} at '{}', got exists={actual_exists}",
                    a.path
                ));
            }
        }
        if let Some(want_eq) = &a.equals {
            match pointed {
                Some(actual) if actual == want_eq => {}
                Some(actual) => {
                    passed = false;
                    reasons.push(format!(
                        "expected {want_eq} at '{}', got {actual}",
                        a.path
                    ));
                }
                None => {
                    passed = false;
                    reasons.push(format!("path '{}' not found in step output", a.path));
                }
            }
        }
        if !passed {
            all_passed = false;
        }
        outcomes.push(AssertionOutcome {
            path: a.path.clone(),
            passed,
            message: if reasons.is_empty() {
                "ok".to_string()
            } else {
                reasons.join("; ")
            },
        });
    }
    (all_passed, outcomes)
}

fn resolve_step_args(
    step: &ValidatedStep,
    outputs: &HashMap<String, StepOutputs>,
) -> Result<Vec<String>, String> {
    let mut substituted_typed = Vec::with_capacity(step.raw.args.len());
    for arg in &step.raw.args {
        substituted_typed.push(substitute_placeholders(&step.raw.id, arg, outputs)?);
    }
    let mut encoded = crate::parse_typed_args(&substituted_typed, true)?;
    for raw_json in &step.args_json_list {
        let sub_json = substitute_placeholders(&step.raw.id, raw_json, outputs)?;
        encoded.extend(json_args_to_base64(&sub_json).map_err(|e| e.to_string())?);
    }
    Ok(encoded)
}

fn print_summary(summary: &ScenarioSummary, fmt: RunFormat) {
    match fmt {
        RunFormat::Json => match serde_json::to_string_pretty(summary) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("Error serializing scenario summary: {e}"),
        },
        RunFormat::Pretty => {
            let mode = if summary.dry_run { " (dry-run)" } else { "" };
            println!("Scenario{mode}: {} [{}]", summary.scenario, summary.status);
            for step in &summary.steps {
                println!();
                let kind_str = match step.kind {
                    StepKind::Call => "call",
                    StepKind::Invoke => "invoke",
                };
                println!(
                    "Step [{}] ({kind_str}): {}",
                    step.id, step.status
                );
                println!("  Contract: {}", step.contract);
                if let Some(alias) = &step.alias {
                    println!("  Alias:    @{alias}");
                }
                println!("  Function: {}", step.function);
                if let Some(tx) = &step.tx_hash {
                    println!("  Tx Hash:  {tx}");
                }
                if let Some(out) = &step.output {
                    if let Some(res) = out.get("result") {
                        println!("  Result:   {res}");
                    }
                }
                for a in &step.assertions {
                    let mark = if a.passed { "PASS" } else { "FAIL" };
                    println!("  Assert [{}]: {} ({})", mark, a.path, a.message);
                }
                if let Some(err) = &step.error {
                    println!("  Error:    {err}");
                }
            }
        }
    }
}

/// Execute `sdkt run <SCENARIO.toml>`.
#[allow(clippy::too_many_arguments)]
pub async fn run_scenario(
    scenario_path: PathBuf,
    dry_run: bool,
    format: &str,
    timeout: u64,
    interval: u64,
    net: &crate::NetworkArgs,
) -> Result<ScenarioSummary, RunCliError> {
    let fmt = parse_run_format(format)?;

    let toml_text = std::fs::read_to_string(&scenario_path).map_err(|e| {
        RunCliError::Usage(format!(
            "cannot read scenario '{}': {e}",
            scenario_path.display()
        ))
    })?;

    let network_config = crate::resolve_network_config(
        net.rpc_url.clone(),
        net.network_passphrase.clone(),
        net.network_profile.clone(),
    )
    .map_err(RunCliError::Usage)?;

    let network_key = crate::deployment_network_key(net, &network_config.passphrase);
    let deployment_record_path = Path::new(sdkt_core::deployment::DEPLOYMENT_RECORD_FILE);

    let steps = parse_and_validate_scenario(
        &toml_text,
        &scenario_path,
        &network_key,
        deployment_record_path,
    )
    .map_err(RunCliError::Usage)?;

    let has_invoke = steps.iter().any(|s| s.raw.kind == StepKind::Invoke);
    if has_invoke && !dry_run {
        for s in &steps {
            if s.raw.kind == StepKind::Invoke && !s.raw.no_wait {
                crate::validate_poll_pair(timeout, interval).map_err(RunCliError::Usage)?;
            }
        }
        let network_is_explicit = crate::network_is_explicit(
            &net.rpc_url,
            &net.network_passphrase,
            &net.network_profile,
        );
        if let Err(e) = sdkt_core::guard_mutating_network(&network_config, network_is_explicit) {
            return Err(RunCliError::Usage(e.to_string()));
        }
    }

    let network = match network_config.passphrase.as_str() {
        "Public Global Stellar Network ; September 2015" => Network::Mainnet,
        "Test SDF Future Network ; October 2022" => Network::Futurenet,
        other => Network::Custom(other.to_string()),
    };
    let client = SorobanRpcClient::from_config(&network_config);
    let poll = PollConfig {
        timeout: Duration::from_secs(timeout),
        interval: Duration::from_secs(interval),
    };

    let mut outputs: HashMap<String, StepOutputs> = HashMap::new();
    let mut step_outcomes: Vec<StepOutcome> = Vec::with_capacity(steps.len());
    let scenario_label = scenario_path.display().to_string();

    for step in &steps {
        let step_id = step.raw.id.clone();
        let encoded_args = match resolve_step_args(step, &outputs) {
            Ok(a) => a,
            Err(e) => {
                let err_msg = format!("step '{step_id}': {e}");
                step_outcomes.push(StepOutcome {
                    id: step_id.clone(),
                    kind: step.raw.kind,
                    contract: step.resolved_contract.contract_id.clone(),
                    alias: step.resolved_contract.alias.clone(),
                    function: step.raw.function.clone(),
                    status: "failed".to_string(),
                    tx_hash: None,
                    output: None,
                    assertions: Vec::new(),
                    error: Some(err_msg.clone()),
                });
                let summary = ScenarioSummary {
                    scenario: scenario_label,
                    dry_run,
                    status: "failed".to_string(),
                    failed_step: Some(step_id.clone()),
                    steps: step_outcomes,
                };
                print_summary(&summary, fmt);
                return Err(RunCliError::StepFailed {
                    step_id,
                    message: err_msg,
                    report: Some(summary),
                });
            }
        };

        let simulate_only = dry_run || step.raw.kind == StepKind::Call;
        if simulate_only {
            let source_account = if step.raw.kind == StepKind::Invoke {
                let identity_name = step.raw.identity.as_deref().unwrap_or("default");
                sdkt_storage::IdentityStore::new()
                    .ok()
                    .and_then(|store| store.resolve_signing_identity(identity_name).ok())
                    .map(|id| id.public_key)
                    .unwrap_or_else(|| {
                        "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string()
                    })
            } else {
                "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string()
            };

            let params = InvokeTransactionParams {
                source_account,
                sequence: 0,
                fee: 0,
                contract_id: step.resolved_contract.contract_id.clone(),
                function: step.raw.function.clone(),
                args: encoded_args,
                memo: None,
            };
            let envelope = match build_invoke_transaction(&params) {
                Ok(e) => e,
                Err(e) => {
                    let err_msg = format!("step '{step_id}': failed to build transaction: {e}");
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };

            let resp = match simulate_transaction(&client, &envelope).await {
                Ok(r) => r,
                Err(e) => {
                    let err_msg = format!("step '{step_id}': RPC simulation failed: {e}");
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };
            if let Some(err) = &resp.error {
                let err_msg = format!("step '{step_id}': simulation error: {err}");
                return fail_step(
                    scenario_label,
                    dry_run,
                    fmt,
                    step,
                    None,
                    None,
                    Vec::new(),
                    err_msg,
                    step_outcomes,
                );
            }

            let result_raw = resp
                .results
                .first()
                .map(|r| r.xdr.clone())
                .unwrap_or_default();
            let result_json = if result_raw.is_empty() {
                Value::Null
            } else if let Some(scval) = scval_from_base64(&result_raw) {
                scval_to_json_value(&scval)
            } else {
                Value::String(result_raw.clone())
            };
            let events_json: Vec<String> = resp.events.iter().map(|e| e.to_string()).collect();

            let mut recorded = serde_json::json!({
                "contract": step.resolved_contract.contract_id,
                "function": step.raw.function,
                "result": result_json,
                "result_raw": result_raw,
                "events": events_json,
            });
            if let Some(alias) = &step.resolved_contract.alias {
                recorded["alias"] = Value::String(alias.clone());
            }

            let mut assertion_outcomes = Vec::new();
            if !dry_run {
                let (passed, outcomes_list) =
                    evaluate_assertions(&step.raw.assertions, &recorded);
                assertion_outcomes = outcomes_list;
                if !passed {
                    let failed_msg = assertion_outcomes
                        .iter()
                        .filter(|a| !a.passed)
                        .map(|a| a.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    let err_msg = format!("step '{step_id}': assertion failed: {failed_msg}");
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        Some(recorded),
                        assertion_outcomes,
                        err_msg,
                        step_outcomes,
                    );
                }
            }

            outputs.insert(
                step_id.clone(),
                StepOutputs {
                    result: Some(result_json),
                    tx_hash: if dry_run && step.raw.kind == StepKind::Invoke {
                        Some("dry-run".to_string())
                    } else {
                        None
                    },
                },
            );
            step_outcomes.push(StepOutcome {
                id: step_id,
                kind: step.raw.kind,
                contract: step.resolved_contract.contract_id.clone(),
                alias: step.resolved_contract.alias.clone(),
                function: step.raw.function.clone(),
                status: if dry_run {
                    "simulated".to_string()
                } else {
                    "passed".to_string()
                },
                tx_hash: None,
                output: Some(recorded),
                assertions: assertion_outcomes,
                error: None,
            });
        } else {
            // Live `invoke` step: resolve identity → simulate → sign → submit → poll.
            let identity_name = step.raw.identity.as_deref().unwrap_or("default");
            let identity_store = match sdkt_storage::IdentityStore::new() {
                Ok(s) => s,
                Err(e) => {
                    let err_msg =
                        format!("step '{step_id}': failed to access identity store: {e}");
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };
            let identity_obj = match identity_store.resolve_signing_identity(identity_name) {
                Ok(i) => i,
                Err(e) => {
                    let err_msg = format!(
                        "step '{step_id}': failed to resolve signing identity '{identity_name}': {e}"
                    );
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };
            let signing_key = match identity_store.load_signing_key(&identity_obj.name) {
                Ok(k) => k,
                Err(e) => {
                    let err_msg = format!(
                        "step '{step_id}': failed to load signing key for '{}': {e}",
                        identity_obj.name
                    );
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };
            let signer = Ed25519Signer::from_seed(&signing_key.to_bytes());
            let params = InvokeTransactionParams {
                source_account: identity_obj.public_key,
                sequence: 0,
                fee: 0,
                contract_id: step.resolved_contract.contract_id.clone(),
                function: step.raw.function.clone(),
                args: encoded_args,
                memo: None,
            };

            let res = match invoke_contract(
                &client,
                &params,
                &signer,
                network.clone(),
                &poll,
                !step.raw.no_wait,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    let err_msg = format!("step '{step_id}': invoke failed: {e}");
                    return fail_step(
                        scenario_label,
                        dry_run,
                        fmt,
                        step,
                        None,
                        None,
                        Vec::new(),
                        err_msg,
                        step_outcomes,
                    );
                }
            };

            let result_json = res
                .result_xdr
                .as_deref()
                .and_then(scval_from_base64)
                .map(|v| scval_to_json_value(&v));

            let mut recorded = serde_json::json!({
                "contract": res.contract_id,
                "function": res.function,
                "tx_hash": res.hash,
                "status": res.status,
                "fee": res.fee,
                "events": res.events,
            });
            if let Some(alias) = &step.resolved_contract.alias {
                recorded["alias"] = Value::String(alias.clone());
            }
            if let Some(rx) = &res.result_xdr {
                recorded["result_xdr"] = Value::String(rx.clone());
            }
            if let Some(rj) = &result_json {
                recorded["result"] = rj.clone();
            }
            if let Some(ec) = &res.error_code {
                recorded["error_code"] = Value::String(ec.clone());
            }

            let invoke_ok =
                res.status == "SUCCESS" || (step.raw.no_wait && res.status == "PENDING");
            if !invoke_ok {
                let err_msg = format!(
                    "step '{step_id}': transaction {} ended with status '{}'",
                    res.hash, res.status
                );
                return fail_step(
                    scenario_label,
                    dry_run,
                    fmt,
                    step,
                    Some(res.hash),
                    Some(recorded),
                    Vec::new(),
                    err_msg,
                    step_outcomes,
                );
            }

            let (passed, assertion_outcomes) =
                evaluate_assertions(&step.raw.assertions, &recorded);
            if !passed {
                let failed_msg = assertion_outcomes
                    .iter()
                    .filter(|a| !a.passed)
                    .map(|a| a.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                let err_msg = format!("step '{step_id}': assertion failed: {failed_msg}");
                return fail_step(
                    scenario_label,
                    dry_run,
                    fmt,
                    step,
                    Some(res.hash),
                    Some(recorded),
                    assertion_outcomes,
                    err_msg,
                    step_outcomes,
                );
            }

            outputs.insert(
                step_id.clone(),
                StepOutputs {
                    result: result_json,
                    tx_hash: Some(res.hash.clone()),
                },
            );
            step_outcomes.push(StepOutcome {
                id: step_id,
                kind: step.raw.kind,
                contract: res.contract_id,
                alias: step.resolved_contract.alias.clone(),
                function: res.function,
                status: "passed".to_string(),
                tx_hash: Some(res.hash),
                output: Some(recorded),
                assertions: assertion_outcomes,
                error: None,
            });
        }
    }

    let summary = ScenarioSummary {
        scenario: scenario_label,
        dry_run,
        status: if dry_run {
            "dry_run_passed".to_string()
        } else {
            "passed".to_string()
        },
        failed_step: None,
        steps: step_outcomes,
    };
    print_summary(&summary, fmt);
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn fail_step(
    scenario_label: String,
    dry_run: bool,
    fmt: RunFormat,
    step: &ValidatedStep,
    tx_hash: Option<String>,
    output: Option<Value>,
    assertions: Vec<AssertionOutcome>,
    err_msg: String,
    mut step_outcomes: Vec<StepOutcome>,
) -> Result<ScenarioSummary, RunCliError> {
    let step_id = step.raw.id.clone();
    step_outcomes.push(StepOutcome {
        id: step_id.clone(),
        kind: step.raw.kind,
        contract: step.resolved_contract.contract_id.clone(),
        alias: step.resolved_contract.alias.clone(),
        function: step.raw.function.clone(),
        status: "failed".to_string(),
        tx_hash,
        output,
        assertions,
        error: Some(err_msg.clone()),
    });
    let summary = ScenarioSummary {
        scenario: scenario_label,
        dry_run,
        status: "failed".to_string(),
        failed_step: Some(step_id.clone()),
        steps: step_outcomes,
    };
    print_summary(&summary, fmt);
    Err(RunCliError::StepFailed {
        step_id,
        message: err_msg,
        report: Some(summary),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CONTRACT: &str = "CAE3U7JKESRWZHPEQ72DVNGOQ6WPA7HSPQZL5YV46NPCE4TMUPAGYMEC";

    #[test]
    fn value_passing_substitution_replaces_call_result_and_invoke_tx_hash() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "read_bal".to_string(),
            StepOutputs {
                result: Some(serde_json::json!(42)),
                tx_hash: None,
            },
        );
        outputs.insert(
            "mint".to_string(),
            StepOutputs {
                result: None,
                tx_hash: Some("deadbeef1234".to_string()),
            },
        );

        let sub1 = substitute_placeholders("transfer", "u32:${steps.read_bal.result}", &outputs)
            .expect("substitutes call result");
        assert_eq!(sub1, "u32:42");

        let sub2 = substitute_placeholders("log_tx", "string:${steps.mint.tx_hash}", &outputs)
            .expect("substitutes invoke tx_hash");
        assert_eq!(sub2, "string:deadbeef1234");
    }

    #[test]
    fn validation_rejects_unknown_step_and_wrong_field() {
        let unknown_step_toml = format!(
            r#"
[[steps]]
id = "step_one"
kind = "call"
contract = "{TEST_CONTRACT}"
function = "balance"
args = ["u32:${{steps.missing_step.result}}"]
"#
        );
        let err = parse_and_validate_scenario(
            &unknown_step_toml,
            Path::new("scenario.toml"),
            "testnet",
            Path::new("/nonexistent/.sdkt-deployments.json"),
        )
        .unwrap_err();
        assert!(
            err.contains("step_one") && err.contains("missing_step"),
            "expected error naming both step_one and missing_step, got: {err}"
        );

        let wrong_field_toml = format!(
            r#"
[[steps]]
id = "step_one"
kind = "call"
contract = "{TEST_CONTRACT}"
function = "balance"

[[steps]]
id = "step_two"
kind = "invoke"
contract = "{TEST_CONTRACT}"
function = "transfer"
args = ["string:${{steps.step_one.tx_hash}}"]
"#
        );
        let err_field = parse_and_validate_scenario(
            &wrong_field_toml,
            Path::new("scenario.toml"),
            "testnet",
            Path::new("/nonexistent/.sdkt-deployments.json"),
        )
        .unwrap_err();
        assert!(
            err_field.contains("step_two") && err_field.contains("tx_hash"),
            "expected error naming step_two and tx_hash, got: {err_field}"
        );
    }

    #[test]
    fn validation_rejects_duplicate_ids_and_invalid_ids() {
        let dup_toml = format!(
            r#"
[[steps]]
id = "dup"
kind = "call"
contract = "{TEST_CONTRACT}"
function = "a"

[[steps]]
id = "dup"
kind = "call"
contract = "{TEST_CONTRACT}"
function = "b"
"#
        );
        let err = parse_and_validate_scenario(
            &dup_toml,
            Path::new("scenario.toml"),
            "testnet",
            Path::new("/nonexistent/.sdkt-deployments.json"),
        )
        .unwrap_err();
        assert!(err.contains("duplicate step id 'dup'"), "got: {err}");
    }
}
