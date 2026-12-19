//! Campaign orchestration: generate → mutate → execute → classify →
//! minimize → canonical artifact.
//!
//! Pipeline (all in-memory unless artifacts are requested):
//!
//! ```text
//! WASM → ContractSpec → CampaignInput → generate/mutate → sequence/env/auth
//!      → baseline → fresh Host + shared ModuleCache → execute
//!      → Observation → Oracle → FINDING → Minimizer → FindingArtifact
//! ```
//!
//! ## Auth wiring (Phase 3)
//!
//! [`CampaignInput::auth_mode`] selects the authorization mode for every
//! case. Entries are built per step by [`crate::auth`] and installed through
//! the host's enforcing authorization path. Two empirically verified host
//! behaviors are relied on, and nothing more:
//!
//! 1. a `SourceAccount` entry whose root invocation matches the executed host
//!    function authenticates the transaction source;
//! 2. a non-matching root, or an `AddressV2` entry carrying an invalid
//!    signature, fails with an `Auth` error.
//!
//! The host does **not** report unconsumed authorization entries, and its
//! public API exposes no authorization trace, so "an entry existed but was
//! never used" is not observable. That limitation is recorded, not papered
//! over: see the Phase 3 verification report.

use sdkt_wasm::{parse_contract_spec, ContractSpec};
use sha2::Digest;

use crate::artifact::{CampaignConfig as ArtifactCampaignConfig, FindingArtifact};
use crate::auth::AuthMode;
use crate::case::FunctionCall;
use crate::environment::Environment;
use crate::error::FuzzError;
use crate::executor::Executor;
use crate::finding::{CaseIdentity, Finding, SkippedFunction};
use crate::generator::{generate_call, GenerationCaps};
use crate::minimizer::{minimize_with_oracle, MinimizationTarget};
use crate::mutation::{mutate_arg, plan_mutation, Mutation, MutationError};
use crate::oracle::{Classification, Expected, Oracle};
use crate::sequence::execute_sequence_auth;

/// What a campaign case does with the generated/mutated input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaseKind {
    /// One call.
    Single,
    /// Ordered call sequence; the final observation is classified.
    Sequence(usize),
}

/// A generated campaign case, pre-execution.
#[derive(Clone, Debug)]
pub struct CampaignCase {
    pub case_id: String,
    pub kind: CaseKind,
    pub function: String,
    /// Steps: one for `Single`, N for `Sequence`.
    pub steps: Vec<FunctionCall>,
    pub auth_mode: AuthMode,
    /// Mutation that produced this case, if any.
    pub mutation: Option<Mutation>,
}

/// Everything a campaign needs, all deterministic.
pub struct CampaignInput {
    pub wasm: Vec<u8>,
    pub spec: ContractSpec,
    pub seed: [u8; 32],
    pub cases: usize,
    /// Restrict the campaign to one function. An unknown or unsupported
    /// function is reported as a skip, never silently ignored.
    pub function: Option<String>,
    /// Sequence length when generating `CaseKind::Sequence` cases.
    pub sequence_length: usize,
    /// Every `n`-th case is a sequence (0 = never).
    pub sequence_every: usize,
    pub generation: GenerationCaps,
    /// Mutations per generated case (0 = generation only).
    pub mutations_per_case: usize,
    /// Deterministic environment for all executions.
    pub environment: Environment,
    /// Authorization mode every case executes under.
    pub auth_mode: AuthMode,
}

impl CampaignInput {
    pub fn new(wasm: &[u8], seed: [u8; 32]) -> Result<Self, FuzzError> {
        let spec = parse_contract_spec(wasm)
            .map_err(|e| FuzzError::InvalidConfig(format!("ContractSpec: {e}")))?;
        Ok(Self {
            wasm: wasm.to_vec(),
            spec,
            seed,
            cases: 16,
            function: None,
            sequence_length: 2,
            sequence_every: 0,
            generation: GenerationCaps::default(),
            mutations_per_case: 2,
            environment: Environment::default(),
            auth_mode: AuthMode::NoAuth,
        })
    }

    /// The function names this campaign may exercise, honouring the
    /// `function` filter.
    pub fn selectable(&self) -> (Vec<String>, Vec<SkippedFunction>) {
        let (all_ok, all_skipped) = crate::finding::selectable(&self.spec);
        match &self.function {
            None => (all_ok, all_skipped),
            Some(want) => {
                if all_ok.iter().any(|f| f == want) {
                    (vec![want.clone()], Vec::new())
                } else if let Some(skip) = all_skipped.iter().find(|s| &s.function == want) {
                    (Vec::new(), vec![skip.clone()])
                } else {
                    (
                        Vec::new(),
                        vec![SkippedFunction {
                            function: want.clone(),
                            reason: "function not present in ContractSpec".to_string(),
                        }],
                    )
                }
            }
        }
    }

    /// Artifact-ready configuration snapshot for this campaign.
    pub fn artifact_config(&self) -> ArtifactCampaignConfig {
        ArtifactCampaignConfig {
            wasm_sha256: hex(&sha2::Sha256::digest(&self.wasm)),
            seed_hex: hex(&self.seed),
            cases: self.cases,
            function: self.function.clone(),
            sequence_length: self.sequence_length,
            sequence_every: self.sequence_every,
            mutations_per_case: self.mutations_per_case,
            generation: self.generation.into(),
            environment: crate::artifact::EnvironmentSnapshot::from(&self.environment),
            auth_modes: vec![self.auth_mode.name().to_string()],
        }
    }
}

/// In-memory campaign result.
#[derive(Clone, Debug, Default)]
pub struct CampaignResult {
    /// Case ids whose observations classified as PASS.
    pub passed: Vec<String>,
    /// Case ids whose observations matched a declared EXPECTED_ERROR.
    pub expected_errors: Vec<String>,
    /// Classified findings (with minimization attached).
    pub findings: Vec<Finding>,
    /// Functions skipped, with reasons (never silent).
    pub skipped_functions: Vec<SkippedFunction>,
    /// Cases actually executed.
    pub executed: usize,
    /// Declared expectation function names that were evaluated in at least one case.
    pub evaluated_expectations: Vec<String>,
    /// Declared expectation function names that could not be evaluated.
    pub skipped_expectations: Vec<SkippedFunction>,
}

impl CampaignResult {
    /// Minimized findings only.
    pub fn minimized_findings(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|f| f.minimization.attempted)
    }
}

/// Run the campaign: generate → mutate → execute → classify → minimize.
pub fn run_campaign(
    input: &CampaignInput,
    expectations: &std::collections::BTreeMap<String, Expected>,
) -> Result<CampaignResult, FuzzError> {
    run_campaign_inner(input, expectations).map(|(result, _)| result)
}

/// Run the campaign and produce one canonical artifact per finding.
pub fn run_campaign_artifacts(
    input: &CampaignInput,
    expectations: &std::collections::BTreeMap<String, Expected>,
) -> Result<(CampaignResult, Vec<FindingArtifact>), FuzzError> {
    run_campaign_inner(input, expectations)
}

pub(crate) fn validate_plan_inputs(
    input: &CampaignInput,
) -> Result<(Vec<String>, Vec<SkippedFunction>), FuzzError> {
    if input.cases == 0 {
        return Err(FuzzError::InvalidConfig(
            "cases must be greater than 0".to_string(),
        ));
    }
    let (functions, skipped) = input.selectable();
    if functions.is_empty() {
        return match &input.function {
            Some(want) => {
                let reason = skipped
                    .first()
                    .map(|s| s.reason.as_str())
                    .unwrap_or("no runnable function matched");
                Err(FuzzError::InvalidConfig(format!(
                    "function filter '{want}' matched no runnable function ({reason})"
                )))
            }
            None => Err(FuzzError::InvalidConfig(format!(
                "contract has no runnable functions ({} skipped)",
                skipped.len()
            ))),
        };
    }
    Ok((functions, skipped))
}

/// One case after generation and mutation, before any execution.
struct PlannedCase {
    case_id: String,
    is_sequence: bool,
    steps: Vec<FunctionCall>,
    /// Mutations actually applied, in order.
    mutations: Vec<Mutation>,
}

/// Generate and mutate case `case_number` for `function`. Pure and
/// deterministic: no executor, no host, no I/O. Shared by the execution path
/// and [`plan_campaign`] so a dry run plans exactly what a real run executes.
fn build_case(
    input: &CampaignInput,
    function: &str,
    case_number: usize,
) -> Result<PlannedCase, FuzzError> {
    let function = function.to_string();
    let case_id = format!("case{case_number:04}");
    let is_sequence = input.sequence_every > 0
        && input.sequence_length > 1
        && case_number.is_multiple_of(input.sequence_every);

    // --- Generate the base call (or sequence) ----------------------
    let base_call = generate_call(
        &input.spec,
        &function,
        &input.seed,
        &case_id,
        input.generation,
    )
    .map_err(|e| FuzzError::InvalidConfig(format!("generator: {e}")))?;
    let mut steps: Vec<FunctionCall> = if is_sequence {
        (0..input.sequence_length)
            .map(|i| {
                let seq_case_id = format!("{case_id}/gen{i}");
                let generated = generate_call(
                    &input.spec,
                    &function,
                    &input.seed,
                    &seq_case_id,
                    input.generation,
                )
                .map_err(|e| FuzzError::InvalidConfig(format!("generator: {e}")))?;
                Ok(FunctionCall::new(function.clone(), generated.args))
            })
            .collect::<Result<Vec<_>, FuzzError>>()?
    } else {
        vec![FunctionCall::new(function.clone(), base_call.args)]
    };

    // --- Mutations (typed, deterministic, non-targets preserved) ---
    let mut mutations: Vec<Mutation> = Vec::new();
    if input.mutations_per_case > 0 && !is_sequence {
        let param_types: Vec<&sdkt_wasm::ContractType> = input
            .spec
            .functions
            .iter()
            .find(|f| f.name == function)
            .map(|f| f.parameters.iter().map(|p| &p.type_).collect())
            .unwrap_or_default();
        let args = &mut steps[0].args;
        for m in 0..input.mutations_per_case {
            let Some((arg_index, operator)) = plan_mutation(&param_types, &input.seed, &case_id, m)
            else {
                break;
            };
            if arg_index >= args.len() {
                continue;
            }
            let t = param_types[arg_index];
            match mutate_arg(
                t,
                args,
                arg_index,
                operator,
                &input.seed,
                &case_id,
                input.generation,
            ) {
                Ok(mutation) => {
                    *args = mutation.args.clone();
                    mutations.push(mutation);
                }
                Err(MutationError::NoApplicableMutation)
                | Err(MutationError::ArgIndexOutOfRange { .. }) => continue,
                Err(e) => return Err(FuzzError::Execution(format!("mutation: {e}"))),
            }
        }
    }

    Ok(PlannedCase {
        case_id,
        is_sequence,
        steps,
        mutations,
    })
}

/// One planned case of a dry run.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PlannedCaseSummary {
    pub case_id: String,
    pub function: String,
    /// `single` or `sequence`.
    pub kind: String,
    /// Names of the mutation operators actually applied, in order.
    pub operators: Vec<String>,
    pub auth_mode: String,
}

/// The case plan for a campaign, produced without executing anything.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CampaignPlan {
    pub cases: Vec<PlannedCaseSummary>,
    pub skipped_functions: Vec<SkippedFunction>,
}

/// Plan a campaign without creating an executor or running the host.
/// Validates exactly like [`run_campaign`] (zero cases and an unknown or
/// unrunnable function filter are the same errors).
pub fn plan_campaign(input: &CampaignInput) -> Result<CampaignPlan, FuzzError> {
    let (functions, skipped) = validate_plan_inputs(input)?;
    let mut cases = Vec::with_capacity(input.cases);
    for case_number in 0..input.cases {
        let function = &functions[case_number % functions.len()];
        let built = build_case(input, function, case_number)?;
        cases.push(PlannedCaseSummary {
            case_id: built.case_id,
            function: function.clone(),
            kind: if built.is_sequence {
                "sequence"
            } else {
                "single"
            }
            .to_string(),
            operators: built
                .mutations
                .iter()
                .map(|m| m.operator.name().to_string())
                .collect(),
            auth_mode: input.auth_mode.name().to_string(),
        });
    }
    Ok(CampaignPlan {
        cases,
        skipped_functions: skipped,
    })
}

fn run_campaign_inner(
    input: &CampaignInput,
    expectations: &std::collections::BTreeMap<String, Expected>,
) -> Result<(CampaignResult, Vec<FindingArtifact>), FuzzError> {
    let (functions, skipped) = validate_plan_inputs(input)?;

    let executor = Executor::new(&input.wasm, default_config(input)?)?;
    let artifact_config = input.artifact_config();

    let mut result = CampaignResult {
        skipped_functions: skipped,
        ..Default::default()
    };
    let mut artifacts: Vec<FindingArtifact> = Vec::new();
    let mut evaluated_set = std::collections::BTreeSet::new();

    for case_number in 0..input.cases {
        let function = functions[case_number % functions.len()].clone();
        if expectations.contains_key(&function) {
            evaluated_set.insert(function.clone());
        }
        let PlannedCase {
            case_id,
            is_sequence,
            mut steps,
            mutations,
        } = build_case(input, &function, case_number)?;
        let mutation_chain: Vec<Mutation> = mutations;

        // --- Expectation & oracle --------------------------------------
        let expected = expectations.get(&function).cloned().unwrap_or_default();
        let oracle = Oracle::with_auth_mode(expected.clone(), input.auth_mode);

        // --- Authorization entries for this case -----------------------
        let auth_per_step = auth_for_steps(&executor, &steps, input.auth_mode, &case_id)?;

        // --- Execute ----------------------------------------------------
        let observation = if is_sequence {
            execute_sequence_auth(
                &executor,
                &[],
                &input.environment,
                &steps,
                &case_id,
                &auth_per_step,
            )?
            .final_observation
        } else {
            let case = executor.case(&case_id, steps[0].clone(), Vec::new());
            match auth_per_step.first() {
                Some(entries) => executor.execute_with_auth(&case, &input.environment, entries)?,
                None => executor.execute_with(&case, &input.environment)?,
            }
        };

        // --- Classify ---------------------------------------------------
        let classification = oracle.classify(&observation);
        result.executed += 1;
        match classification {
            Classification::Pass => result.passed.push(case_id),
            Classification::ExpectedError => result.expected_errors.push(case_id),
            Classification::Finding(reason) => {
                let outcome = minimize_with_oracle(
                    &executor,
                    MinimizationTarget {
                        steps: steps.clone(),
                        baseline: Vec::new(),
                        environment: input.environment.clone(),
                    },
                    Some(&oracle),
                    &Classification::Finding(reason),
                    observation.is_success(),
                )?;
                steps = outcome.steps.clone();

                // Re-observe the minimized case for the finding record.
                let minimized_auth = auth_for_steps(&executor, &steps, input.auth_mode, &case_id)?;
                let minimized_observation = if steps.len() > 1 {
                    execute_sequence_auth(
                        &executor,
                        &[],
                        &input.environment,
                        &steps,
                        &case_id,
                        &minimized_auth,
                    )?
                    .final_observation
                } else {
                    let case = executor.case(&case_id, steps[0].clone(), Vec::new());
                    match minimized_auth.first() {
                        Some(entries) => {
                            executor.execute_with_auth(&case, &input.environment, entries)?
                        }
                        None => executor.execute_with(&case, &input.environment)?,
                    }
                };

                let identity = CaseIdentity {
                    case_id: case_id.clone(),
                    wasm_hash: hex(&executor.wasm_hash()),
                    function: function.clone(),
                    mutation_id: mutation_chain.last().map(|m| m.mutation_id.clone()),
                    operator: mutation_chain.last().map(|m| m.operator.name().to_string()),
                    mutation_ids: mutation_chain
                        .iter()
                        .map(|m| m.mutation_id.clone())
                        .collect(),
                    operators: mutation_chain
                        .iter()
                        .map(|m| m.operator.name().to_string())
                        .collect(),
                    auth_mode: input.auth_mode.name().to_string(),
                };
                let mut minimization = outcome.minimization;
                minimization.preserved =
                    oracle.classify(&minimized_observation) == Classification::Finding(reason);

                let finding = Finding {
                    reason_code: reason,
                    identity,
                    case: executor.case(&case_id, steps[0].clone(), Vec::new()),
                    // The full executed (post-minimization) sequence: the
                    // same list the artifact's `sequence` is built from,
                    // and the input `minimized_observation` is the final
                    // step's observation of.
                    steps: steps.clone(),
                    mutation: mutation_chain.last().cloned(),
                    mutations: mutation_chain,
                    environment: input.environment.clone(),
                    expected,
                    observation: minimized_observation,
                    minimization,
                };
                artifacts.push(FindingArtifact::from_finding(
                    &finding,
                    artifact_config.clone(),
                    &steps,
                    &input.wasm,
                ));
                result.findings.push(finding);
            }
        }
    }

    if result.executed == 0 {
        return Err(FuzzError::InvalidConfig(
            "campaign executed 0 cases".to_string(),
        ));
    }

    let (_, all_skipped) = crate::finding::selectable(&input.spec);
    let mut evaluated_expectations: Vec<String> = Vec::new();
    let mut skipped_expectations: Vec<SkippedFunction> = Vec::new();
    for fn_name in expectations.keys() {
        if evaluated_set.contains(fn_name) {
            evaluated_expectations.push(fn_name.clone());
        } else {
            let reason = all_skipped
                .iter()
                .find(|s| &s.function == fn_name)
                .map(|s| s.reason.clone())
                .unwrap_or_else(|| {
                    if input.function.as_deref().is_some_and(|f| f != fn_name) {
                        "excluded by --function filter".to_string()
                    } else {
                        "not reached within case budget".to_string()
                    }
                });
            let skip = SkippedFunction {
                function: fn_name.clone(),
                reason,
            };
            if !result
                .skipped_functions
                .iter()
                .any(|s| s.function == skip.function)
            {
                result.skipped_functions.push(skip.clone());
            }
            skipped_expectations.push(skip);
        }
    }
    result.evaluated_expectations = evaluated_expectations;
    result.skipped_expectations = skipped_expectations;

    Ok((result, artifacts))
}

/// Build the per-step authorization entries for a case.
///
/// `NoAuth` yields an empty vector (the host enforces with no
/// authorizations). Other modes build one entry per step via
/// [`crate::auth::invoke_auth_entries`], with that step's call as the root.
fn auth_for_steps(
    executor: &Executor,
    steps: &[FunctionCall],
    mode: AuthMode,
    case_id: &str,
) -> Result<Vec<Vec<Vec<u8>>>, FuzzError> {
    if mode == AuthMode::NoAuth {
        return Ok(Vec::new());
    }
    let mut per_step = Vec::with_capacity(steps.len());
    for (i, call) in steps.iter().enumerate() {
        let contract = executor
            .case(format!("{case_id}/step{i}"), call.clone(), Vec::new())
            .contract_address();
        per_step.push(invoke_auth_entries_for(executor, i, mode, &contract, call)?);
    }
    Ok(per_step)
}

fn invoke_auth_entries_for(
    _executor: &Executor,
    _step: usize,
    mode: AuthMode,
    contract: &soroban_env_host::xdr::ScAddress,
    call: &FunctionCall,
) -> Result<Vec<Vec<u8>>, FuzzError> {
    crate::auth::invoke_auth_entries(mode, contract, call)
}

fn default_config(input: &CampaignInput) -> Result<crate::config::FuzzConfig, FuzzError> {
    let cfg = crate::config::FuzzConfig {
        seed: input.seed,
        ..Default::default()
    };
    input.environment.validate(&cfg)?;
    Ok(cfg)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Count `(sequence_cases, single_step_cases)` for an executed campaign.
///
/// Matches the `is_sequence` branch in [`run_campaign`]: when
/// `sequence_every > 0` and `sequence_length > 1`, every case whose 0-based
/// index is a multiple of `sequence_every` executes as a sequence and the
/// remaining cases execute as single-step calls.
pub fn sequence_case_counts(
    executed: usize,
    sequence_length: usize,
    sequence_every: usize,
) -> (usize, usize) {
    if sequence_every > 0 && sequence_length > 1 {
        let sequences = (0..executed)
            .filter(|c| c.is_multiple_of(sequence_every))
            .count();
        (sequences, executed.saturating_sub(sequences))
    } else {
        (0, executed)
    }
}

/// Convenience: a one-line summary (logging only).
pub fn summarize(result: &CampaignResult) -> String {
    format!(
        "executed={} passed={} expected_errors={} findings={} skipped={}",
        result.executed,
        result.passed.len(),
        result.expected_errors.len(),
        result.findings.len(),
        result.skipped_functions.len(),
    )
}
