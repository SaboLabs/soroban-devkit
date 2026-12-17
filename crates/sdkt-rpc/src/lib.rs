//! RPC module handles network requests.
//!
//! Exposes clients and methods to query the Soroban RPC endpoint for contract
//! inspection, XDR retrieval, and storage proofs.

pub mod account;
pub mod client;
pub mod deploy;
pub mod error;
pub mod events;
pub mod fee;
pub mod inspect;
pub mod invoke;
pub mod network_capture;
pub mod simulate;
pub mod storage;
pub mod submission;
pub mod transaction;
pub mod transactions;
pub mod wasm;

pub use account::{
    get_next_sequence, inspect_account, AccountBalance, AccountInspection, AccountSigner,
};
pub use client::{fund_account, FundResult};
pub use client::{NetworkInfo, SorobanRpcClient, MAX_LEDGER_KEYS};
pub use deploy::{
    create_contract, deploy_contract, deploy_contract_from_hash, deploy_contract_with_args,
    format_json, format_pretty, CreateContractArgs, DeployOutcome, DeployResult,
    PartialDeployResult,
};
pub use error::RpcError;
pub use events::{
    first_topic_filter, get_contract_events, get_contract_events_filtered,
    get_contract_events_page, get_contract_events_paginated, resolve_ledger_range,
    validate_pagination_request, ContractEvent, EventFilter, GetEventsPagination, GetEventsRequest,
    PaginatedEvents, PaginationOptions, TopicFilter, DEFAULT_ALL_PAGES_MAX, TOPIC_WILDCARD_ONE,
    TOPIC_WILDCARD_REST,
};
pub use fee::{
    estimate_dynamic_fee, estimate_dynamic_fee_with_stats, get_fee_stats, FeeDistribution, FeeStats,
};
pub use inspect::{
    inspect_contract, probe_deployed_executable, resolve_external_executable, ContractInspection,
    DeployedExecutable, ExecutableResolutionError, StorageKeyInfo, TtlInfoSummary,
};
pub use invoke::{
    build_invoke_envelope, invoke_contract, simulate_invoke, InvokeBuildResult, InvokeResult,
    SimulatedInvoke, INCLUSION_FEE,
};
pub use simulate::{
    simulate_transaction, validate_envelope, SimulateCost, SimulateOperationResult,
    SimulateResponse, SimulateTransactionRequest,
};
pub use storage::{
    calculate_extension_cost, collect_extend_keys, contract_exists, extend_footprint,
    fetch_ledger_entries, get_ttl_info, get_ttl_info_for_keys, read_contract_state,
    read_ledger_entry, restore_footprint, restore_params_from_simulation, ExtendResult,
    RestoreResult, StateReadResult, TtlEntry, TtlInfo,
};
pub use submission::{
    extract_contract_events, extract_diagnostic_events, get_transaction_status, poll_transaction,
    response_diagnostic_events, send_transaction, settled_error_code, submit_and_wait, PollConfig,
    SendTransactionRequest, SendTransactionResponse, SubmissionResult, TransactionStatus,
    TransactionStatusResponse,
};
pub use transaction::{inspect_transaction, TransactionInspection};
pub use transactions::{
    get_account_transactions, validate_account_transactions_request, AccountTransaction,
    AccountTransactionsOptions, AccountTransactionsScan, GetTransactionsPagination,
    GetTransactionsRequest, TRANSACTIONS_DEFAULT_LOOKBACK, TRANSACTIONS_LIMIT_DEFAULT,
    TRANSACTIONS_LIMIT_MAX, TRANSACTIONS_LIMIT_MIN, TRANSACTIONS_MAX_MATCHES_DEFAULT,
    TRANSACTIONS_MAX_PAGES_DEFAULT,
};
pub use wasm::get_wasm_metadata;
