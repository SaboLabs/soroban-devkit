//! Phase 3 tests A–F: canonical artifact + deterministic replay.
//!
//! Same fixtures as Phase 2. The findings exercised here come from rules
//! *declared in this test*, so they are known fixture behavior under an
//! explicit oracle rule — never real-world vulnerability discovery.

use std::collections::BTreeMap;

use sdkt_fuzz::{
    replay, replay_json, run_campaign_artifacts, CampaignInput, Classification, ExecutionStatus,
    Executor, Expected, ExpectedBehavior, FunctionCall, ReasonCode,
};
use soroban_env_host::xdr::{ScVal, ScVec};

const COUNTER_WASM: &[u8] = include_bytes!("../../../crates/sdkt-cli/tests/fixtures/us_new.wasm");

/// Declared rule: `hello` must return 43 while it actually returns 42.
/// That is a RETURN_MISMATCH under the declaration.
fn hello_rule() -> BTreeMap<String, Expected> {
    let mut m = BTreeMap::new();
    m.insert(
        "hello".to_string(),
        Expected {
            behavior: ExpectedBehavior::Success {
                expect_return: Some(ScVal::U32(43)),
            },
            ..Default::default()
        },
    );
    m
}

fn campaign(seed: [u8; 32]) -> (sdkt_fuzz::CampaignResult, Vec<sdkt_fuzz::FindingArtifact>) {
    let mut input = CampaignInput::new(COUNTER_WASM, seed).unwrap();
    input.cases = 4;
    input.mutations_per_case = 2;
    run_campaign_artifacts(&input, &hello_rule()).unwrap()
}

// ---------------------------------------------------------------------------
// A. artifact determinism
// ---------------------------------------------------------------------------

#[test]
fn artifact_deterministic_bytes_and_hash() {
    let (_, a) = campaign([31u8; 32]);
    let (_, b) = campaign([31u8; 32]);
    assert!(!a.is_empty(), "the declared rule must yield findings");
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b.iter()) {
        assert_eq!(
            x.canonical_bytes(),
            y.canonical_bytes(),
            "canonical bytes must be stable"
        );
        assert_eq!(
            x.canonical_hash(),
            y.canonical_hash(),
            "canonical hash must be stable"
        );
        assert_eq!(x, y, "the artifact itself must round-trip identically");
    }
    // Canonical form is JSON with sorted keys and no insignificant space.
    let json = a[0].canonical_json();
    assert!(!json.contains('\n'), "canonical JSON has no newlines");
    assert!(!json.contains(": "), "canonical JSON has no spaced colons");
    assert_eq!(a[0].canonical_hash().len(), 64, "sha256 hex");
}

// ---------------------------------------------------------------------------
// B. artifact completeness
// ---------------------------------------------------------------------------

#[test]
fn artifact_is_self_contained_for_replay() {
    let (_, artifacts) = campaign([32u8; 32]);
    let art = &artifacts[0];

    assert_eq!(art.schema_version, sdkt_fuzz::SCHEMA_VERSION);
    assert_eq!(art.campaign.wasm_sha256.len(), 64, "wasm sha256 recorded");
    assert_eq!(art.seed().unwrap().len(), 32, "seed recoverable");
    assert!(!art.case_id.is_empty());
    assert_eq!(art.function, "hello");
    assert_eq!(art.auth_mode, "no_auth");
    assert_eq!(art.reason_code, "RETURN_MISMATCH");

    // Steps decode to runnable calls with typed args.
    let steps = art.steps().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].function, "hello");

    // Environment and expectation round-trip.
    let env = art.environment();
    assert_eq!(env, sdkt_fuzz::Environment::default());
    assert_eq!(
        art.expected().unwrap().behavior,
        ExpectedBehavior::Success {
            expect_return: Some(ScVal::U32(43))
        }
    );

    // Observation carries the schema-stable status, state and budget.
    assert!(matches!(
        art.observation.status,
        sdkt_fuzz::artifact::StatusSnapshot::Returned { .. }
    ));
    assert!(!art.observation.state.is_empty());
    assert!(art.minimization.attempted);

    // Round-trip through JSON keeps everything.
    let back = sdkt_fuzz::parse_artifact(&art.canonical_bytes()).unwrap();
    assert_eq!(&back, art);
}

// ---------------------------------------------------------------------------
// C. replay success
// ---------------------------------------------------------------------------

#[test]
fn replay_reproduces_the_finding() {
    let (_, artifacts) = campaign([33u8; 32]);
    let art = &artifacts[0];
    let outcome = replay(art, COUNTER_WASM).expect("replay runs");
    assert!(
        outcome.is_reproduced(),
        "artifact must reproduce its finding: {outcome:?}"
    );
    match outcome {
        sdkt_fuzz::ReplayOutcome::Reproduced { reason_code, .. } => {
            assert_eq!(reason_code, ReasonCode::ReturnMismatch);
        }
        other => panic!("expected Reproduced, got {other:?}"),
    }

    // Deterministic: repeat gives an identical verdict and hash.
    let again = replay(art, COUNTER_WASM).unwrap();
    assert_eq!(outcome, again);
    assert_eq!(outcome.canonical_hash(), again.canonical_hash());

    // The JSON path (what the CLI uses) agrees.
    let via_json = replay_json(&art.canonical_bytes(), COUNTER_WASM).unwrap();
    assert_eq!(via_json, outcome);
}

// ---------------------------------------------------------------------------
// E. wrong WASM is invalid input, never a finding
// ---------------------------------------------------------------------------

#[test]
fn wrong_wasm_is_invalid_input() {
    let (_, artifacts) = campaign([34u8; 32]);
    let art = &artifacts[0];
    let other_wasm = include_bytes!("fixtures/auth_probe.wasm");

    let err = replay(art, other_wasm).unwrap_err();
    match err {
        sdkt_fuzz::ReplayError::WasmHashMismatch { expected, actual } => {
            assert_eq!(expected, art.campaign.wasm_sha256);
            assert_ne!(actual, expected);
        }
        other => panic!("wrong wasm must be a hash mismatch, got {other:?}"),
    }

    // An empty/garbage WASM is the same class of error, not a finding.
    let err = replay(art, b"").unwrap_err();
    assert!(matches!(
        err,
        sdkt_fuzz::ReplayError::WasmHashMismatch { .. }
    ));
}

// ---------------------------------------------------------------------------
// F. modified artifact: rejected or mismatch, never silently passed
// ---------------------------------------------------------------------------

#[test]
fn modified_artifact_never_silently_succeeds() {
    let (_, artifacts) = campaign([35u8; 32]);
    let art = &artifacts[0];

    // 1. Tamper with the recorded reason code: replay must report a mismatch
    //    or an invalid-artifact error, never a reproduction.
    let mut tampered = art.clone();
    tampered.reason_code = "STATE_MISMATCH".to_string();
    match replay(&tampered, COUNTER_WASM) {
        Err(e) => assert!(matches!(
            e,
            sdkt_fuzz::ReplayError::InvalidArtifact(_)
                | sdkt_fuzz::ReplayError::Malformed(_)
                | sdkt_fuzz::ReplayError::WasmHashMismatch { .. }
        )),
        Ok(outcome) => assert!(
            !outcome.is_reproduced(),
            "a tampered reason code must not reproduce"
        ),
    }

    // 2. Tamper with the recorded expectation so the rule no longer matches
    //    the observation: replay must not report Reproduced.
    let mut tampered = art.clone();
    tampered.expected.behavior = sdkt_fuzz::artifact::BehaviorSnapshot::Success {
        expect_return: Some(sdkt_fuzz::artifact::encode_scval_xdr_hex(&ScVal::U32(42))),
    };
    let outcome = replay(&tampered, COUNTER_WASM).expect("well-formed artifact still replays");
    assert!(
        !outcome.is_reproduced(),
        "a softened expectation must not reproduce the original finding"
    );

    // 3. Corrupt the bytes: must fail as malformed input.
    let mut json = art.canonical_bytes();
    json.truncate(json.len() / 2);
    let err = replay_json(&json, COUNTER_WASM).unwrap_err();
    assert!(matches!(
        err,
        sdkt_fuzz::ReplayError::Malformed(_) | sdkt_fuzz::ReplayError::InvalidArtifact(_)
    ));

    // 4. Unknown schema version: rejected, never guessed.
    let mut bumped = art.clone();
    bumped.schema_version = 99;
    let err = replay_json(&bumped.canonical_bytes(), COUNTER_WASM).unwrap_err();
    assert!(matches!(
        err,
        sdkt_fuzz::ReplayError::UnsupportedSchema { found: 99, .. }
    ));

    // 5. Missing sequence steps: rejected as invalid.
    let mut empty = art.clone();
    empty.sequence.clear();
    let err = replay(&empty, COUNTER_WASM).unwrap_err();
    assert!(matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)));
}

// ---------------------------------------------------------------------------
// H. campaign determinism (finding + artifact stream)
// ---------------------------------------------------------------------------

#[test]
fn campaign_artifact_stream_is_deterministic() {
    let (ra, aa) = campaign([36u8; 32]);
    let (rb, ab) = campaign([36u8; 32]);
    assert_eq!(ra.passed, rb.passed);
    assert_eq!(ra.expected_errors, rb.expected_errors);
    assert_eq!(
        aa.iter().map(|a| a.canonical_hash()).collect::<Vec<_>>(),
        ab.iter().map(|a| a.canonical_hash()).collect::<Vec<_>>(),
        "same config + seed ⇒ identical artifact stream"
    );

    // Different seed ⇒ different stream (at least one artifact differs).
    let (_, ac) = campaign([37u8; 32]);
    assert_ne!(
        aa.iter().map(|a| a.canonical_hash()).collect::<Vec<_>>(),
        ac.iter().map(|a| a.canonical_hash()).collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Sanity: only Findings become artifacts
// ---------------------------------------------------------------------------

#[test]
fn only_findings_produce_artifacts() {
    // No declared rule ⇒ everything is PASS ⇒ no artifacts at all.
    let mut input = CampaignInput::new(COUNTER_WASM, [38u8; 32]).unwrap();
    input.cases = 4;
    let (result, artifacts) = run_campaign_artifacts(&input, &BTreeMap::new()).unwrap();
    assert!(result.findings.is_empty());
    assert!(
        artifacts.is_empty(),
        "PASS/EXPECTED_ERROR never produce artifacts"
    );
    assert_eq!(result.passed.len(), 4);

    // EXPECTED_ERROR also produces no artifact.
    let mut input = CampaignInput::new(COUNTER_WASM, [39u8; 32]).unwrap();
    input.cases = 2;
    let mut expectations = BTreeMap::new();
    expectations.insert(
        "hello".to_string(),
        Expected {
            behavior: ExpectedBehavior::Any,
            ..Default::default()
        },
    );
    let (result, artifacts) = run_campaign_artifacts(&input, &expectations).unwrap();
    assert!(artifacts.is_empty());
    assert!(result.findings.is_empty());
    let _ = Classification::Pass;

    // And a finding from the executor path replays away from campaign state.
    let (_, arts) = campaign([40u8; 32]);
    let art = &arts[0];
    // Replay only needs the wasm bytes: nothing from the campaign survives.
    let outcome = sdkt_fuzz::replay(art, COUNTER_WASM).unwrap();
    assert!(outcome.is_reproduced());
    let _ = (
        Executor::new(COUNTER_WASM, Default::default()),
        FunctionCall::new("hello", vec![]),
        ExecutionStatus::Void,
    );
}

// ---------------------------------------------------------------------------
// Unreadable input files are reported as what they are (issue #327)
// ---------------------------------------------------------------------------

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("sdkt-fuzz-replay-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn unreadable_wasm_is_reported_as_wasm_read_failure() {
    let dir = scratch_dir("wasm");
    let artifact_path = dir.join("finding.json");
    let (_, artifacts) = campaign([8u8; 32]);
    std::fs::write(&artifact_path, artifacts[0].canonical_json()).unwrap();
    let missing_wasm = dir.join("no-such.wasm");

    let err = sdkt_fuzz::run_replay(&sdkt_fuzz::ReplayOptions {
        artifact: artifact_path,
        wasm: missing_wasm.clone(),
    })
    .unwrap_err();

    assert!(matches!(err, sdkt_fuzz::ReplayError::WasmRead { .. }));
    let msg = err.to_string();
    assert!(msg.contains("WASM file could not be read"), "{msg}");
    assert!(msg.contains(&missing_wasm.display().to_string()), "{msg}");
    assert!(!msg.contains("artifact JSON could not be parsed"), "{msg}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unreadable_artifact_still_names_the_artifact_path() {
    let dir = scratch_dir("artifact");
    let wasm_path = dir.join("counter.wasm");
    std::fs::write(&wasm_path, COUNTER_WASM).unwrap();
    let missing_artifact = dir.join("no-such.json");

    let err = sdkt_fuzz::run_replay(&sdkt_fuzz::ReplayOptions {
        artifact: missing_artifact.clone(),
        wasm: wasm_path,
    })
    .unwrap_err();

    assert!(matches!(err, sdkt_fuzz::ReplayError::Malformed(_)));
    let msg = err.to_string();
    assert!(
        msg.contains(&missing_artifact.display().to_string()),
        "{msg}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------------------
// G. malformed artifact fields are rejected, never silently repaired (#496)
// ---------------------------------------------------------------------------

#[test]
fn corrupt_event_data_is_rejected() {
    let (_, artifacts) = campaign([41u8; 32]);
    let mut art = artifacts[0].clone();
    art.expected.events = Some(vec![sdkt_fuzz::artifact::EventSnapshot {
        contract_id: None,
        event_type: "Contract".to_string(),
        topics_xdr: vec![],
        data_xdr: "not-valid-hex!!".to_string(),
    }]);
    let err = replay(&art, COUNTER_WASM).unwrap_err();
    assert!(
        matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)),
        "corrupt event data must be an invalid-artifact error, got {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("data_xdr"), "error must name the field: {msg}");
}

#[test]
fn corrupt_expected_state_entry_is_rejected() {
    let (_, artifacts) = campaign([42u8; 32]);

    // Corrupt key.
    let mut art = artifacts[0].clone();
    art.expected.state = Some(vec![sdkt_fuzz::artifact::StateExpectation {
        key_xdr: "zz".to_string(),
        value_xdr: "00".to_string(),
    }]);
    let err = replay(&art, COUNTER_WASM).unwrap_err();
    assert!(
        matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)),
        "corrupt state key must be an invalid-artifact error, got {err:?}"
    );
    assert!(
        err.to_string().contains("state entry"),
        "error must name the field: {err}"
    );

    // Corrupt value.
    let mut art = artifacts[0].clone();
    art.expected.state = Some(vec![sdkt_fuzz::artifact::StateExpectation {
        key_xdr: "00".to_string(),
        value_xdr: "zz".to_string(),
    }]);
    let err = replay(&art, COUNTER_WASM).unwrap_err();
    assert!(
        matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)),
        "corrupt state value must be an invalid-artifact error, got {err:?}"
    );
    assert!(
        err.to_string().contains("state entry"),
        "error must name the field: {err}"
    );
}

// ---------------------------------------------------------------------------
// Issue #494: artifact XDR decoding is depth-bounded
// ---------------------------------------------------------------------------

/// Run `f` on a thread with a large stack. XDR encode/decode of deeply
/// nested `ScVal`s is recursive; the default test-thread stack is too
/// small for values near the depth bound.
fn with_big_stack<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// A `ScVal::Vec` nested `depth` levels around `innermost`.
fn nested_scval(depth: usize, innermost: ScVal) -> ScVal {
    let mut v = innermost;
    for _ in 0..depth {
        v = ScVal::Vec(Some(ScVec::try_from(vec![v]).unwrap()));
    }
    v
}

#[test]
fn over_depth_sequence_argument_is_rejected() {
    with_big_stack(|| {
        let (_, artifacts) = campaign([44u8; 32]);
        let mut art = artifacts[0].clone();

        // 600 nested Vec levels exceeds the 500-depth bound shared with the
        // generic `sdkt decode` path.
        let deep = nested_scval(600, ScVal::U32(1));
        art.sequence[0].args_xdr = vec![sdkt_fuzz::artifact::encode_scval_xdr_hex(&deep)];

        // steps() must fail with an invalid-artifact error, not decode the
        // value and not crash.
        let err = art.steps().unwrap_err();
        assert!(
            matches!(err, sdkt_fuzz::FuzzError::InvalidArtifact(_)),
            "over-depth argument must be FuzzError::InvalidArtifact, got {err:?}"
        );

        // Replay surfaces the same rejection.
        let err = replay(&art, COUNTER_WASM).unwrap_err();
        assert!(
            matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)),
            "over-depth argument must be ReplayError::InvalidArtifact, got {err:?}"
        );
    });
}

#[test]
fn over_depth_expected_return_is_rejected() {
    with_big_stack(|| {
        let (_, artifacts) = campaign([45u8; 32]);
        let mut art = artifacts[0].clone();

        let deep = nested_scval(600, ScVal::U32(1));
        art.expected.behavior = sdkt_fuzz::artifact::BehaviorSnapshot::Success {
            expect_return: Some(sdkt_fuzz::artifact::encode_scval_xdr_hex(&deep)),
        };

        let err = art.expected().unwrap_err();
        assert!(
            matches!(err, sdkt_fuzz::FuzzError::InvalidArtifact(_)),
            "over-depth expectation must be FuzzError::InvalidArtifact, got {err:?}"
        );

        let err = replay(&art, COUNTER_WASM).unwrap_err();
        assert!(
            matches!(err, sdkt_fuzz::ReplayError::InvalidArtifact(_)),
            "over-depth expectation must be ReplayError::InvalidArtifact, got {err:?}"
        );
    });
}

#[test]
fn within_depth_artifact_still_decodes_and_replays() {
    with_big_stack(|| {
        let (_, artifacts) = campaign([46u8; 32]);
        let mut art = artifacts[0].clone();

        // A value nested well under the bound still decodes, value intact.
        let shallow = nested_scval(100, ScVal::U32(1));
        art.sequence[0].args_xdr = vec![sdkt_fuzz::artifact::encode_scval_xdr_hex(&shallow)];
        let steps = art.steps().expect("within-depth argument must decode");
        assert_eq!(steps[0].args.len(), 1);
        assert_eq!(steps[0].args[0], shallow);

        // And the untouched artifact still reproduces its finding.
        let art = &artifacts[0];
        let outcome = replay(art, COUNTER_WASM).expect("well-formed artifact still replays");
        assert!(
            outcome.is_reproduced(),
            "unmodified artifact must still reproduce: {outcome:?}"
        );
    });
}

/// The effective boundary in `ScVal::Vec` nesting: `MAX_XDR_DEPTH` (500)
/// depth units allow 124 nested `Vec` levels and reject 125, calibrated
/// against `stellar-xdr`'s per-node depth accounting. Runs on the default
/// test-thread stack: the deepest *accepted* value must not need an
/// enlarged stack, and rejection happens as soon as the budget is spent.
#[test]
fn depth_boundary_accepts_last_level_and_rejects_next() {
    let (_, artifacts) = campaign([47u8; 32]);

    let mut at_limit = artifacts[0].clone();
    let deepest = nested_scval(124, ScVal::U32(1));
    at_limit.sequence[0].args_xdr = vec![sdkt_fuzz::artifact::encode_scval_xdr_hex(&deepest)];
    let steps = at_limit
        .steps()
        .expect("124 nested Vec levels must decode under the 500 depth bound");
    assert_eq!(steps[0].args[0], deepest);

    let mut over_limit = artifacts[0].clone();
    let too_deep = nested_scval(125, ScVal::U32(1));
    over_limit.sequence[0].args_xdr = vec![sdkt_fuzz::artifact::encode_scval_xdr_hex(&too_deep)];
    let err = over_limit.steps().unwrap_err();
    assert!(
        matches!(err, sdkt_fuzz::FuzzError::InvalidArtifact(_)),
        "125 nested Vec levels must be FuzzError::InvalidArtifact, got {err:?}"
    );
}

#[test]
fn well_formed_expected_state_and_events_still_replay() {
    let (_, artifacts) = campaign([43u8; 32]);
    let mut art = artifacts[0].clone();
    // Copy the recorded observation's own state/events into the expectation:
    // valid hex, matching values — replay must still reproduce the finding.
    art.expected.state = Some(
        art.observation
            .state
            .iter()
            .filter_map(|s| {
                s.value_xdr
                    .as_ref()
                    .map(|v| sdkt_fuzz::artifact::StateExpectation {
                        key_xdr: s.key_xdr.clone(),
                        value_xdr: v.clone(),
                    })
            })
            .collect(),
    );
    art.expected.events = Some(art.observation.events.clone());
    let outcome = replay(&art, COUNTER_WASM).expect("well-formed artifact still replays");
    assert!(
        outcome.is_reproduced(),
        "well-formed artifact must still reproduce: {outcome:?}"
    );
}
