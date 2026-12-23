# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **New-only storage snapshot diff entries are reported as Added (#502).** Entries present only in the new snapshot at or above the expiring-soon threshold are now classified as `added` in JSON and shown as Added in pretty output. Low-TTL additions remain `ExpiringSoon` and actionable, while Added entries do not enter the extend plan.
- **Registry parity for `fuzz` and the XDR utilities (#561).** The agent capability registry (`sdkt_core::registry`) now describes `fuzz.campaign`, `fuzz.replay`, `fuzz.compare`, `decode`, and `encode`, which existed in the CLI but were invisible to registry consumers. Entries were verified locally against fixtures (campaign/replay/compare on the committed counter WASM, `encode u32:42` → `decode --format json` round-trip): campaign is `LocalWrite` (finding artifacts; `--dry-run` writes nothing) and the three fuzz commands are verdict-gated (exit 1 with a valid report on findings / non-reproduction / new findings); `fuzz.campaign` and `fuzz.replay` also accept `--format jsonl`, noted in the entry since `OutputFormats` has no jsonl member; `decode` is offline except `--abi-contract`, which fetches the ABI over RPC; `encode` has no `--format` and prints the base64 XDR alone. `registry_cli_parity_test` gains the reverse-direction check for the fuzz family and top-level `decode`/`encode`, reading subcommand names from the real binary's `--help` so a new fuzz subcommand without a registry entry fails CI; `completions` is encoded there as the deliberate exclusion (shell integration, not an agent-plannable capability). No CLI behavior changed and no prose intents were added, so `docs/reference/agent.md` is unchanged.
- **`sdkt audit --explain <RULE_ID>` (#528).** Prints one built-in audit rule in full — id, severity, description, the pattern it flags, and minimal vulnerable / fixed Soroban examples — with or without a source path. `--format json` emits the same fields as one JSON object (`id`, `severity`, `description`, `flags`, `example_vulnerable`, `example_fixed`); `--format sarif` is rejected (same policy as `--list-rules`), and an unknown id exits non-zero naming the id and listing the valid ids. The `AuditRule` trait gains `flags()`, `example_vulnerable()`, and `example_fixed()` with "not documented" defaults, so existing plugin rules compile unchanged; all seven built-in rules (AUTH-001–004, MOVE-001, MATH-001, CEI-001) carry real examples, each cross-checked by a unit test asserting the vulnerable snippet is flagged by its own rule and the fixed snippet passes it. `--list-rules` output, findings, and exit codes are unchanged.
- **Playground inspection report export (#514).** After a successful inspection, the Web Playground results area offers **Download JSON**, **Copy JSON**, and **Copy Markdown summary**. The JSON is the worker inspection payload verbatim plus `file_name`, `sdkt_version` (reported by the worker), and a `generated_by` marker; the Markdown summary lists the file name, SHA-256, size, version, function/type/event counts with names, and the upgrade verdict line when a candidate was compared. The buttons appear only after a successful inspection and are removed on reset, error, or a new selection. Fully offline: no network request, no new dependency. Adds `website/playground/tests/export.test.mjs`.
- **`--args-file` for `sdkt call` and `sdkt invoke` (#509).** A repeatable `--args-file <PATH>` reads call arguments from a JSON array file: a `TYPE:VALUE` string element is parsed like one `--args` value and any other JSON value like one `--args-json` element. Arguments apply in the order `--args`, then `--args-json`, then file contents in flag order (multiple files concatenate). The file is parsed as JSON only (no shell expansion); an unreadable file, invalid JSON, or a bad element fails with a one-line error naming the file before any transaction is built or submitted. `--batch` also conflicts with `--args-file`, and the capability registry lists the new flag for both commands.
- **Runnable generated-client example (`examples/generated-client-usage/`, #534).** A standalone crate (not a workspace member) demonstrating the generate → include → build-args → invoke loop: `client.rs` is the unmodified, checked-in output of `sdkt generate client` against the `us_old.wasm` fixture and must stay byte-identical to a fresh generation, tests assert the exact `TYPE:VALUE` `.args()` strings and rendered `sdkt call` invocations for `TransferCall`/`MintCall`, and the README walks through generation, inclusion, call construction, invocation, and regeneration. No network access required.
- **`sdkt tx validate --verify-signatures` (#563).** `tx validate` now verifies an envelope's signatures offline, against one or more named signers: `--verify-signatures --signer <G...> [--signer <G...>]`. Each named signer is reported `VALID` (at least one hint-matching signature verifies), `MISSING` (no signature carries the hint), or `INVALID` (hint-matching signatures exist but none verifies); signatures whose hint matches no named signer are listed as `UNMATCHED` (index + hex hint) for information only and never affect the exit code. Two keys sharing a hint are evaluated independently, so with a hint collision both are `VALID` when both signatures are present and the key whose signature is absent is `INVALID`. `--signer` takes a `G...` public key only: an `S...` secret or an unparseable value is a usage error (exit 2) that does not name the value, as is `--verify-signatures` without `--signer`; duplicate `--signer` values are deduplicated. The network comes from the usual flags (`--network`, `--network-profile`, `--network-passphrase`); only the passphrase matters and no RPC call is made, so verification is fully offline and a signature made for a different network does not verify. For a fee-bump envelope only the outer signatures are considered. Exit 0 only when structural validation passes and every named signer is `VALID`; exit 1 on any `MISSING`/`INVALID`/structural error, with the structural report printed unchanged and no signature section when structural validation fails. `--format json` adds a `signatures` array (`address`, `hint`, `status`, `candidates`) and an `unmatched` array plus the `network`. Adds `SignatureStatus` / `verify_signature_status` / `PublicKeySigner` to `sdkt-xdr` (`verify_signature` is refactored onto the new status function with its bool contract unchanged, but acceptance is stricter because it now uses `verify_strict`, so some inputs previously accepted may now return `false`) and 13 CLI integration tests, including recorded hint-collision fixtures (seeds 160866 and 172789, shared hint `7717b798`, found by a birthday search over sequential seeds).
- **`sdkt account transactions <ADDRESS>` (#556).** Lists what an account has done recently from Soroban RPC `getTransactions` (`sdkt-rpc::get_account_transactions`): the RPC has no account filter, so the command filters client-side by decoding each transaction's envelope source account (the inner transaction's source for a fee-bump envelope). `--limit` is the RPC page size (1–200, default 50) and never promises a number of matches; `--start-ledger` defaults to the latest ledger minus 100 (clamped to 1) and a start outside the retention window is an error naming the requested start and the `oldestLedger`–`latestLedger` bounds; `--cursor` resumes and cannot combine with `--start-ledger`; `--max-matches` (default 20) and `--max-pages` (default 10) bound the scan, which also stops on a terminal empty page or an exhausted cursor; a sparse empty page whose cursor still points below the latest ledger continues from its cursor instead, and an envelope too deep for the local XDR reader is an error naming the transaction hash rather than a silently skipped transaction. Results keep the RPC's ascending ledger order (oldest first); no matches is an empty list with accounting and exit 0. Pretty output lists ledger, `txHash`, status, and fee per match plus the scanned/matched/pages summary and retention bounds; `--format json` adds `nextCursor` (when the scan stops early), `scanned`, `matched`, `pages`, `oldestLedger`, and `latestLedger`. Read-only: no signing, no submission, no Horizon request.
- **`sdkt project health` (#543).** Aggregates on-chain health across all recorded deployments in `.sdkt-deployments.json` for the selected network profile into one rollup table. Evaluates each deployment via `contract_health` (read-only, no local WASM) and sorts rows worst-first: `critical` and `not_found` first, followed by `at_risk`, and then `healthy`. Columns include alias, contract ID, health verdict, minimum TTL, expiring-entry count, and short on-chain WASM hash. Supports `--fail-on at_risk|critical` (default `critical`): exits 1 when any contract is missing on-chain or its verdict meets or exceeds the threshold; exits 0 otherwise. One record's failure (missing contract or RPC error) is recorded without aborting remaining checks. `--format json` emits per-contract reports alongside summary counts (`healthy`, `at_risk`, `critical`, `not_found`, `error`, `total`). Workspaces with no recorded deployments output `No deployments recorded for network '<network>'.` and exit 0.
- **`sdkt project status --verify` (#542).** Adds a `--verify` flag to `sdkt project status` that proves every recorded deployment still matches its recorded code on-chain. Probes each contract's deployed executable via `probe_deployed_executable` and compares its live WASM hash hash-to-hash against the recorded `wasm_hash` (read-only, no bytecode download, single `getLedgerEntries` read of the instance singleton key). Reports one status per record: `MATCH` (hashes equal), `DRIFT` (contract exists, hash differs), `MISSING` (contract not found on-chain), or `ERROR` (RPC check failed or non-WASM executable, reported per record without aborting the run). Pretty mode prints one line per record (e.g. `token: MATCH`, `vault: DRIFT (recorded: ..., on-chain: ...)`), and `--format json` includes `status` and `on_chain_wasm_hash` in each deployment entry along with a `summary` object (`{"match": N, "drift": N, "missing": N, "error": N}`). Exits 0 when every record is MATCH (or when no deployments are recorded); exits 1 when any record is DRIFT, MISSING, or ERROR. Without `--verify`, behavior, output, and exit codes remain byte-identical to previous releases.
- **`sdkt wasm cache list` (#184).** The WASM cache exposed only aggregate stats (`cache info`) and removal (`cache remove <hash>`, `cache clear`), so inspecting what a cache actually held — which contracts, how large, which hash to target for removal — required external knowledge. `sdkt wasm cache list --network <n>` enumerates every cached entry for the selected network: hash, WASM size, and metadata size, paired by `{hash}.json`/`{hash}.wasm` filename stem, sorted by hash for deterministic ordering, with human-readable sizes (`530 B`, `1.2 KB`) and an `unknown` fallback for a half-pair. `--format json` emits a structured array of entries (`network`, `hash`, `metadata_size_bytes`, `wasm_size_bytes`, `warning`), with `null` sizes marking half-pairs. An empty or not-yet-created cache is a useful empty result (`[]` / "No cached WASM entries"), never an error. A malformed `{hash}.json` produces a per-entry warning — a `⚠` marker in pretty output and a `warning` field in JSON, with the diagnostic on stderr so stdout stays parseable — while the listing still completes. Adds `WasmCache::list_entries` → `CacheEntryInfo` to `sdkt-storage`; no cache format, layout, or `info`/`remove`/`clear` semantics changed.
- **BREAKING: `sdkt fuzz campaign --resource-limit-is-finding` (#366).** The oracle's RESOURCE_LIMIT rule was documented as opt-in ("map budget-class failures to RESOURCE_LIMIT findings; default off") but unreachable from the CLI: `build_expectations` constructed every `Expected` with `..Default::default()`, so a budget-class host error under `--expect-success` was always reported as `UNEXPECTED_ERROR`, indistinguishable from a logic error. The new run-level flag sets `resource_limit_is_finding` on every expectation built for the run (no per-function granularity — the run-level flag is the natural fit for the existing declaration syntax and the default-off design is preserved). Because the rule is only observable when a budget-class error can occur and the runner hardcoded the default budget, `--budget-capped <CPU:MEM>` additionally exposes the engine's deterministic `BudgetPlan::Capped` ceilings (e.g. `--budget-capped 1:1`), the purpose-built budget-exhaustion path; without it the default campaign budget is unchanged. The campaign evidence records whether the rule was enabled: a run that used it carries `"resource_limit_is_finding": true`, while default-off runs omit the field entirely (byte-identical to pre-flag evidence; the budget plan was already recorded via `config.environment.budget`). Default output is byte-identical: no flag, no behavior change. **Breaking API change:** `FuzzRunOptions` gains the public fields `resource_limit_is_finding` and `budget_capped`, and `CampaignEvidence::from_result` gains a `resource_limit_is_finding: bool` parameter — external callers constructing `FuzzRunOptions` directly or calling `from_result` must be updated (struct-literal callers using `..Default::default()` are unaffected). (#366)
- **`sdkt package unpack` / `sdkt package verify-bundle` close the offline bundle round-trip.** `sdkt package pack` advertised an artifact that could be "unpacked on another machine and rebuilt without network", but reconstruction existed only as the `sdkt_core::package::unpack` library function no CLI path called. `sdkt package unpack <artifact> --dest <dir>` now reconstructs the packed tree (`.sdkt.toml`, `sdkt.lock`, `package.json`, cached git checkouts; `--dest` defaults to `./unpacked`), and `--verify` checks it against the bundle descriptor in the same command. `sdkt package verify-bundle <dir>` re-runs that check on an existing tree, with `--descriptor` to override the descriptor path. Verification reuses `verify_bundle_equivalence` and now also requires each bundled checkout to have no modified tracked files, because `HEAD^{tree}` alone ignores working-tree edits — a hand-edited cached `lib.rs` fails with a non-zero exit instead of verifying as equivalent. Both commands accept `--format json` (descriptor summary plus `verified`) and report explicit errors for a missing artifact, an unsupported extension, a corrupt tar/zstd stream, and a verification mismatch. (#242)
- **`sdkt tx status <HASH>` (#554).** Read-only lookup of a transaction by hash via the existing `get_transaction_status` (`getTransaction`): prints `Status: <SUCCESS|FAILED|PENDING|NOT_FOUND>`, the hash, and the decoded result, with failure diagnostic events on `Failed` and ABI-aware decoding of the invoke return value from the transaction metadata (`--abi` / `--abi-contract`, mutually exclusive). `--wait` polls via `poll_transaction` (`--timeout` / `--interval` as in `tx submit`). Exit codes: 0 Success (and Pending without `--wait`), 1 Failed, 2 NotFound / usage error (including malformed hash, validated before any RPC call).
- **`sdkt diff --old-contract / --new-contract` (#524).** Diff two deployed contracts by reusing the `inspect_contract` → `get_wasm_bytecode` fetch composition and the existing `diff_wasm` path; mixed file/contract sides work, `--upgrade-safety` works with contract-ID sides, and the JSON output records each side's source (`{"kind": "contract"|"file", ...}`) only when at least one side is a contract ID. Conflicting `--old-contract`/`--old-wasm` (and `--new-*`) flags and a missing network are usage errors; an unknown contract ID fails with a clear "contract not found" error, not a panic.
- **Post-deploy on-chain WASM hash verification (#89).** After a successful `sdkt deploy` (single-contract and project deploy), the on-chain WASM hash is verified against the artifact bytes already in memory (no second file read) and reported in pretty (`Verified: on-chain WASM hash matches local artifact ✓`) and JSON (`verification` object per contract). A verification failure is a loud warning, never a deploy failure (the deployment already settled): exit code 3 signals "deployed but not verified" to CI. `--no-verify` skips verification entirely.
- **Storage snapshot capture context and skew-normalised diffing (`sdkt storage storage-diff`).** Storage snapshots (`StorageReport` from `sdkt storage analyze --format json` and `StorageSnapshot`) now record capture context (`latest_ledger: Option<u32>` and `network: Option<String>`). Fields are populated directly from the RPC response and resolved CLI network. Legacy snapshots without capture context parse cleanly with `"capture_context": "unknown"`. Diffs between snapshots from different recorded networks are refused with an actionable error naming both networks. When both snapshots record a ledger, TTL comparisons are normalized against elapsed ledger progression (`ledger_delta = new_ledger - old_ledger`), preventing natural time skew from falsely classifying healthy entries as `expiring_soon`. Both pretty and JSON diff outputs surface capture context, ledger delta, and normalized old TTL (#382).
- **Contract metadata (`contractmetav0`) in the Web Playground inspector.** The playground now renders `metadata.contract_meta` in a dedicated **Contract Metadata** section beside the existing Metadata section — the same `key = value` entries the CLI prints as `Contract Metadata (n):` (`rsver`, `rssdkver`, `cliver`, …), in section order with duplicate and unknown keys preserved. A module without the section renders an explicit `none` empty state instead of a blank section. Render-only: the data already arrives in `data.metadata`, so no JS parsing, worker message, or Rust change is added. (#357)
- **`--format json` for `sdkt identity generate` / `list` / `show`.** The three read-only identity commands now accept `--format pretty|json` following the existing `parse_format_str` convention, so scripts and CI can consume structured public identity metadata without parsing prose. The JSON payload carries public fields only — `generate` and `show` emit the serialized `Identity` (`name`, `public_key`), and `list` emits an array of `{name, public_key, default}` sorted by name, printing `[]` when the store is empty. `Identity` holds no secret material, so the serde path cannot leak a key. Pretty output is unchanged, including the `No identities found.` empty-list message. The `identity.list` and `identity.generate` capability-registry entries gain `--format` and `formats: PRETTY_JSON` to match, clearing the registry↔CLI drift the parity test guards against. (#66)
- **Regression coverage for `stateChanges` sequence execution.** Added tests for chaining simulated state changes into later invocations and for persistent `ContractData` values: a baseline of `41` updated to `42` through `stateChanges` must be the value the host returns, and a controlled mutation that drops the chained state makes that test fail.
- **Playground deep links for bundled examples (#517).** Opening the Web Playground with `?example=us_old` or `?example=us_new` now loads and inspects that bundled example without a click; a missing or unknown value loads nothing and shows no error. Clicking an example button updates the address bar via `history.replaceState` so the current inspection is linkable, and uploading a file, loading one from a URL, or pressing reset clears the parameter so a shared URL never claims to show a file it does not. Only the bundled-example key ever enters the URL — never contract bytes, user-file hashes, or inspection payloads — and no new dependency or network request is added. Covered by `website/playground/tests/deep-link.test.mjs` (stubbed DOM/`location`/`history`, no network).

### Changed
- **The GitHub Action's audit gate uses `sdkt audit --fail-on` instead of jq.** The `Run sdkt audit` step now invokes `sdkt audit <target> --format json --fail-on "$severity-threshold"` and branches on the exit code, so the CLI is the single source of truth for the threshold and the Action no longer reimplements it in shell. The JSON report is still printed unchanged before a failing exit. An unknown `severity-threshold` is now the CLI's usage error (exit 2) rather than a shell `::error` exit 1; the step still fails, with the CLI's message plus an annotation. `jq` provisioning is retained only because the upgrade-safety and release-assurance steps still parse JSON. `sdkt-action-ci.yml` gains positive (critical finding fails), negative (clean audit passes), and invalid-level gate assertions backed by two committed `.rs` fixtures.
- **Protocol-29 network captures no longer build `NetworkFaithful` budgets.** The pinned host is protocol 30 with 95 cost types; a protocol-29 capture carries only 86 cost entries, so its coverage is `INCOMPLETE` and `Environment::make_budget` refuses it instead of silently charging the 9 missing (ML-DSA) types zero. The refusal error now names the shortfall explicitly (covered vs required cost types) and tells the caller to re-capture on protocol 30. This is a deliberate breaking change of the protocol-30 migration, not a regression: there is no backward-compatibility path for older captures.

### Fixed
- **Skipped plugins are fully accounted for in `sdkt audit` reports (#385).** A plugin that fails to load already warned and skipped instead of aborting the audit, but only loader failures reached the report: an ABI-mismatch, unsupported-format, missing-artifact, or missing-build-feature skip printed a stderr warning and then vanished, so an ABI-mismatch-only run showed no `Rules loaded`/`Plugins skipped` lines and `--format json` carried no loaded/skipped signal at all. Every skip path during plugin selection and loading now records the plugin id and reason once; pretty output (including `--baseline`) prints the loaded and skipped counts with reasons, and JSON adds a `plugins` object (`loaded` count, `skipped` list of `{id, error}`) whenever a plugin was loaded or skipped — zero-plugin output is unchanged in both formats. Selecting the same artifact twice now loads it once with a duplicate warning instead of reporting it as two plugins. `AbiMismatch` warn-and-continue and the findings-driven exit code are unchanged.
- **SARIF results carry the flagged function's start line (#504).** `sdkt audit --format sarif` previously pointed each result at the whole file (`artifactLocation.uri` only), so GitHub Code Scanning could not annotate the flagged function. The scanner now records each function's start line from its `syn` signature span (`FnScan::start_line`), built-in rules thread it into the new optional `Finding::line`, and the SARIF serializer emits `physicalLocation.region.startLine` when a line is known (single-file and multi-file paths). Findings without a line — plugin findings, synthetic IO/parse findings — serialize exactly as before (no `region` key, `unknown.rs` fallback unchanged), and the JSON report gains `line` only when present, so existing JSON fixtures still parse. Enables `proc-macro2`'s `span-locations` feature in `sdkt-audit` (without it every span reports line 1).
- **Website terminal blocks are verbatim real output (#341).** `website/index.html` and `website/examples.html` no longer paraphrase CLI output: the fuzz campaign blocks show the full `Campaign summary:`/`FINDING`/`artifact`/`evidence:` lines (including `replayed=0`), the replay blocks show the real `artifact_hash`/`observation_hash`/`canonical` values from a local run against `us_new.wasm` (replacing a fabricated `canonical=819a2af1…37541`), the audit block shows the full report including `Severity: 1 critical, 0 warning, 0 info (1 total)`, and the diff block includes its `Upgrade Safety` header. The one block that still omits lines (wasm inspect) is visibly marked "abbreviated output" and its shown lines are verbatim, including the full SHA-256. The index hero campaign now passes `--artifact-dir ./artifacts`, matching the replay path shown below it. No CLI output format changed.
- **Release-assurance audit findings carry their source file (#501).** `run_release_security` cloned rule findings from `audit_source_with` into the aggregate report without stamping `Finding.file`, so the release-evidence JSON could not attribute a finding to the audited file it came from (only the synthetic `AUDIT-IO`/`AUDIT-PARSE` findings carried a path). Each rule finding now gets `file` set to its audited source path, mirroring `sdkt audit` directory mode. Reporting only: pretty output, release status computation, and exit codes are unchanged.
- **`sdkt package pack` descriptor now records the artifact path (#320).** `pack` serialized `package.json` before assigning `bundle.out_path`, so every shipped descriptor recorded `"out_path": ""` while the CLI printed the real artifact path. The final artifact path is now resolved before the descriptor is written, so the descriptor inside both `dir` and `tar.zst` bundles records the same `out_path` the CLI prints. No other descriptor field, the bundle layout, or the CLI output changes.
- **`getFeeStats` sample size is surfaced (#302).** `FeeDistribution` now deserializes `transactionCount` (string, number also accepted) and `ledgerCount` (number, numeric string also accepted) as optional fields, so a payload omitting them still decodes and the estimator's samples/arithmetic are unchanged. `estimate_dynamic_fee_with_stats` returns the stats alongside the estimate from the same single RPC request, and `sdkt fee estimate --rpc` prints the sample size for both distributions (pretty `Sample size (...)` lines; JSON `sampleSize` object).
- **`sdkt package fetch` no longer silently overwrites a corrupt `sdkt.lock` (#316).** The fetch path read the existing lock with an empty-default fallback, so a present-but-unparseable lock was replaced by a fresh one holding only the resolved dependencies — `contracts` and `deploy_order` were wiped with exit 0 and no warning. Fetch now parses an existing lock up front and refuses (exit 1, error naming `sdkt.lock`, file left byte-identical) when it cannot be parsed; a parseable lock keeps its contract entries and deploy order, and only a genuinely absent lock starts empty. Successful fetch output is unchanged.
- **`sdkt package fetch --format json` prints JSON when there is nothing to fetch (#318).** The no-dependencies path previously printed nothing to stdout in JSON mode (pretty mode printed `No dependencies to fetch.`), so a pipeline could not distinguish "no dependencies" from a broken invocation. It now prints the same shape as the non-empty success path with an empty list, `{"fetched": []}`, and still exits 0. Non-empty fetch output and the pretty sentence are unchanged.
- **`sdkt generate client` no longer emits duplicate type names for colliding function names (#325).** Functions that differ only in separator count or case (e.g. `do_a` and `do__a`, both `DoACall`) produced a client that failed to compile with E0428. The first function in spec order keeps the plain `*Call`/`*Output` names; each later colliding function gets a deterministic `H<hash>` suffix (FNV-1a of its real function name) before `Call`/`Output`. `NAME` and `args()` still carry the real function name, and output for contracts without collisions is byte-identical.
- **Playground Contract Specification now renders event parameters and custom-type member types (#505).** Events show their prefix topics, each parameter's name, type, and topic/data location, and the data format; custom-type members render as `name: type`. Rendering-only; the worker payload is unchanged.
- **`sdkt network check` now exits non-zero on passphrase mismatch (#264 follow-up).** A profile whose endpoint reports a different network passphrase is pointed at the wrong network — the most dangerous failure mode for a signing tool. `network check` already printed a warning in pretty output but reported the profile as `healthy` with exit 0 in both modes, so a CI consumer reading only JSON had no machine-readable signal to detect the misconfiguration. The JSON output now includes a derived `passphrase_mismatch: bool` field (true when the endpoint-reported passphrase differs from the configured one; false when they match or when `getNetwork` is unavailable), `is_healthy()` gates on `!passphrase_mismatch`, and a mismatched profile exits 1 with a "reachable but has a passphrase mismatch" headline in pretty output. The `network.check` capability-registry entry is promoted from `ExitSemantics::STANDARD` to `VERDICT_GATED`, consistent with `network diagnose` identity-mismatch behavior. A correct profile keeps exit code 0 while gaining the `"passphrase_mismatch": false` field in JSON output; an endpoint that does not implement `getNetwork` exits 0 only when the other health checks pass.
- **Storage diff rejects duplicate ledger keys within a snapshot.** Previously, `diff_snapshots` collected each snapshot's entries into a `HashMap`, silently dropping repeated ledger keys and reporting a single entry with exit code 0. `StorageSnapshot::from_report` and `diff_snapshots` now detect duplicate ledger keys and return `StorageError::DuplicateKey`, which surfaces as a CLI error naming the snapshot file (`--old` / `--new`) and the duplicated key when running `sdkt storage diff`. Normal snapshots without duplicate keys produce unchanged output.
- **BREAKING: `Finding.case` no longer disagrees with `Finding.observation` for sequence findings (#307).** For a multi-step fuzz finding, `Finding.case` recorded only the first step while `observation` was the final step's observation, so the finding's two fields described different steps of the same execution — and `Minimization::not_attempted` computed unminimized complexity from that one step. `Finding` now carries the full executed step sequence (`steps`, mirroring the artifact's `sequence`; `case.call` is `steps[0]`, enforced at construction), and `not_attempted(&[FunctionCall])` reports complexity over the whole sequence, so an unminimized multi-step finding records its real sequence complexity. `Finding` itself is not hashed (the canonical artifact hash is unchanged and the artifact already stored the full sequence), so artifact bytes and hashes are unchanged; single-step findings are byte-identical (one step, one-step complexity). Adds `sequence_complexity` to the `sdkt-fuzz` public exports. **Breaking API change:** `Finding::new` takes the executed step sequence (`steps: Vec<FunctionCall>`) as an additional parameter, `Minimization::not_attempted` changes signature from `not_attempted(&FuzzCase)` to `not_attempted(&[FunctionCall])`, `Finding` gains the public field `steps: Vec<FunctionCall>`, and `sequence_complexity` is newly exported from the crate root — external callers constructing `Finding` directly or calling `not_attempted` must be updated. (#307)
- **`sdkt lock verify` no longer reports a corrupt `sdkt.lock` as absent.** `verify_lock` / `verify_dependencies` folded every `read_lock` failure — including a TOML parse error — into the advisory "not present" case, so a present-but-corrupt lock printed `No sdkt.lock found`, listed dependencies as `MissingInLock` with detail `no sdkt.lock present`, and exited 0: a CI gate reading only the exit status could not tell a corrupt lock from a clean one, while `sdkt lock show` reported the corruption correctly. The verification path now distinguishes absent from present-but-unparseable and surfaces the parse failure as its own condition: pretty output prints `⚠ Corrupt sdkt.lock: failed to parse lock file sdkt.lock: ...` (the same wording `lock show` uses) and exits 1; JSON gains an additive `error` field at the top level and under `dependencies`. The genuinely-absent and consistent cases keep their message, shape and exit 0. (#317)
- **Audit scanner now scans functions inside `mod` blocks (#309).** `scan_all_functions` recursed only over top-level `fn` and `impl` items, so privileged entrypoints inside nested modules audited as clean (0 findings). Module contents are now scanned recursively with qualified locations (`inner::initialize`), and transfer-style names are matched unqualified so AUTH-004 applies inside modules and `impl` blocks exactly as at top level. No rule, severity, or finding message changed.
- **Bounded ledger-entry reads.** Single-request storage reads reject more than 200 keys locally with a typed error naming the limit and supplied count. Storage analysis and state-capture reads of more than 200 keys use sequential batches and return found entries in request order. Failed batches or a ledger change between batches fail the whole read instead of returning a partial or mixed-ledger snapshot. (#300)
- **Mutation planner consecutive duplicate steps resolved.** `plan_mutation` derived a fresh start offset per step by re-keying its PRNG with `step`, causing consecutive steps within a case to select the same `(arg_index, operator)` pair in 51.5% of bool cases and 22.0% of u64 cases. It now keys only from `(seed, case_id)` and cycles deterministically via `(start + step) % candidates.len()`, guaranteeing distinct consecutive steps whenever multiple operators exist, traversing every candidate across `candidates.len()` steps, and documenting single-candidate repetition. (#373)
- **Stale hardcoded Mainnet RPC default removed.** `sdkt network diagnose --network mainnet` (and every other `--network mainnet` path) silently targeted `https://soroban-rpc.stellar.org`, a domain that does not exist in DNS — SDF operates public JSON-RPC for testnet and futurenet only, so every mainnet attempt failed with a transport error. Explicit `--network mainnet` now fails with an actionable error pointing at `--rpc-url` / `--network-passphrase` / `sdkt network add` and the official RPC providers page, instead of targeting a non-existent endpoint. Mainnet remains fully usable with an explicit provider URL (verified end-to-end: `network diagnose` exit 0 and `deployment-verify` MATCH against a real mainnet contract). Testnet and futurenet defaults are unchanged. This fix is **not** in the tagged `v2.7.0` source or the `v2.7.0` GitHub Release binaries; it **is** in the `v2.7.0` crates.io packages (published after the fix). GitHub Release binaries should be rebuilt from a tag that includes this commit.
- **JSON-RPC error codes are preserved.** A node's JSON-RPC error object now surfaces as `RpcError::JsonRpc { code, message, data }` instead of a message-only `RpcError::Rpc`, so callers can tell invalid params (`-32602`) from invalid request (`-32600`) or internal errors without parsing text. `RpcError::code()` / `RpcError::data()` expose them; the displayed text keeps the node's message and appends the code, e.g. `RPC error: unexpected hash length (2) (code -32602)`. An error object without a `code` still decodes as `RpcError::Rpc` with its message, as before. (#301)

## [v2.7.0] - 2026-10-05

### Added
- **Deployment verification (`sdkt deployment-verify`).** A read-only command that answers "is the deployed contract the artifact I built?" with a deterministic verdict: `MATCH`, `DRIFT`, `UNKNOWN`, `NOT_FOUND`. The local WASM is hashed offline first (fail-fast, before any network call); the deployed side is obtained by probing the raw contract-instance ledger entry (`getLedgerEntries`) — the contract's inline `Wasm` executable hash, or a CAP-85 `external_ref` resolved through the same read-only owner lookup `inspect` uses. A `stellar_asset` contract has no WASM artifact at all, and an unreadable code entry has no authoritative hash: both are reported `UNKNOWN` with a reason, never a guessed match, because a reachable RPC is not a verified deployment. Explicit `--contract` and an explicit network target (`--network` or `--rpc-url` / `--network-profile`) are required; no bytecode download, no ABI fetch, no envelope, no signing, no submission. `--format json` emits a versioned machine-readable report (`schema_version: 1`, contract/network/rpc_url, both hashes, deployed executable kind, verdict, reason) shaped to become a section input for a future release-assurance revision. Exit codes are verdict-gated: `0` only for `MATCH`; `DRIFT`, `UNKNOWN`, and `NOT_FOUND` exit `1` while still printing the report; genuine input/transport errors exit `1` with no report. Registered as read-only capability `deployment.verify`; the new `sdkt-rpc::probe_deployed_executable` primitive is the one addition to the RPC layer.
- **Network-aware diagnostics (`sdkt network diagnose`).** Read-only diagnosis of the target a release verification will trust: network identity (endpoint-reported passphrase vs the configured one — match / mismatch / unknown), protocol agreement across `getNetwork`, `getLatestLedger`, and the network's Horizon server info (consistent / inconsistent / unknown), environment (canonical network, latest ledger, the local `sdkt` version), Horizon availability with `horizon_version` / `core_version`, and the ledger **resource limits Horizon actually observed** (`base_fee_in_stroops`, `base_reserve_in_stroops`, `max_tx_set_size`, `protocol_version`). Limits are never hardcoded: when Horizon does not answer, `resource_limits` is `{status: "unavailable", reason}` with no values. Works against testnet, mainnet, and futurenet as explicit read-only targets; accepts the same network-resolution flags as every network-aware command (`--network`, or `--rpc-url` / `--network-passphrase` / `--network-profile`). Probes are `getHealth` / `getNetwork` / `getLatestLedger` plus two Horizon GETs — nothing signs, submits, or mutates. `--format json` emits a versioned report (`schema_version: 1`); exit `0` only when status is `ok`, `1` for `degraded` (identity mismatch, protocol inconsistency, unhealthy node) and `unreachable`, always with the report. Registered as read-only capability `network.diagnose`.
- **`getNetwork` accepts responses without `latestLedger`.** The SDF endpoints (testnet, futurenet, mainnet) answer `getNetwork` with only `passphrase` / `protocolVersion` / `friendbotUrl`; the field was declared required, so decoding failed on every real endpoint and callers treating the probe as best-effort silently swallowed it (e.g. `network check` always reported `network_info_error`). `NetworkInfo.latest_ledger` is now `Option<u32>`, populated when the endpoint reports it.
- **Audit ABI correlation (`sdkt audit --abi` / `--abi-contract`).** `sdkt audit` accepts a contract WASM (`--abi <WASM>`) or a deployed contract ID (`--abi-contract <ID>`, fetched read-only via RPC) and runs findings against the parsed `ContractSpec`, correlating rule output with the real interface (e.g. distinguishing the `initialize` constructor from exported functions). `--abi` and `--abi-contract` are mutually exclusive. JSON output gains `spec_correlated: true/false`, and pretty output prints a "Spec-correlated analysis: enabled" line when a spec is supplied. Without either flag, behavior is unchanged (#164).
- **Playground offline upgrade-safety comparison.** The Web Playground can now compare two contract WASM binaries entirely in the browser and render the same breaking/non-breaking `UpgradeVerdict` the CLI produces (`diff_wasm_result` in `sdkt-playground`, backed by `sdkt_wasm::diff_wasm` + `UpgradeVerdict::from_diff`). No network, no server: bytes never leave the page. Committed `sdkt_playground.js` / `sdkt_playground_bg.wasm` artifacts regenerated with the pinned toolchain (#207).
- **Timepoint and duration typed values.** `sdkt encode` and typed arguments accept Soroban `timepoint` and `duration` values, preserving their distinct XDR variants through encoding, decoding, and ABI-aware result display (#250).
- **Opt-in WASM size policy (`sdkt diff` / `sdkt release-assurance`).** Size growth is now reported on every `sdkt diff` (`size_delta_bytes` signed, `size_delta_pct` one decimal; `null` when the old artifact is zero bytes, so a relative change is never invented against an empty baseline), and both commands accept `--max-size-bytes <N>` and `--max-growth-pct <N>` to turn that measurement into an enforced policy. Thresholds are operator-supplied: no Stellar network limit is hardcoded, and passing a threshold does not assert network-limit compliance. Boundaries are inclusive (a size exactly at the limit, or growth exactly at the cap, passes); shrinking never violates a growth cap; `release-assurance` refuses a growth check without `--previous-wasm` instead of silently skipping it. `diff` exits non-zero with the violation on stderr; `release-assurance` marks the artifact section `FAIL`, so the aggregate `release_status` becomes `FAIL` and the process exits 1. Size policy is kept independent of ABI compatibility — it is rejected in combination with `diff --upgrade-safety`, and it never alters an upgrade-safety verdict. Default behavior with no flags is unchanged. Adds `size_delta_bytes` / `size_delta_pct` to `sdkt-wasm`.
- **Contract metadata (`contractmetav0`) in WASM inspection.** `sdkt wasm inspect <file.wasm>` decodes the `contractmetav0` custom section and prints a `Contract Metadata` block of `key = value` entries (for example `rsver`, `rssdkver`, `cliver`) in section order, with duplicate keys preserved; a WASM without the section prints `(none)`. `--format json` gains the additive `metadata.contract_meta` array of `{key, value}` objects — an empty array when the section is absent — with all existing `metadata` keys unchanged. A malformed payload is surfaced as a classified error rather than a panic. #171.
- **WASM size policy in the GitHub Action.** The composite Action accepts optional `max-size-bytes` and `max-growth-pct` inputs and forwards them to `sdkt release-assurance` only when non-empty, so the existing CLI policy is reachable from CI. Thresholds remain operator-supplied and the CLI's inclusive boundary semantics are unchanged.
- **`sdkt build --format json`.** The build command now emits a machine-readable document: `{"success": true, "artifacts": [{"alias", "path", "wasm_artifact"}]}` on success, or `{"success": false, "error": "..."}` with a non-zero exit on failure. The advisory `sdkt.lock` report moves to stderr so stdout carries the JSON alone; the default pretty output is unchanged.
- **`sdkt-agent` — read-only natural-language front end (prototype).** A deterministic, rule-based planner maps a plain-English request onto a capability from `sdkt_core::registry` (no model, no `--help` scraping), validates it, and executes it through a small executor that keeps stdout, stderr and the exit code separate. Anything the registry marks mutating or confirmation-required is refused before a command line is built, a mainnet target is refused rather than guessed, and an ambiguous or under-specified request returns `needs_clarification` instead of running a guess. Results are a versioned JSON document (`status`, `capability_id`, `argv`, `exit_code`, `stdout_json`, `evidence`, `explanation`) or a short human summary. A non-zero `sdkt` exit is always reported as `failed`, even when the report itself is valid JSON.
- **Agent capability registry (`sdkt_core::registry`).** A versioned, machine-readable table of the CLI's existing capabilities (arguments, formats, exit semantics, network requirement, safety class, evidence level), exportable as a JSON manifest so an orchestrator can plan calls without scraping `--help`. Mutating capabilities carry `requires_confirmation`; a parity test asserts the registry matches the real binary's `--format` support.

### Fixed
- **`sdkt health` exits non-zero on a `critical` verdict.** A mismatched deployed WASM (or any other critical posture) previously printed `health: critical` and still exited 0, so a CI gate or agent reading only the exit code could pass a release it should have blocked. The verdict now gates the exit code, matching `release-assurance`'s `health_status()` mapping. `at_risk` keeps its existing non-blocking meaning.
- **Release-assurance errors propagate through the GitHub Action.** The Action's release-assurance step gated only on `.release_status == "FAIL"`, so a CLI failure that produced no JSON report (invalid input, unreadable artifact, RPC failure) left the status empty and exited 0 — a misconfigured check could pass CI while never running. The step now also fails on any non-zero CLI exit code, preserving the code; the existing `FAIL` verdict path and its message are unchanged. Adds Action CI coverage for the CLI-error case.

### Behavior Changes
Two correctness fixes above change what CI observes. Neither is a regression; both are intended. Plan for them when upgrading.

- **`sdkt health` now exits non-zero on a `critical` verdict.** Previously a `critical` posture (for example the deployed WASM not matching the supplied `--wasm`) printed `health: critical` and still exited 0. Pipelines that were green *only because* they gate on the `health` exit code can therefore start failing after this upgrade — the failures are the verdicts those pipelines should always have caught. `at_risk` keeps its existing non-blocking meaning (exit 0); only `critical` gates.
- **The GitHub Action now propagates CLI errors for `release-assurance`.** Previously a misconfigured check (bad `wasm` path, unreadable artifact, RPC failure) could produce no JSON report, gate on an empty `release_status`, and pass CI while never actually running. Such cases now fail the step with the CLI's own exit code. Workflows with configuration or input errors that previously passed silently may start failing after this upgrade — that is the fix working; correct the configuration rather than expecting the old silence. Verdict semantics are unchanged: `PASS`/`REVIEW` still exit 0 (REVIEW non-blocking), `FAIL` still exits 1.

## [v2.6.0] - 2026-10-02

### Added
- **Read-only release assurance (`sdkt release-assurance`).** Aggregates five checks on one candidate artifact into a single release verdict: WASM artifact metadata (hash/size/spec), static security audit (same engine and paths as `sdkt audit`), upgrade-safety diff against `--previous-wasm` or a live `--contract`, deployed verification (on-chain hash vs local file), and contract health. Every section reports `PASS`/`REVIEW`/`FAIL`/`SKIPPED`/`ERROR` with a machine-readable detail, then aggregates deterministically: any `FAIL`/`ERROR` makes `release_status` `FAIL` (exit 1), any `REVIEW`/`SKIPPED` without a hard failure yields `REVIEW` (exit 0), otherwise `PASS`. `--format json` emits the full structured report (`artifact`, `security`, `upgrade_safety`, `verification`, `health`, `release_status`, `reasons`). On-chain sections are skipped entirely when `--contract` is omitted, and skips are never flattened into `PASS`. The command never signs, submits, extends TTL, or mutates state. Rule suppression via repeatable `--disable <RULE_ID>`.
- **Filter events by name (`sdkt events --topic <SYMBOL>`).** `sdkt events` accepts `--topic <SYMBOL>` to return only events whose first topic (the event name symbol) matches. The symbol is encoded as a base64 XDR `ScVal::Symbol` and sent as the `getEvents` topic matcher (`[[<symbol>, "**"]]`), so filtering happens server-side and the response limit is spent only on matching events. Symbols are validated (1..=32 chars of `[a-zA-Z0-9_]`) before any RPC call. With `--abi`/`--abi-contract`, a symbol that is not the wire topic of a declared event prints a warning on stderr and the query still runs: passing an event's ABI name (`Transfer`) when its wire topic is the prefix topic (`transfer`) suggests the prefix, and a case-only mismatch gets a correction hint. Without `--topic` the request and output are unchanged. Adds `EventFilter.topics`, the `EventFilter::contract` / `with_topics` constructors (`EventFilter` is now `#[non_exhaustive]`), `get_contract_events_filtered` and `first_topic_filter` to `sdkt-rpc`, and `symbol_scval` / `symbol_topic_base64` to `sdkt-xdr`.
- **Human-readable envelope viewer (`sdkt tx decode`).** `sdkt tx decode <xdr|file>` shows what an envelope does before it is signed or submitted: source, sequence, fee, memo, each operation (contract, function and arguments rendered in the `type:value` form `tx build --arg` accepts), the Soroban footprint and resources, and the attached signatures, naming the signer when its hint matches an account in the envelope. Fee-bump envelopes show the inner transaction plus the outer fee source and fee, kept as `i64` so it is never truncated. `--format json` emits a stable structured breakdown rather than raw XDR serde. Runs fully offline, and rejects invalid base64 and trailing bytes after the envelope, matching `tx validate`. Adds `decode_envelope` / `EnvelopeView` to `sdkt-xdr` (#77).
- **TTL extension plan from snapshot diff (`sdkt storage storage-diff --extend-plan`).** `sdkt storage storage-diff` compares two `StorageReport` JSON snapshots (output of `sdkt storage analyze --format json`) and now accepts `--extend-plan` to derive a non-mutating remediation plan from the diff. The plan lists the contract, the ledger keys covering removed (expired) and expiring-soon entries, a suggested `--ledgers` value, and a ready-to-run `sdkt storage extend` invocation. A diff with nothing to remediate reports an empty plan and exits 0. Available in both pretty and `--format json` output with stable field names. No transaction is built, signed, or submitted (#231).
- **Hash-only deployment submits the create transaction.** `sdkt deploy --wasm-hash` now uses the complete simulate, sign, submit, and poll flow after an earlier upload, and rejects prediction-only flags that cannot be resolved without the local WASM bytes (#70).
- **Composite values in `sdkt encode`.** `sdkt encode json:<JSON>` encodes one JSON value, including nested arrays and objects, as a single base64 XDR `ScVal` using the existing JSON to ScVal converter: arrays become `Vec`, objects become `Map` with `String` keys, `null` becomes `Void`, and integers use the smallest fitting `u32`/`u64`/`i32`/`i64`. `json:[1,2,3]` is one `Vec`, not three values. Invalid JSON fails with a message naming the input. The eleven `TYPE:VALUE` forms are unchanged (#235).
- **Install plugins from `.sdktplugin` bundles.** `sdkt plugin install <bundle>.sdktplugin` verifies the bundle's digests (and its Ed25519 signature, if present) before anything is written to the plugin store, then installs it. The bundle extension is matched case-insensitively, and `--id`, `--force`, and `--format` behave as they do for artifact installs. Output reports whether the bundle was signed (`signature: VERIFIED`/`UNSIGNED` in pretty output, a `signed` field in JSON), and unsigned bundles print a "NOT signed" note on stderr. `--public-key <file>` requires the bundle to be signed by that key: a mismatched key or an unsigned bundle is refused. Adds `install_bundle_with_key` to `sdkt-audit`. Non-bundle installs are unchanged (#213).
- **Explicit key classification in `sdkt storage analyze`.** `sdkt storage analyze` accepts repeatable explicit keys (`--key-xdr`/`--key`, `--map-key`, `--key-arg`, `--durability`) matching `storage read`. Each key is validated offline before RPC dispatch, fetched via `getLedgerEntries`, classified (`Instance`, `Persistent`, `Temporary`), and summarized with TTL rows alongside the contract instance singleton. Invocations without keys remain backward-compatible and output only the instance singleton (#217).
- **Offline contract storage estimation via `sdkt storage estimate`.** Added `sdkt storage estimate` to compute an offline baseline storage extension cost estimate for a contract WASM from its parsed `ContractSpec` ABI. Breaks down costs across Instance (1 guaranteed singleton entry), Persistent (runtime state cannot be determined from ABI alone, excluded from baseline), and Temporary (ephemeral) classes, with costs reported in both stroops and XLM using `calculate_extension_cost` (100 stroops/ledger/entry). Supports configurable ledger horizon (`--ledgers <N>`, defaulting to 17,280 ledgers), `--format json` with stable schema, and honest derivation metadata documenting the offline approximation ceiling (#214).
- **`sdkt storage restore`.** Recovers archived contract storage. It simulates the invocation that failed (`--envelope`), adopts the `restorePreamble` footprint and minimum resource fee, and signs and submits a `RestoreFootprint` transaction, reporting the tx hash, status, and number of restored keys in pretty and JSON output. `--dry-run` shows the keys and fee without submitting. A simulation with no preamble, or with an empty or malformed preamble footprint, fails with a clear error instead of submitting. Adds `build_restore_footprint_tx` / `RestoreFootprintParams` to `sdkt-xdr` and `restore_footprint` / `restore_params_from_simulation` to `sdkt-rpc`.
- **Build-only contract invocation via `sdkt invoke --build-only`.** `invoke` prepares and signs the transaction envelope (sequence fetch → simulate → adopt footprint/fee → sign) and prints it instead of submitting, so the exact bytes that would be sent can be inspected, or piped to `sdkt tx validate` / `sdkt tx submit`, without touching the network from the invoke path. `--format json` emits `envelopeXdr`, `fee`, `sequence`, and `submitted: false`. The mainnet safety guard still runs first (#73).
- **End-to-end plugin self-check via `sdkt plugin doctor`.** Added `sdkt plugin doctor` subcommand to perform structured diagnostic self-checks on installed plugins, directories, or `.sdktplugin` bundles across metadata, artifact presence, integrity, host compatibility (ABI), loader availability, and dry-run self-check execution. Halts on first failure, returns 0 for healthy or 1..=6 for the failed stage, supports `--format json`, and includes `--all` to diagnose all installed plugins (#173).
- **128-bit integer and byte encoding.** `sdkt encode` accepts decimal `u128`/`i128` and hexadecimal `bytes`, matching the runtime typed-argument parser on valid inputs. Invalid or out-of-range values fail with type/value diagnostics, and malformed Unicode byte input is rejected without panicking (#102).
- **Discovery of audit rules via `sdkt audit --list-rules`.** Added `--list-rules` flag to `sdkt audit` to discover all registered built-in rules with their ID, severity, and concise description without requiring a source file path. Supports `--format json` emitting a structured JSON array of rule metadata (`id`, `severity`, `description`), with deterministic registry ordering and immunity to `--disable` filters (#182).
- **Automatic execution of installed plugins during `sdkt audit`.** Installed plugins in the local plugin store run automatically during `sdkt audit` without requiring `--rules <id>`. `--rules` remains available for explicit rule selection and ad-hoc artifacts, and `--no-plugins` allows skipping installed plugins. Incompatible plugin ABIs emit a warning and are skipped without aborting the audit, and audits with plugins loaded display a rules summary line (#80).
- **Constructor argument support in `sdkt deploy`.** Added repeated `--arg <type:value>` flag to `sdkt deploy` accepting typed arguments (`u32`, `i32`, `u64`, `i64`, `u128`, `i128`, `bool`, `string`, `symbol`, `bytes`, `address`, or pre-encoded base64 ScVal). When constructor arguments are present, deployment uses Soroban's `HostFunction::CreateContractV2(CreateContractArgsV2)` for creation-time constructor execution. Zero-argument deployments preserve the existing `CreateContract` V1 path. Added `build_create_contract_v2_tx`, `build_create_contract_v2_tx_with_data`, and `build_create_contract_v2_tx_with_data_and_auth` builders to `sdkt-xdr` and updated auth entry parsing to handle `SorobanAuthorizedFunction::CreateContractV2HostFn` (#58).
- **Configurable event query ranges.** `sdkt events` accepts `--start-ledger <N>` and `--end-ledger <N>` flags to query specific ledger ranges. Ranges default to the prior 1000-ledger window if omitted, single bounds query from/to latest or relative windows, and inverted ranges (`start > end`) are rejected before RPC dispatch (#57).
- **Network-aware fee estimation for `sdkt tx build`.** `tx build` hard-coded a 100-stroop inclusion fee and never consulted the network, and emitted the envelope with no Soroban footprint at all, so the documented `tx build` → `tx sign` → `tx submit` workflow produced transactions the network rejects. Whenever the build already has a network to talk to — the operator named one (`--network-profile` / `--rpc-url` on `tx`), or the sequence is being auto-fetched — `build` now simulates the invocation and adopts the reported `minResourceFee` and footprint, mirroring `invoke`. A build that pins `--sequence` and names no network stays fully offline and unchanged, but now warns that the fee is inclusion-only. An explicit `--fee` still takes precedence and costs no network round trip. The simulate-and-adopt step is shared with `invoke` via the new `sdkt_rpc::simulate_invoke` (#76).
- **`sdkt plugin init`.** Scaffold a new audit rule project (standalone crate, derived rule id, native/WASM ABI files, `plugin.toml`, README, and unit tests) derived from `crates/sdkt-audit-example-rule`, so a plugin author goes straight to `cargo build --release --features plugins` without hand-copying the reference implementation (#95).
- **JSON output for plugin commands.** Every `sdkt plugin` subcommand (`list`, `show`, `install`, `remove`, `update`, `pack`, `verify-bundle`) accepts `--format json`. Stdout carries only the JSON document; the native-plugin warning and the unsigned-bundle note stay on stderr. (#54).
- **Actual fee and operation count in `sdkt tx inspect`.** Settled transactions now decode `resultXdr` and `envelopeXdr` to report the fee charged and number of operations in pretty and JSON output; pending/not-found or malformed XDR keeps those fields absent (#71).
- **Deployment fee breakdown in deploy output.** `sdkt deploy` exposes internal simulation fee calculations (`upload_fee`, `create_fee`, and `total_fee`) in `DeployResult` and displays them in both pretty and JSON output formats (#55).
- **Real Soroban contract deployment.** `sdkt` can deploy Wasm contracts to a live network (upload Wasm, create the contract instance, and report the resulting contract ID), replacing the previous placeholder/stub path.
- **Auto-generated deployment salt.** Deploy flows generate a salt when the operator does not supply one, so routine deployments no longer require a hand-crafted hex salt.
- **Contract TTL extension.** Operators can extend a contract instance’s TTL via the CLI/storage helpers.
- **Contract state read by LedgerKey.** Read on-chain contract state using a LedgerKey, for inspection and tooling workflows.
- **Friendbot funding.** Identity/account helpers can request Friendbot funding on supported test networks.
- **Read-only contract call.** `sdkt` can perform a read-only contract call against a live contract.
- **ABI-aware result decoding for contract call and simulation.** Call and transaction-simulation paths can decode results using contract ABI metadata when available.
- **Real account inspection.** Account inspection talks to the network and reports live account state instead of a stub.
- **State-changing contract invoke.** `sdkt invoke` submits state-changing contract invocations (with JSON output improvements noted under Fixed).
- **`sdkt doctor`.** New diagnostics command that checks local toolchain/environment readiness (CI- and Windows-safe checks).
- **Client generation and XDR encoding.** CLI support for generating clients and encoding XDR values, including `symbol:VALUE` as a Soroban `ScVal::Symbol` (values longer than 32 bytes fail with a clear error).
- **Local plugin ecosystem and signed plugin bundles.** Local plugin loading/ecosystem support, plus a signed, reproducible plugin bundle format with e2e/compatibility coverage.
- **On-chain inspection tooling.** Enriched on-chain contract inspection, upgrade-safety verification, live-contract ABI for events decode, and on-chain ABI for storage decode.
- **`tx simulate --abi-contract`.** Transaction simulation can now fetch a deployed contract's on-chain WASM and decode the primary result with its ABI, matching the existing `--abi-contract` support in `events`/`storage`. `--abi` and `--abi-contract` are mutually exclusive.
- **`call --abi-contract`.** Read-only calls can decode the result using the deployed contract's on-chain WASM (`inspect_contract` → `get_wasm_bytecode` → `parse_contract_spec`) instead of requiring a local artifact, matching `events`/`storage`/`tx simulate`. `--abi` and `--abi-contract` are mutually exclusive; local `--abi` and no-flag behavior are unchanged.
- **Windows x86_64 release binary.** Packaged Windows builds are available alongside existing platforms.
- **Website and Web Playground.** Public landing page and a browser-based contract inspector (Web Playground MVP).

### Fixed
- **JSON schema compatibility with `--abi`.** `sdkt storage check --format json --abi` now returns the full array of TTL entry objects in `entries` instead of a numeric count, preserving the existing TTL fields. `sdkt inspect --format json --abi` keeps `abi` as the existing on-chain ABI summary and exposes the supplied full ContractSpec as `abi_spec` instead. Consumers parsing the previous `--abi` JSON shape may need to update their parsing logic.
- **Typed `bytes:` arguments report the same error as `sdkt encode`.** `call`, `invoke`, `deploy`, `tx build` and `storage read --key-arg` said `invalid hex byte in: <value>` for every bad `bytes:` value, while `sdkt encode` explained what was wrong. Both now share one hex decoder, so a non-ASCII value such as `bytes:a€` fails with `invalid bytes value: a€ (expected ASCII hex)` and exit code 1 on every command, and odd-length or non-hex input gets the matching specific message (#210).
- **Missing `--envelope` files are reported as missing.** `tx validate`, `tx simulate` and `tx submit` treated a nonexistent path as inline base64 and failed later with a decode or RPC error. They now share `tx sign`'s input resolver and fail with `invalid file '<path>': no such file or directory` before decoding or contacting the network. The resolver no longer mistakes inline base64 containing `/` for a path (#108).
- **`sdkt init` projects pass `cargo test`.** The scaffold's floating `soroban-sdk = "21.0.0"` resolved `soroban-env-host` 21.2.1, whose open `ed25519-dalek = ">=2.0.0"` range now picks 3.0.0 and breaks the `testutils` build (`ChaCha20Rng: CryptoRng` not satisfied); no published 21.x release avoids it. Generated projects now pin `soroban-sdk = "=27.0.6"` (its `soroban-env-host` bounds the range to `^2`) and declare `rust-version = "1.91"`, which that SDK requires; they build a `lib` alongside the `cdylib` so `tests/basic.rs` can link the crate, and register the contract with `env.register`. A new test runs `cargo check` and `cargo test` on a full generated project (#111).
- `sdkt project deploy --salt` is no longer silently ignored. The value was discarded and every contract got a random salt, so the same project produced different contract IDs on each run. The salt now uses the same 40-hex-char format and validation as `sdkt deploy --salt` and is forwarded to each deployment. The `"deploy"` string default is gone: omitting `--salt` auto-generates one, as before.
- Updated public landing page content (`website/index.html`) to reflect shipped CLI capabilities, adding contract invocation (`invoke` / `call`), event exploration, storage read/extend, account inspection, and Friendbot funding, updating the workflow to feature `invoke` as the primary execution path, adding a real `invoke` terminal demo, and fixing/expanding documentation footer links (#82).
- `sdkt identity delete` now fails with a not-found error, and exits non-zero, when the identity does not exist, instead of reporting a removal that did not happen. `IdentityStore::remove` returns `StorageError::NotFound` in that case, matching `network remove` (#109).
- `storage extend --ledgers` is documented as the relative TTL it is. The getting-started guides and the `ExtendFootprintParams::extend_to` doc comment described it as an absolute ledger sequence, but the protocol's `ExtendFootprintTTLOp.extendTo` means "at least N ledgers from the last closed ledger". Behaviour is unchanged; a regression test now pins that `N` reaches the operation as given (#110).
- Generated client arguments use the `i64:` type tag for `i64` parameters (#105).
- `sdkt deploy` now reports the file path and read error when its WASM file cannot be read (#49).
- Deploy salt validation distinguishes invalid length from invalid hex, with clearer error messages (#51).
- `sdkt invoke --format json` includes `errorResultXdr` when an RPC submission fails, matching the existing pretty output. The field is `null` when the RPC response has no error result XDR.
- RPC/XDR compatibility restorations for live Soroban LedgerEntry handling, on-chain inspection paths, and contract-instance TTL queries.
- Windows debug stack overflow avoided by running async main on an 8MB-stack thread.
- AUTH-004 audit rule registration/behavior improvements (plus additional AUTH/MOVE unit coverage).

### Changed
- Public docs refreshed for deployment, contributor onboarding, security-model wording, Windows availability, GitBook navigation, and README positioning. Historical internal/planning docs were archived or removed where appropriate.

## [v2.5.0] - 2026-08-08

### Added
- **Release polish & SCF readiness. Containerized distribution via a
  maintained multi-stage `Dockerfile` (+ `.dockerignore`); a conservative
  mainnet-safety guard on mutating RPC commands (`tx submit`, `deploy`,
  `project deploy`) that refuses mainnet unless the operator explicitly selects
  the network; `docs/scf.md` positioning the project for SCF grant tracks;
  refreshed `RELEASE_READINESS.md`; and opt-in `--version` provenance behind the
  new `provenance` feature (default OFF, so builds stay reproducible).
- **Shell completions. New `sdkt completions <shell>` command generates
  completion scripts for `bash`, `zsh`, `fish`, `powershell`, and `elvish`
  (via `clap_complete`). Documented in README and `docs/cli.md`.
- **CLI integration tests. New `crates/sdkt-cli/tests/cli_integration.rs`
  covers `--help`, `--version`, `completions`, the full `network`
  add/list/show/remove lifecycle with `--format json`, invalid-argument handling,
  and offline commands. Tests are deterministic and hermetic (per-test
  `SDKT_NETWORK_DIR`).
- **Supply-chain audit. New `supply-chain` CI job runs `cargo audit`
  directly (no third-party action) on `ubuntu-latest` with `continue-on-error`,
  so dependency advisories, advisory-DB, or network issues never break the
  build. Portable across the existing Linux/macOS/Windows test matrix.
- **Runnable crate doc examples. Added `///` doc examples to
  `sdkt_storage::NetworkProfile` and `sdkt_wasm::parse_metadata` so docs.rs
  renders verified, executable examples.
- **Contract dependency graph resolution** `.sdkt.toml` now supports an
  explicit `depends_on` field per `[contracts.<alias>]` (legacy `deploy_after`
  remains accepted and is merged with it). A single topological sort
  (`resolve_deploy_order`) is the source of truth shared by `sdkt build`,
  `sdkt project deploy`, and `sdkt lock generate`, giving deterministic,
  identical ordering across all three. The resolver validates the graph and
  returns clear, human-readable errors for: unknown dependency, self-dependency,
  duplicate dependency (same dep declared more than once), circular dependency,
  and duplicate contract name (TOML parse error now surfaced via `sdkt` instead
  of silently defaulting to an empty config). New unit tests cover each invalid
  case plus deterministic ordering; new CLI integration tests assert `sdkt build`
  fails fast on invalid graphs.
- **Local package manifest foundation. Foundation for a future
  package registry with **no** network or remote-registry functionality.
  `.sdkt.toml` now accepts a `[package]` section (`name`, `version`,
  optional `description`) and a `[dependencies]` table of **local path-only**
  references (`path = "..."`). New `sdkt package validate` validates the
  manifest offline: required `name`/`version` (semver-shaped), local-path-only
  dependencies (non-path sources like `git` are rejected at parse time via
  `deny_unknown_fields`), no self-dependency, existing `path` directories, and
  an acyclic dependency graph. The dependency-graph cycle/duplicate/self checks
  reuse the same Kahn's topological-sort core as contract deploy-order
  resolution (`sdkt_core::package::topo_sort`). Fully backward compatible, no
  breaking CLI changes, no version bump/tag/publish, no external services. New
  unit tests cover every validation error; new CLI integration tests cover valid
  and invalid manifests end-to-end.
- **Git dependency sources. Package dependencies now support both
  local `path` and `git` sources, exactly one per `[dependencies.<name>`. Git
  deps take a `git` URL plus exactly one of `tag` / `branch` / `rev`. Validation
  rejects `path` + `git` together, multiple git references, missing/empty git
  URL, unsupported schemes (`https`/`http`/`git`/`ssh` or `git@host:org/repo`),
  empty references, duplicate names, and cycles — reusing the existing resolver
  and shared `topo_sort`. New `sdkt package fetch` materializes dependencies
  into a deterministic `.sdkt-cache` via the system `git` CLI (no registry, no
  auth helpers, never builds; `--force` updates existing checkouts). A
  `DependencyFetcher` trait abstracts acquisition so a future registry source
  plugs in without touching callers. `sdkt.lock` now records each dependency's
  source, git URL, requested reference, and resolved commit SHA (local path
  deps unchanged). `LocalDependency` is retained as a type alias of `Dependency`
  for backward compatibility. Fully backward compatible: no breaking CLI
  changes, no version bump/tag/publish, no external service beyond git fetch.
  New unit tests cover parser/validation/lock serialization and fetch using
  on-the-fly local git repos (no network); new CLI integration tests cover
  validate-accept, validate-reject, and offline fetch end-to-end.
- **Lock dependency resolution & reproducible verification**
  `sdkt.lock` dependency entries now record the full resolved state for
  reproducibility: `name`, `source` (`local`/`git`), `original_source` (the
  resolved path or git URL), `git_url`, the requested `resolved_reference`
  (`tag`/`branch`/`rev`), the `commit_sha` resolved at fetch time, the on-disk
  `cache_location`, and an `integrity` hash (`sha256:<hex>` of the cached git
  tree or the local directory tree, computed offline). `sdkt package fetch`
  writes these fields into `sdkt.lock` (updating it in place when one already
  exists, preserving contract artifacts). New `verify_dependencies` reports a
  structured [`DepVerifyReport`] instead of panicking: it confirms the lock
  matches the manifest (source + reference), local `path` deps still exist,
  and cached git checkouts resolve to the locked commit. `sdkt lock verify`
  now verifies package dependencies **in addition to** contract artifacts —
  printing `✓ package dependencies verified` when consistent, or listing
  every drift (missing-in-lock, source-changed, reference-changed,
  path-missing, cache-missing, commit-mismatch, integrity-mismatch,
  not-in-manifest). Fully offline and advisory (never blocks the build). No
  registry, no network, no new dependency-graph or validation code — it reuses
  the existing [`crate::package::validate_dependencies`] and the
  `GitFetcher`/`git_cache_key` infrastructure. New unit tests cover
  dependency lock round-trip (incl. new fields), consistent verification, path
  missing, source/reference drift, not-in-manifest, and git cache-mismatch;
  new CLI integration tests cover `lock verify` dependency reporting and
  `package fetch` writing reproducible lock entries.

- **Package update & synchronization. New `sdkt package update`
  closes the package loop (`validate → fetch → update → verify`). It resolves
  each git dependency's currently available commit via `git ls-remote`
  (offline for local URLs; contacts only the declared git remote when a
  network ref is required), then refreshes `tag`/`branch` deps to the latest
  commit, updates the cache, and rewrites `sdkt.lock` (`commit_sha`,
  `resolved_reference`, `cache_location`, `integrity`) — preserving contract
  artifacts, hashes, and deploy order. `rev` deps are reported `pinned` and
  never updated; local `path` deps are reported `unchanged`. Flags:
  `--check` (report-only, exits 0), `--dry-run` (preview, touches nothing),
  `--format pretty|json` (JSON emits `checked`/`updated`/`unchanged`/`changes`).
  Clear, non-panicking errors for missing cache, git unavailable, invalid
  manifest, missing lock, detached branch, unknown reference, and network
  failure. Reuses `GitFetcher`, `git_cache_key`, `lock_dependencies`,
  `verify_dependencies`, and the existing cache/lock infrastructure — no new
  dependency-graph, topo-sort, validation, hashing, or git-cache code. New
  unit tests cover branch/tag/rev update, dry-run, check mode, JSON output,
  lock refresh, unchanged dep, update-after-fetch, missing cache, and invalid
  new CLI integration tests cover `package update`, `--check`, `--dry-run`,
  `--format json`, and offline local-path behavior.

- **Dependency version resolution. Git dependencies may now declare an
  optional semver `version` constraint (e.g. `version = ">=1.0, <2"`) instead
  of a fixed `tag`/`branch`/`rev`. When a constraint is set without an explicit
  ref, `sdkt package fetch` / `sdkt package update` resolve the **highest
  remote tag that satisfies the constraint** (via `git ls-remote --tags`,
  offline for local remotes) and materialize / lock that exact tag. An explicit
  `tag`/`branch`/`rev` still takes precedence and the constraint is ignored
  (mirroring how `rev`/`path` deps bypass version resolution). `sdkt package
  update --check` reports `constraint unsatisfied` when no tag matches; the
  lock records the resolved `version` for audit. Reuses the existing
  `git_cache_key` / `GitFetcher` / `lock_dependencies_resolved` infrastructure
  and adds a single pure `VersionResolver::best_version_match` (semver crate)
  as the one source of truth for constraint matching — no dependency-graph,
  validation, or fetch logic duplicated. New unit tests cover resolver
  selection, update detection, up-to-date, and unsatisfied-constraint; new CLI
  integration tests cover fetch/update picking the highest satisfying tag and a
  clear error on an unsatisfiable constraint.
- **Offline packaging & publish readiness. New `sdkt package pack`
  bundles the fully resolved project (`.sdkt.toml` + `sdkt.lock` + cached git
  checkouts under `.sdkt-cache/git/<key>`) into a portable offline artifact,
  either a compressed tarball (`--format tar.zst`) or a directory tree
  (`--format dir`), into `--out` (default `./dist`). Each artifact embeds a
  `package.json` `PackageBundle` descriptor recording the package name/version,
  chosen format, the `sdkt.lock` sha256, and per-dependency `source`/`git_url`/
  `commit_sha`/`integrity`/`cache_key`/`version` so the bundle is verifiable
  offline. New `sdkt package publish --dry-run` validates publish readiness
  (read-only) reusing the existing `verify_dependencies` / manifest-validation /
  cache / integrity primitives; it detects missing cache, lock drift, integrity
  mismatch, commit mismatch, reference change, and invalid package state.
  `--broadcast` is opt-in and rejected because this release defines no registry source
  (no network, nothing published). New `unpack` + `verify_bundle_equivalence`
  prove a reconstructed tree reproduces the original lock sha256 and per-git
  integrity exactly. Adds `tar` / `zstd` deps. New unit tests cover pack
  round-trip (dir + tar.zst), unknown-format rejection, and publish readiness
  (ready / missing-cache drift); new CLI integration tests cover `pack`,
  `pack --out`, format handling, pack→unpack→lock/integrity equivalence,
  `publish --dry-run` success, `publish --dry-run` failure on drift, and fully
  offline operation. No version bump, no tag, no publish, no registry server.

### Planned
- Post-2.0 mainnet-focused tooling, SCF grant alignment, and a plugin marketplace.

## [v2.4.0] - 2026-08-07

### Added
- **Network Profiles. Named network profiles let you
  save RPC URL + network passphrase once and reference them from any RPC
  command, instead of repeating full endpoints.

  - **Network Profile Storage (`sdkt-storage`):** new `NetworkStore`
    (honors `SDKT_NETWORK_DIR`) and `NetworkProfile` types with `add` / `get` /
    `list` / `remove` / `exists`. Stored as JSON under the project config dir
    (`~/.config/sdkt/networks`, overridable via `SDKT_NETWORK_DIR`). Validation
    rejects empty names, path separators in names, and empty RPC URLs.
  - **Network Profile CLI (`sdkt network`):** `sdkt network add |
    list | show | remove` manage profiles; `show --format json` for scripting.
    Additive, no breaking changes to existing commands.
  - **Network Profile Integration:** every RPC command now accepts
    `--network-profile <NAME>` plus explicit `--rpc-url <URL>` and
    `--network-passphrase <PASSPHRASE>` override flags. Resolution precedence
    (highest wins): explicit `--rpc-url` / `--network-passphrase` >
    `--network-profile` > `.sdkt.toml` `[network]` > `NetworkConfig::default()`.
    Commands covered: `inspect`, `verify`, `health`, `storage`, `events`,
    `account`, `tx`, `fee`, `wasm`, `deploy`, `project deploy`. Commands without
    the flag behave exactly as before. `tx sign` is excluded (offline signing).

### Changed
- Documentation: `docs/cli.md`, `README.md`, and `docs/examples.md` document the
  `sdkt network` command and the `--network-profile` / `--rpc-url` /
  `--network-passphrase` flags and their precedence.

### Testing
- Pure precedence logic covered by unit tests (`resolver_tests`) in `sdkt-cli`
  (flags > profile > built-in defaults). Integration tests under
  `crates/sdkt-cli/tests/network_cli.rs` cover the `sdkt network` management
  surface and a deterministic profile-not-found path; all tests are CI-safe
  (no live RPC, no internet, no machine-specific config).


## [v2.2.0] - 2026-08-07

### Added
- **Native transaction signing** `sdkt` can now sign Soroban transaction envelopes with a local ED25519 identity — completing the build → sign → submit lifecycle.
  - New `sdkt tx sign` command: signs a base64 `TransactionEnvelope` (or a file containing one) using an identity from the local keystore, appending a `DecoratedSignature`. Fully offline — no RPC, no secret exposure.
  - Flags: `--input <xdr|file>`, `--output <file>` (prints to stdout if omitted), `--identity <name>` (defaults to `default`), `--network testnet|mainnet|futurenet|custom:<passphrase>`, `--format json|pretty`.
  - Core signing library in `sdkt-xdr` (`sign_transaction`, `sign_envelope_with`, `verify_signature`, `Ed25519Signer`, `Network`, `Signer`, `SigningOptions`, `SigningError`) — dependency-clean and reusable by future signers (hardware/remote, deferred).
  - Keystore integration: `sdkt-storage::IdentityStore::load_signing_key(name)` exposes the in-memory `ed25519_dalek::SigningKey` for signing without serializing secrets.

### Changed
- `sdkt tx validate` and `sdkt tx sign` are now first-class `tx` subcommands documented across README, `docs/cli.md`, and `docs/examples.md`.
- Documentation: README, quick-start, CLI reference, and examples now show the complete build → validate → simulate → sign → submit workflow.

### Fixed
- Stabilized the `sdkt-cli` identity lifecycle integration test (`test_cli_identity_lifecycle`), which was intermittently failing under parallel `cargo test --workspace` due to a process-global `HOME` mutation. The test now redirects the keystore via a per-subprocess `XDG_CONFIG_HOME`, eliminating the flakiness without weakening coverage.

### Security
- Signing derives the canonical envelope hash via `stellar_xdr`'s `TransactionEnvelope::hash(network_id)` (version-correct preimage construction) — no hand-rolled `HashIdPreimage`.
- Secret key material is handled only as in-memory `ed25519_dalek::SigningKey` values for the duration of a single sign call. No secret bytes are ever written to logs, `stdout`, `stderr`, or error messages; `SigningError` carries only key-free text.

### Testing
- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace` all pass (280 tests, 0 failed).
- New coverage: 12 unit tests in `sdkt-xdr` (network handling, single/double signature append, golden-vector determinism, cross-network divergence, invalid base64/XDR/empty/envelope, invalid/unknown secret key, secret-key roundtrip, wrong-signer rejection) + 10 `sdkt-cli` integration tests for `tx sign` (success → file/stdout/json, success cases, unknown/missing identity, invalid file/base64/envelope, invalid network, unwritable output).

## [v2.1.1] - 2026-08-06

### Fixed
- **Release consistency hardening.. Aligned the workspace version (`[workspace.package].version`) and every crate's pinned version to `2.1.1`. Fixed a packaging drift where `Cargo.lock` still pinned crates to `2.0.0` after the workspace version was bumped.
- Added CI guardrails in `release.yml` so a release tag must exactly match the Cargo workspace version, and the built binary's reported version must match the tag (catches version-drift regressions before publish).
- `docs/*`: refreshed version references and benchmark dates to `2.1.1`.

## [v2.1.0] - 2026-08-06

### Added
- **Transaction Simulation Enhancements . Improved `sdkt tx simulate` to deserialize and display modern RPC metadata:
  - Added support for `restorePreamble` (surfaced when expired state restoration is required).
  - Added support for `stateChanges` tracking.
  - Enhanced human-readable CLI formatting to display these new fields along with operation counts. Backward compatibility with older RPC payloads is fully preserved.
- **RPC Connection Pooling . Replaced one-off HTTP clients with a single persistent, internally pooled `reqwest::Client` in `SorobanRpcClient`. This significantly improves performance during multi-contract orchestrated deployments (`sdkt project deploy`) by preventing socket exhaustion. Introduced configurable `timeout_secs` and `pool_max_idle_per_host` in `NetworkConfig`.
- **Offline command benchmark suite** `scripts/bench_offline.sh` plus a documented regression baseline (`docs/performance.md`).
- **Real-world Soroban compatibility matrix + workflow** `docs/compatibility.md` validates `sdkt` against official `stellar/soroban-examples` contracts; `.github/workflows/compatibility.yml` clones the examples read-only, builds a representative subset to WASM, and runs `sdkt` offline commands against the real artifacts (fails on any non-zero exit).
- **Project scaffolding hardening** generated project `Cargo.toml` resolves cleanly and pins `soroban-sdk` to `21.0.0` for fresh builds.
- **Release hardening** release smoke tests and SHA-256 checksums; GitHub Release distribution of binaries + checksums; tarball-content regression guard; `install.sh` checksum fallback for missing standalone `.sha256` assets
- **Adoption / docs** expanded usage examples and security guidelines, and improved the public install experience.

### Changed
- Workspace version bumped `2.0.0` → `2.1.0`.

## [v2.0.0] - 2026-08-06

### Changed
- **BREAKING: CLI Rename.. The executable binary has been officially renamed from `sdkt-cli` to `sdkt`.
  - Automation scripts, alias configurations, and CI pipelines explicitly expecting `sdkt-cli` must be updated.
  - End-users running `cargo install` will now receive an executable named `sdkt`.
  - Documentation and CI references updated appropriately.
- **WebAssembly (WASM) plugin loading** for `sdkt audit` Phase C. Sandboxed, platform-independent `.wasm` plugins can now be loaded via `sdkt audit <src> --rules <plugin.wasm>`.
- Extism runtime integration via the `wasm-plugins` feature (requires `wasm32-wasip1` target for plugin authors).
- JSON-over-memory WASM ABI boundary ensuring memory safety and isolation.
- **Native dynamic plugin loading** for `sdkt audit` Phase B. Native shared
  libraries (`.so` / `.dylib` / `.dll`) exporting the C-ABI plugin symbols can
  now be loaded at runtime via `sdkt audit <src> --rules <plugin.so>`.
- `sdkt-audit` plugin ABI: `plugin_abi` module with `#[repr(C)]` types
  (`SdktAuditFindingC`, `SdktAuditReportC`), `SDKT_AUDIT_ABI_MAJOR`/`MINOR`
  versioning, and the C-ABI symbol contract.
- `sdkt-audit-example-rule` gains `plugins` and `wasm-plugins` features producing loadable artifacts (`libsdkt_audit_example_rule` and `sdkt_audit_example_rule.wasm`).
- CLI: `--rules` now accepts plugin artifacts (`.so`/`.dylib`/`.dll`/`.wasm`) when built
  with `--features plugins` or `--features wasm-plugins`; a clear error is emitted on a default (plugin-less) build.
  Validates `--rules` paths before reading the source (preserves the
  existing "does not exist" error contract).
- Tests: `plugin_loader` unit tests (ABI pack/unpack, severity mapping, missing
  file rejection) and a `sdkt-cli` integration test that builds the example
  plugin and verifies dynamic rules fire alongside built-ins.

### Changed
- **MSRV increased to `1.88.0`**. Required by transitive dependencies (`darling@0.23.x` via `serde_with`, and `stellar-strkey@0.0.18`), not by internal project code.
- `sdkt-audit` exposes `scan_all_functions_str` (convenience for plugin authors).
- No `AuditRule` public-API change. Default build is byte-for-byte identical to
  v1.0.0 — the `plugins` feature is OFF by default.

### Security
- Dynamic plugins run **in-process**; only load plugins you trust / built
  yourself. ABI major-version mismatch is rejected. See `SECURITY.md`.

## [v1.0.0] - 2026-08-05 — First Stable Release

This is the first stable, semver `1.0.0` release. No new features beyond
the previous release; this release stabilizes the toolkit, unifies the version, and makes
the release pipeline fully green end-to-end.

### Added
- Stable `1.0.0` release tag. The full feature set is now
  considered stable: inspect/decode, storage TTL + analysis, ABI-aware
  decoding, transaction simulate/submit/build, events, account, fee
  estimate, WASM metadata/cache, offline ABI/WASM diff with upgrade-safety
  verdict, static security audit (`sdkt audit`), keystore (`sdkt identity`),
  project scaffolding (`sdkt init`), and deploy with optional
  `--deny-breaking` guard.
- Reusable GitHub composite Action (`.github/actions/sdkt`) for
  `audit` / `upgrade-safety` CI gates.

### Changed
- Workspace version bumped `0.17.0-alpha` → `1.0.0` (single source of truth
  in `[workspace.package]`). All crates and internal path-dependencies now
  pin `1.0.0`.
- `sdkt-audit-example-rule` is now publishable (was `publish = false`), so
  `sdkt-cli`'s optional `plugins` feature resolves on crates.io. Added to the
  release publish order before `sdkt-cli`.
- `release.yml`: `CARGO_REGISTRY_TOKEN` guard moved from a job-level `if:`
  (invalid — GitHub rejects `secrets` in `if:`) to a step-level `if:`.
  Added `workflow_dispatch` for manual dry-run verification. Removed the
  `--allow-dirty` flag from `cargo publish` so a dirty tree fails the release.
- `sdkt-action-ci.yml`: push trigger generalized `feat/milestone-15` → `feat/*`.
- Documentation refreshed: ROADMAP marks v1.0.0 released; `docs/ci-cd.md`
  and the composite Action default to the `v1.0.0` tag.

### Testing
- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D
  warnings`, and `cargo test --workspace` all pass (219 tests, 0 failed).
- `cargo publish --dry-run --workspace` packages all 8 crates cleanly.

---

## [v0.17.0-alpha] - 2026-08-05 (Plugin System Phase A)

### Added (extensibility, no breaking changes)
- **`RuleRegistry`** in `sdkt-audit`: `register_rule`, `register_builtin_rules`, `registered_rules`, `run_all`. Built-in rules (AUTH-001/002/003, MOVE-001) now register through the registry instead of a hardcoded list; finding order and IDs unchanged.
- **Plugin author API**: stable `AuditRule`, `AuditContext`, `Finding`, plus a `register_rule!` macro and process-wide `register_rule()` for external/plugin rules.
- **`sdkt audit --rules <PATH>`** (repeatable, additive): validates external rule paths and runs all registered rules. Omitted → behavior identical to the previous release. (Phase A: external rules must be compiled into the binary; dynamic loading is Phase B.)
- **Example plugin crate** `sdkt-audit-example-rule` (rule `EXAMPLE-001`) demonstrating the authoring workflow; linked only when `sdkt-cli` is built with the `plugins` feature (off by default).
- **`docs/plugin-authoring.md`**: architecture, rule lifecycle, authoring, registration, and testing guidance.

### Changed
- Workspace version bumped `0.16.0-alpha` → `0.17.0-alpha` (single source of truth).

### Testing
- Added unit tests (registry registration, duplicate de-duplication, ordering, builtin count) and integration tests (registry executes built-ins + external rules, `--rules` accepted/validated, example rule fires under the `plugins` feature). All prior 219 tests preserved.

---

## [v0.16.0-alpha] - 2026-08-05 (Release Engineering & Polish)

### Changed (release readiness, no new features)
- **Unified workspace version** — added `[workspace.package]` as the single source of truth (`version = 0.16.0-alpha`, `edition`, `license`, `authors`, `repository`, `homepage`). All 7 crates inherit via `*.workspace = true`; internal path-dependencies pinned to the unified version. Removes the `0.6.0-alpha` vs `v0.15.0-alpha` drift.
- **CI Action install fixed** — `action.yml` now installs `sdkt` from a real git tag (`cargo install --git ... --tag <sdkt-version>`, default `v0.15.0-alpha`) instead of a never-published crates.io version; swapped deprecated `actions-rs/toolchain` for `dtolnay/rust-toolchain@stable`. Inputs unchanged (backward compatible).
- **Release workflow** — `.github/workflows/release.yml` on `v*` tags: fmt/clippy/test validation, `cargo publish --dry-run` per crate, cross-platform binary build (linux / macOS Intel / macOS Apple Silicon) uploaded to a GitHub Release, and ordered `cargo publish` (needs `CARGO_REGISTRY_TOKEN`).
- **`.gitignore`** — removed the contradictory `Cargo.lock` ignore (it is intentionally tracked; the Action installs with `--locked`).
- **Docs** — `README.md` rewritten (real repo URL, all 13+ subcommands, install, CI link); `docs/cli.md` rewritten to the full current command tree.
- **Panic audit** — replaced `unwrap()`/`expect()` on user-input execution paths (the `fee estimate` manual-arg parser and JSON-serialize `println!` sites) with `?`/`map_err` so malformed input returns a clean error instead of panicking. Internal invariants and test code untouched.

## [v0.15.0-alpha] - 2026-08-05 (CI/CD GitHub Action)

### Added
- **Reusable GitHub composite Action** — `.github/actions/sdkt/action.yml` wraps existing `sdkt` capabilities for CI: `command: audit` runs `sdkt audit <target> --format json` and fails when findings meet `severity-threshold` (default `critical`, so `MOVE-001` warnings never break CI); `command: upgrade-safety` runs `sdkt diff --old-wasm <old> --new-wasm <new> --upgrade-safety --format json` and fails when `compatible == false`.
- **Action self-validation workflow** — `.github/workflows/sdkt-action-ci.yml` exercises the composite Action against the committed WASM fixtures: a breaking diff (`us_old.wasm` → `us_new.wasm`) is asserted to fail, and an identical diff is asserted to pass.
- **Documentation** — `docs/ci-cd.md` with copy-paste workflow examples (audit-on-PR, upgrade-safety-on-release, self-validation) plus install/threshold notes.
- Packaging only: no new crate, no Rust changes, no breaking API changes. Reuses the existing `sdkt audit` and the existing `sdkt diff --upgrade-safety` JSON contracts.

## [v0.14.0-alpha] - 2026-08-05 (Upgrade Safety Guard)

### Added
- **`sdkt diff --upgrade-safety`** — transforms the existing `SpecDiff` into an actionable `UpgradeVerdict`: `breaking_changes` (removed function, changed signature, removed event, removed type) vs `non_breaking_changes` (additions). Pretty + JSON via existing `--format`.
- `sdkt-wasm`: `UpgradeVerdict`, `VerdictChange`, `ChangeKind`, `upgrade_safety()` / `upgrade_safety_wasm()` — all derived from the existing `diff_specs`/`SpecDiff` (no duplicated comparison logic).
- **`sdkt deploy --deny-breaking --old-wasm <deployed.wasm>`** — optional deploy guard that aborts when the upgrade is not backwards-compatible. Off by default; existing `deploy` behavior unchanged when the flag is omitted.
- 6 unit tests (`upgrade_safety`: removed fn, changed signature, removed event, removed type, additions-only, identical) + 5 `sdkt-cli` integration tests (pretty, JSON, `deploy --deny-breaking`).
- Additive, backwards-compatible: new types + new flags only; no breaking API changes.

## [v0.13.0-alpha] - 2026-08-05 (Gap C: Static Security Analysis)

### Added
- **`sdkt audit <path>`** — offline static security analysis of a Soroban contract Rust source. Flags `AUTH-001` (missing `require_auth` on privileged fns), `AUTH-002` (unauthenticated `invoke_contract`), `AUTH-003` (unguarded `initialize`), and `MOVE-001` (suspicious move-after-use, Warning only). Pretty + JSON via existing `--format`.
- New crate **`sdkt-audit`**: `Severity`, `Finding`, `AuditReport`, `AuditRule` trait, `audit_source()` / `audit_source_with()` / `audit_source_with_spec()` (reuses `sdkt-wasm::ContractSpec` for cross-checking). Built-in rules are additive and `--disable`-able.
- 13 unit tests (per-rule positives/negatives, disable, clean, parse-error) + 6 `sdkt-cli` integration tests for `audit`.
- Additive, backwards-compatible: new crate + new CLI subcommand; no breaking API changes; `sdkt-core` remains networking-free.

## [v0.12.0-alpha] - 2026-08-05 (Contract ABI/WASM Diff)

### Added
- **`sdkt diff --old-wasm <A> --new-wasm <B>`** — offline comparison of two contract WASM binaries. Reports added/removed functions, changed function signatures, added/removed events, and added/removed custom types. Pretty + JSON via existing `OutputFormat`.
- `sdkt-wasm`: new `spec_diff` module with `diff_wasm()` / `diff_specs()` and a serializable `SpecDiff` report (per-WASM SHA-256 hash + size context). Reuses the existing `parse_contract_spec` parser.
- 7 unit tests (added/removed/changed functions, events, types, identical-spec, parse-error propagation) + 3 `sdkt-cli` integration tests for `diff`.
- Additive, backwards-compatible: new module + re-exports; no breaking API changes; no new crates.

## [v0.11.0-alpha] - 2026-08-05 (StorageAnalyzer)

### Added (finish StorageAnalyzer)
- **`sdkt storage analyze <contract-id>`** — categorizes a contract's storage into Instance / Persistent / Temporary entries, with a TTL summary and per-entry detail. Pretty + JSON via existing `OutputFormat`.
- `sdkt-storage`: real Instance/Persistent/Temporary classification by decoding the XDR `LedgerKey` (`StorageClass`); `StorageEntry` per-entry detail added to `StorageReport`.
- 5 unit tests (classification round-trips for instance/persistent/temporary/invalid) + 3 `sdkt-cli` integration tests for `storage analyze`.
- Additive, backwards-compatible: `StorageReport` gains `total_entries`, `other_entries`, `entries` (serde-defaulted) — no breaking changes.


## [v0.10.0-alpha] - 2026-08-05 (ABI-aware decoding)

### Added
- **ABI-aware decoding**: `--abi <WASM>` flag on `events`, `inspect`, and `storage check`.
- `sdkt-wasm` `ContractSpec` parser; `sdkt-xdr::decode_event_topics` for event topic/value decoding.
- Real base64 XDR event topic + data-value decoding (previously a no-op stub).
- `sdkt_xdr::scval_from_base64` helper for decoding event payloads.
- ABI functions/events/custom-types display in pretty + JSON output.

### Fixed
- `events --abi` now decodes actual topics/value instead of empty vectors.
- Removed accidentally-committed 4.6 MB `gen_keys` binary; added to `.gitignore`.
- Clippy-clean (`-D warnings`) across workspace.

## [v0.9.0-alpha] - 2026-08-05

### Added
- **WASM tooling**: `sdkt wasm metadata` and `sdkt wasm cache` (info/remove/clear).
- `sdkt-wasm` crate: `ContractSpec` parser for `contractspecv0` / `contractenvmetav0` sections.
- `sdkt deploy` (upload WASM + instantiate) and `sdkt init` project scaffolding engine.
- WASM metadata caching in `sdkt-storage` (`WasmCache`).
- Identity/keystore foundation reused by deploy/init flows.

## [v0.8.0-alpha] - 2026-08-04 (Mutability Foundation)

### Added
- **Transaction simulation**: `sdkt tx simulate` (offline pre-flight via `simulateTransaction`).
- **Transaction submission**: `sdkt tx submit` with optional wait/poll (`submit_and_wait`).
- **Identity / keystore**: `sdkt identity` generate/import/list/show/delete/default (ED25519, `~/.sdkt/identities`).
- **Envelope builder**: `sdkt tx build` (typed arg parsing → base64 XDR envelope).
- **Fee estimation**: `sdkt fee estimate` (RPC dynamic fee or manual base-fee samples).
- Validation module (`sdkt_core::validation`) for offline envelope checks.

## [v0.7.0-alpha] - 2026-08-04

### Added
- **Horizon account enrichment**: `sdkt account` now pulls balances, signers, and associated assets via Stellar Horizon REST.
- **ScVal pretty-print UI**: human-readable ScVal rendering in CLI pretty output (improved readability for events/storage values).

## [v0.6.0-alpha] - 2026-08-04

### Improved
- **Production Readiness**: Hardened `sdkt-rpc` client timeout handling and mapping boundaries.
- **RPC Resilience**: Added internal retry mechanisms to gracefully handle short-lived network interruptions.
- **Documentation Quality**: Maximum structural rustdoc coverage across core workspace crates and updated README with benchmark planning.

### Testing
- Validation completed on workspace boundaries with Clippy strict policies.
- CLI integration tests increased to cover transaction, storage, and account edge-cases.

### Internal
- Workspace DRY cleanups (unified generic `.request()` methods).
- GitHub Actions workflow added to execute formatting and clippy automated checks.

## [v0.5.0-alpha] - 2026-08-04

### Added
- **Transaction Inspection**: `sdkt tx inspect` command to view transaction hash, status, ledger inclusion, and operation counts.
- **Event Explorer**: `sdkt events` command to fetch and list emitted Soroban contract events.
- **Account Inspection**: `sdkt account` command for base level diagnostics of Stellar/Soroban accounts.
- **Generic RPC request abstraction**: `SorobanRpcClient` now exposes a public `request()` method for generic JSON-RPC interactions.
- **Integration Tests**: Comprehensive test suite coverage added for `tx`, `events`, and `account` commands using `assert_cmd`.

### Improved
- **CLI Architecture**: Hardened separation between CLI output formatting and RPC business logic.
- **RPC Abstraction**: Centralized API request formatting and internal error handling mapping inside the RPC crate.
- **Documentation**: Substantial overhaul of README.md and internal documentation outlining workspace boundaries.

### Internal
- Workspace cleanup, dependency deduplication, and module flattening.
- Implemented robust struct-based API boundaries in `sdkt-rpc`.
- Enforced 100% strict test coverage mapping for CLI boundaries.

## [v0.4.0-alpha] - 2026-08-04

### Added
- Initial Soroban RPC inspection tools (`sdkt inspect`).
- Base64 XDR parser via `sdkt-xdr` (`sdkt decode`).
- Storage TTL analysis (`sdkt storage check`).
- Basic workspace architecture and integration testing.
