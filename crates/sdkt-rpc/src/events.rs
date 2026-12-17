use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::client::SorobanRpcClient;
use crate::error::RpcError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractEvent {
    pub contract_id: String,
    pub ledger: Option<u32>,
    pub topics: Vec<String>,
    pub value: Option<String>,
    /// Event type as reported by the RPC (`contract`, `system`, or
    /// `diagnostic`). `None` when the node omits it.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    /// TOID-based unique event identifier assigned by the RPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Hash of the transaction that emitted this event — the stable key for
    /// correlating an event back to its transaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    /// Close time of the ledger the event was emitted in (RFC 3339), as
    /// reported by the RPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_closed_at: Option<String>,
    /// Index of the emitting transaction within its ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_index: Option<u32>,
    /// Index of the emitting operation within its transaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_index: Option<u32>,
    /// Whether the event was emitted inside a successful contract call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_successful_contract_call: Option<bool>,
}

/// One RPC topic filter: a list of per-position segment matchers, where each
/// segment is a base64 XDR `ScVal`, [`TOPIC_WILDCARD_ONE`] or (last position
/// only) [`TOPIC_WILDCARD_REST`].
pub type TopicFilter = Vec<String>;

/// Segment matcher that matches exactly one topic of any value.
pub const TOPIC_WILDCARD_ONE: &str = "*";
/// Trailing segment matcher that matches zero or more remaining topics.
pub const TOPIC_WILDCARD_REST: &str = "**";

/// A `getEvents` filter. Build it with [`EventFilter::contract`] (and
/// [`EventFilter::with_topics`]); it is `#[non_exhaustive]` so new RPC filter
/// fields can be added without breaking downstream struct literals.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventFilter {
    #[serde(rename = "type")]
    pub filter_type: String,
    pub contract_ids: Vec<String>,
    /// Topic matchers; an event matches if any one filter matches. Omitted from
    /// the request when `None`, so unfiltered queries are unchanged on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<TopicFilter>>,
}

impl EventFilter {
    /// Filter on contract events emitted by any of `contract_ids`, with no
    /// topic matcher.
    pub fn contract<I, S>(contract_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            filter_type: "contract".to_string(),
            contract_ids: contract_ids.into_iter().map(Into::into).collect(),
            topics: None,
        }
    }

    /// Restrict the filter to events matching any of `topics`.
    pub fn with_topics(mut self, topics: Vec<TopicFilter>) -> Self {
        self.topics = Some(topics);
        self
    }
}

/// Topic filter matching events whose first topic (the event name symbol) is
/// `first_topic_b64`, regardless of how many topics follow it.
pub fn first_topic_filter(first_topic_b64: impl Into<String>) -> TopicFilter {
    vec![first_topic_b64.into(), TOPIC_WILDCARD_REST.to_string()]
}

/// `getEvents` pagination parameters, sent as the `pagination` object of the
/// request (`{"cursor": ..., "limit": ...}`). Both fields are optional and
/// omitted from the wire format when unset, so a request without pagination
/// is byte-identical to the pre-pagination format.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GetEventsPagination {
    /// Opaque continuation token returned by a previous `getEvents` response.
    /// A request carrying a `cursor` must omit `startLedger`
    /// (see [`validate_pagination_request`]); the RPC resumes from the token.
    /// An `endLedger` may still be given alongside a cursor, but it is a
    /// client-side-only bound and is never sent on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Maximum events per page. Omitted when unset; the RPC applies its own
    /// default cap (100) in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl GetEventsPagination {
    /// Pagination resuming from `cursor` (no explicit page size).
    pub fn with_cursor(cursor: impl Into<String>) -> Self {
        Self {
            cursor: Some(cursor.into()),
            limit: None,
        }
    }

    /// Pagination requesting at most `limit` events per page.
    pub fn with_limit(limit: u32) -> Self {
        Self {
            cursor: None,
            limit: Some(limit),
        }
    }
}

/// Default page cap for `--all-pages` / [`PaginationOptions::default`]: the
/// follow loop never issues more than this many `getEvents` requests unless
/// the caller supplies a larger explicit cap.
pub const DEFAULT_ALL_PAGES_MAX: usize = 10;

/// Maximum number of ledgers the Stellar RPC scans in a single `getEvents`
/// request (v30). An empty page therefore means the RPC scanned a full
/// window of this size without finding a match — it does not mean the query
/// is exhausted. The follow loop tracks the scan frontier in units of this
/// window to tell a terminal empty page from a mid-scan one.
pub const RPC_MAX_LEDGERS_PER_GET_EVENTS_REQUEST: u32 = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GetEventsRequest {
    /// First ledger of the query range. `None` (and omitted on the wire) when
    /// the request resumes from a pagination cursor instead of a range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ledger: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ledger: Option<u32>,
    pub filters: Vec<EventFilter>,
    /// Pagination parameters; omitted from the wire format when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pagination: Option<GetEventsPagination>,
}

#[derive(Deserialize)]
struct GetEventsResponse {
    events: Vec<RpcEvent>,
    /// Continuation token for the next page; absent when this was the last page.
    #[serde(default)]
    cursor: Option<String>,
    /// Latest ledger known to the RPC at query time.
    #[serde(default, rename = "latestLedger")]
    latest_ledger: Option<u32>,
    /// Oldest ledger the RPC still retains event history for.
    #[serde(default, rename = "oldestLedger")]
    oldest_ledger: Option<u32>,
    /// Close time of `latestLedger` (unix seconds, as a string).
    #[serde(default, rename = "latestLedgerCloseTime")]
    latest_ledger_close_time: Option<String>,
    /// Close time of `oldestLedger` (unix seconds, as a string).
    #[serde(default, rename = "oldestLedgerCloseTime")]
    oldest_ledger_close_time: Option<String>,
}

/// Result of a (possibly multi-page) `getEvents` query.
#[derive(Debug, Clone)]
pub struct PaginatedEvents {
    /// Events accumulated across all fetched pages, in response order.
    pub events: Vec<ContractEvent>,
    /// Cursor for the next page, if the RPC returned one and fetching stopped
    /// before the pages were exhausted (page cap reached or `latestLedger`
    /// passed). `None` when the pages are exhausted.
    ///
    /// A `Some` cursor is a scan checkpoint, not proof that more matching
    /// events exist: Stellar RPC v30 returns a cursor when a page scans to
    /// the end of its window, even with no matches left. Client-side
    /// end-bound filtering can also clear a wire cursor (see
    /// [`get_contract_events_page`]), so a wire cursor is not guaranteed
    /// to survive filtering.
    pub next_cursor: Option<String>,
    /// Latest ledger reported by the RPC on the last fetched page.
    pub latest_ledger: Option<u32>,
    /// Oldest ledger the RPC reported retaining event history for, on the
    /// last fetched page.
    pub oldest_ledger: Option<u32>,
    /// Close time of the latest ledger (unix seconds, as a string),
    /// reported on the last fetched page.
    pub latest_ledger_close_time: Option<String>,
    /// Close time of the oldest retained ledger (unix seconds, as a
    /// string), reported on the last fetched page.
    pub oldest_ledger_close_time: Option<String>,
    /// Number of `getEvents` requests issued.
    pub pages_fetched: usize,
}

/// Options for [`get_contract_events_paginated`].
#[derive(Debug, Clone)]
pub struct PaginationOptions {
    /// Cursor to resume from; `None` starts from the ledger range.
    pub cursor: Option<String>,
    /// Maximum events per page (`None` leaves the RPC default in place).
    pub limit: Option<u32>,
    /// Maximum number of pages to fetch. The loop always stops at this cap,
    /// so a pathological contract cannot produce an unbounded request loop.
    pub max_pages: usize,
}

impl Default for PaginationOptions {
    fn default() -> Self {
        Self {
            cursor: None,
            limit: None,
            max_pages: DEFAULT_ALL_PAGES_MAX,
        }
    }
}

/// Validate a cursor/limit combination before any RPC call.
///
/// A request carrying a pagination `cursor` must omit `startLedger`: the
/// cursor already positions the query, and the Soroban RPC requires a
/// cursor-only request for resumption. An `endLedger` is allowed alongside
/// a cursor as a client-side-only bound — it is never sent on the wire,
/// the caller enforces it by dropping events past it (see
/// [`get_contract_events_paginated`] and [`get_contract_events_page`]).
/// A `limit` of 0 is rejected the same way.
pub fn validate_pagination_request(
    start_ledger: Option<u32>,
    _end_ledger: Option<u32>,
    pagination: Option<&GetEventsPagination>,
) -> Result<(), RpcError> {
    if let Some(pagination) = pagination {
        if let Some(cursor) = &pagination.cursor {
            if start_ledger.is_some() {
                return Err(RpcError::Rpc(format!(
                    "getEvents pagination cursor ({cursor}) cannot be combined with --start-ledger: \
                     a request carrying --cursor must omit --start-ledger; resume with the \
                     cursor alone (an --end-ledger bound may still be given; it is enforced \
                     client-side)"
                )));
            }
        }
        if let Some(limit) = pagination.limit {
            if limit == 0 {
                return Err(RpcError::Rpc(
                    "getEvents pagination limit must be at least 1".to_string(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[allow(non_snake_case, dead_code)]
struct RpcEvent {
    // The Soroban RPC `getEvents` response returns `ledger` as an integer, not a
    // string (unlike some other RPC fields). Declared as `u32` to match the wire
    // format; callers in `get_contract_events` map it into `ContractEvent.ledger`
    // (Option<u32>) directly.
    ledger: u32,
    contractId: String,
    topic: Vec<String>,
    // The RPC returns `value` as a base64-encoded XDR *string* (not an object with
    // an `xdr` field), so it maps directly onto `ContractEvent.value: Option<String>`.
    value: String,
    // The remaining per-event fields the protocol returns. All optional with
    // defaults so a node that omits any of them still decodes; unknown future
    // fields are ignored by serde rather than failing the decode.
    #[serde(default, rename = "type")]
    event_type: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default, rename = "txHash")]
    tx_hash: Option<String>,
    #[serde(default, rename = "ledgerClosedAt")]
    ledger_closed_at: Option<String>,
    #[serde(default, rename = "transactionIndex")]
    transaction_index: Option<u32>,
    #[serde(default, rename = "operationIndex")]
    operation_index: Option<u32>,
    #[serde(default, rename = "inSuccessfulContractCall")]
    in_successful_contract_call: Option<bool>,
}

impl From<RpcEvent> for ContractEvent {
    fn from(ev: RpcEvent) -> Self {
        ContractEvent {
            contract_id: ev.contractId,
            ledger: Some(ev.ledger),
            topics: ev.topic,
            value: Some(ev.value),
            event_type: ev.event_type,
            id: ev.id,
            tx_hash: ev.tx_hash,
            ledger_closed_at: ev.ledger_closed_at,
            transaction_index: ev.transaction_index,
            operation_index: ev.operation_index,
            in_successful_contract_call: ev.in_successful_contract_call,
        }
    }
}

/// Resolve the start and end ledger query range.
///
/// When `start_ledger` is omitted:
/// - If `end_ledger` is provided, `start_ledger` defaults to `end_ledger.saturating_sub(1000).max(1)`.
/// - If `end_ledger` is also omitted, `start_ledger` defaults to `latest_ledger.saturating_sub(1000).max(1)`.
///
/// Returns an error if `start_ledger > end_ledger`.
pub fn resolve_ledger_range(
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
    latest_ledger: u32,
) -> Result<(u32, Option<u32>), RpcError> {
    let start = match start_ledger {
        Some(s) => s,
        None => {
            if let Some(end) = end_ledger {
                end.saturating_sub(1000).max(1)
            } else {
                latest_ledger.saturating_sub(1000).max(1)
            }
        }
    };

    if let Some(end) = end_ledger {
        if start > end {
            return Err(RpcError::Rpc(format!(
                "Invalid ledger range: start ledger ({start}) cannot be greater than end ledger ({end})"
            )));
        }
    }

    Ok((start, end_ledger))
}

/// One raw `getEvents` page: the mapped events plus the response-level
/// fields the RPC reported (each `None` when the RPC omits it).
struct EventsPage {
    events: Vec<ContractEvent>,
    next_cursor: Option<String>,
    latest_ledger: Option<u32>,
    oldest_ledger: Option<u32>,
    latest_ledger_close_time: Option<String>,
    oldest_ledger_close_time: Option<String>,
}

async fn fetch_events_page(
    client: &SorobanRpcClient,
    request: GetEventsRequest,
) -> Result<EventsPage, RpcError> {
    let result: GetEventsResponse = client.request("getEvents", request).await?;

    let contract_events = result.events.into_iter().map(ContractEvent::from).collect();

    Ok(EventsPage {
        events: contract_events,
        // An empty cursor carries no continuation; treat it as exhausted.
        next_cursor: result.cursor.filter(|cursor| !cursor.is_empty()),
        latest_ledger: result.latest_ledger,
        oldest_ledger: result.oldest_ledger,
        latest_ledger_close_time: result.latest_ledger_close_time,
        oldest_ledger_close_time: result.oldest_ledger_close_time,
    })
}

/// Build the wire request for one page. `range` is the (already resolved)
/// ledger range, or `None` when resuming from a cursor. The Soroban RPC
/// treats `endLedger` as exclusive, so the user-supplied inclusive end bound
/// is converted by sending end + 1.
fn build_events_request(
    contract_id: &str,
    range: Option<(u32, Option<u32>)>,
    topics: Option<Vec<TopicFilter>>,
    pagination: Option<GetEventsPagination>,
) -> Result<GetEventsRequest, RpcError> {
    let (start_ledger, end_ledger) = match range {
        Some((start, end)) => (
            Some(start),
            match end {
                Some(end) => Some(end.checked_add(1).ok_or_else(|| {
                    RpcError::Rpc(format!(
                        "End ledger ({end}) exceeds maximum supported ledger sequence"
                    ))
                })?),
                None => None,
            },
        ),
        None => (None, None),
    };

    Ok(GetEventsRequest {
        start_ledger,
        end_ledger,
        filters: vec![EventFilter {
            topics,
            ..EventFilter::contract([contract_id])
        }],
        pagination,
    })
}

/// Resolve the ledger range for a fresh (non-resumed) query, mirroring the
/// historical single-request behaviour: an inverted explicit range is
/// rejected before any RPC call, and when both bounds are omitted the latest
/// ledger is fetched and the query looks back up to 1000 ledgers.
async fn resolve_events_range(
    client: &SorobanRpcClient,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
) -> Result<(u32, Option<u32>), RpcError> {
    // Fast rejection if both start and end are provided and inverted, prior to any RPC call.
    if let (Some(start), Some(end)) = (start_ledger, end_ledger) {
        if start > end {
            return Err(RpcError::Rpc(format!(
                "Invalid ledger range: start ledger ({start}) cannot be greater than end ledger ({end})"
            )));
        }
    }

    if start_ledger.is_none() && end_ledger.is_none() {
        let latest_ledger_info =
            client
                .get_ledger()
                .await
                .unwrap_or_else(|_| crate::client::LedgerInfo {
                    id: "".to_string(),
                    protocol_version: 0,
                    sequence: 1000,
                });
        resolve_ledger_range(start_ledger, end_ledger, latest_ledger_info.sequence)
    } else {
        resolve_ledger_range(start_ledger, end_ledger, 0)
    }
}

/// Fetch a single page for a fresh query (no cursor) or a resumed query.
/// When `pagination` carries a cursor, `start_ledger` must be `None` and no
/// ledger-range resolution happens; an `end_ledger` given with a cursor is
/// a client-side-only bound and is likewise never sent on the wire.
/// Otherwise the range is resolved exactly as the historical single-request
/// path did. The cursor/start combination is validated before any RPC call.
async fn fetch_events_page_for_query(
    client: &SorobanRpcClient,
    contract_id: &str,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
    topics: Option<Vec<TopicFilter>>,
    pagination: Option<GetEventsPagination>,
) -> Result<EventsPage, RpcError> {
    validate_pagination_request(start_ledger, end_ledger, pagination.as_ref())?;

    let range = if pagination
        .as_ref()
        .and_then(|pagination| pagination.cursor.as_ref())
        .is_some()
    {
        None
    } else {
        Some(resolve_events_range(client, start_ledger, end_ledger).await?)
    };

    let request = build_events_request(contract_id, range, topics, pagination)?;
    fetch_events_page(client, request).await
}

pub async fn get_contract_events(
    client: &SorobanRpcClient,
    contract_id: &str,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
) -> Result<Vec<ContractEvent>, RpcError> {
    get_contract_events_filtered(client, contract_id, start_ledger, end_ledger, None).await
}

/// Like [`get_contract_events`], but sends `topics` as the server-side topic
/// matcher of the contract filter so only matching events are returned.
///
/// This is the historical single-request path: it issues exactly one
/// `getEvents` request and returns whatever came back. It does not follow a
/// continuation cursor; use [`get_contract_events_page`] when the caller
/// needs to know whether more pages exist, or
/// [`get_contract_events_paginated`] to follow the cursor.
pub async fn get_contract_events_filtered(
    client: &SorobanRpcClient,
    contract_id: &str,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
    topics: Option<Vec<TopicFilter>>,
) -> Result<Vec<ContractEvent>, RpcError> {
    let page =
        fetch_events_page_for_query(client, contract_id, start_ledger, end_ledger, topics, None)
            .await?;
    Ok(page.events)
}

/// Fetch a single `getEvents` page and report whether more pages exist.
///
/// This is [`get_contract_events_filtered`] plus the continuation token: the
/// wire request is identical when `pagination` is `None`, and the returned
/// [`PaginatedEvents::next_cursor`] is `Some` exactly when the RPC returned a
/// cursor and it survived client-side filtering. A cursor is a scan
/// checkpoint, not proof that more events remain: the RPC may return one
/// for a page that scanned to the tip without filling up, and end-bound
/// filtering below can clear it when an event past the bound is dropped.
/// Pass `pagination` to resume from a cursor (`--cursor`) or to cap the page
/// size (`--limit`); a cursor must not be combined with `--start-ledger`.
/// An `--end-ledger` may be combined with a cursor as a client-side-only
/// bound: the wire request stays cursor-only and events past the bound are
/// dropped here, with the continuation cursor suppressed when any was
/// dropped (later pages can only be further past the bound).
pub async fn get_contract_events_page(
    client: &SorobanRpcClient,
    contract_id: &str,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
    topics: Option<Vec<TopicFilter>>,
    pagination: Option<GetEventsPagination>,
) -> Result<PaginatedEvents, RpcError> {
    let page = fetch_events_page_for_query(
        client,
        contract_id,
        start_ledger,
        end_ledger,
        topics,
        pagination,
    )
    .await?;
    let mut events = page.events;
    let mut next_cursor = page.next_cursor;
    if let Some(end) = end_ledger {
        let kept = events.len();
        events.retain(|event| event.ledger.is_none_or(|ledger| ledger <= end));
        if events.len() < kept {
            next_cursor = None;
        }
    }
    Ok(PaginatedEvents {
        events,
        next_cursor,
        latest_ledger: page.latest_ledger,
        oldest_ledger: page.oldest_ledger,
        latest_ledger_close_time: page.latest_ledger_close_time,
        oldest_ledger_close_time: page.oldest_ledger_close_time,
        pages_fetched: 1,
    })
}

/// Follow the `getEvents` cursor until the pages are exhausted.
///
/// The loop terminates on the first of:
/// - no further cursor (the RPC returned no `cursor`): the pages are exhausted;
/// - an empty page **only when the scan frontier has reached the query
///   boundary** (the caller-supplied inclusive end ledger, else the RPC's
///   latest ledger). The RPC scans at most 10,000 ledgers per request, so
///   an empty page before the boundary is a mid-scan gap: the loop follows
///   the returned cursor and keeps scanning instead of dropping it;
///   an empty page that returns the request cursor unchanged is also
///   terminal: it is a confirmed end-of-ledger checkpoint at the tip;
/// - an event past the caller-supplied inclusive end ledger: the bound is
///   enforced client-side because follow-up pages are cursor-only and the
///   RPC no longer applies it — the offending event is dropped and the
///   pagination is complete within the bound (`next_cursor` is `None`);
/// - the caller-supplied page cap (`options.max_pages`) is reached — the
///   returned [`PaginatedEvents::next_cursor`] still holds the cursor so the
///   caller can resume later;
/// - an event whose ledger passes the RPC's `latestLedger`: the page set is
///   inconsistent with the ledger the RPC reported, so fetching stops instead
///   of following the cursor into unbounded pages (the cursor is still
///   returned so the caller can resume if it chooses).
///
/// A response cursor that does not advance past the request cursor on a
/// non-empty page is a replayed page, not a new one: after the exhaustion
/// checks above, the loop returns an error instead of appending the
/// replayed page. An empty page returning the same cursor is different:
/// it is a confirmed end-of-ledger checkpoint at the tip, so the loop
/// stops cleanly. A returned cursor that repeats any cursor already used
/// in this run is a cycle and is likewise rejected.
///
/// The first page starts from the ledger range (`start_ledger`/`end_ledger`,
/// resolved as in [`get_contract_events_filtered`]) unless
/// `options.cursor` is set, in which case the request is cursor-only and no
/// ledger range is sent. Every later page is cursor-only, and ledger bounds
/// are never sent on a cursor request. Returns the accumulated events plus
/// the final cursor (see `PaginatedEvents`).
pub async fn get_contract_events_paginated(
    client: &SorobanRpcClient,
    contract_id: &str,
    start_ledger: Option<u32>,
    end_ledger: Option<u32>,
    topics: Option<Vec<TopicFilter>>,
    options: PaginationOptions,
) -> Result<PaginatedEvents, RpcError> {
    if options.max_pages == 0 {
        return Err(RpcError::Rpc(
            "getEvents page cap (--all-pages) must be at least 1".to_string(),
        ));
    }

    // Validate the cursor/start/limit combination before any RPC call:
    // follow-up pages are cursor-only, so a start ledger combined with a
    // cursor never reaches the wire — reject it here instead of letting
    // the loop silently drop it. (An end ledger with a cursor is allowed
    // as a client-side-only bound; see `validate_pagination_request`.)
    validate_pagination_request(
        start_ledger,
        end_ledger,
        Some(&GetEventsPagination {
            cursor: options.cursor.clone(),
            limit: options.limit,
        }),
    )?;

    // Client-side end bound: the user-supplied inclusive end ledger.
    // Follow-up pages are cursor-only, so the RPC no longer applies the
    // bound — enforce it here. `None` means the query has no explicit end
    // and is bounded by the RPC's latest ledger instead (see below).
    let inclusive_end = end_ledger;

    // Resolve the ledger range once, before the loop, and carry the actual
    // resolved start as the scan frontier. Re-deriving the start from a
    // later response tip would overstate it: if `getLatestLedger` reports
    // 11000 the request starts at 10000, but a `getEvents` response that
    // reaches a node at 21000 would re-derive start=20000 and report
    // exhaustion for ledgers the scan never reached (a match at 20500
    // would be lost). The first page is fetched with this resolved range;
    // every later page is cursor-only.
    let resolved_range: Option<(u32, Option<u32>)> = if options.cursor.is_none() {
        Some(resolve_events_range(client, start_ledger, end_ledger).await?)
    } else {
        None
    };

    // Scan frontier: the furthest ledger the RPC is known to have scanned.
    // A fresh query starts at its resolved start ledger; a resumed query
    // starts from an unknown cursor position, so the frontier stays `None`
    // until an event gives the scan a position. Each request scans at most
    // `RPC_MAX_LEDGERS_PER_GET_EVENTS_REQUEST` ledgers, so an empty page
    // advances the frontier to the last ledger of that window.
    let mut scan_frontier: Option<u32> = resolved_range.map(|(start, _)| start);

    // Cursors already used as a request cursor in this run, including the
    // initial resume cursor: a returned cursor that repeats one of them is
    // a cycle (A -> B -> A), not progress, and is rejected below.
    let mut seen_cursors: HashSet<String> = HashSet::new();

    let mut events = Vec::new();
    let mut next_cursor = options.cursor.clone();
    let mut latest_ledger = None;
    let mut oldest_ledger = None;
    let mut latest_ledger_close_time = None;
    let mut oldest_ledger_close_time = None;
    let mut pages_fetched = 0;

    for _ in 0..options.max_pages {
        let request_cursor = next_cursor.clone();
        if let Some(requested) = &request_cursor {
            seen_cursors.insert(requested.clone());
        }
        // Only send a `pagination` object when a cursor or a limit was
        // actually requested; otherwise the request stays byte-identical
        // to the historical single-request wire format.
        let pagination = match (&next_cursor, options.limit) {
            (None, None) => None,
            (cursor, limit) => Some(GetEventsPagination {
                cursor: cursor.clone(),
                limit,
            }),
        };
        // Only the first page may carry the ledger range (the range
        // resolved once above); every later page resumes from the cursor
        // alone. When resuming from a cursor the end ledger, if given, is
        // a client-side bound only: the wire request stays cursor-only
        // and the bound is enforced below.
        let range = if pages_fetched == 0 {
            resolved_range
        } else {
            None
        };
        let request = build_events_request(contract_id, range, topics.clone(), pagination)?;
        let page = fetch_events_page(client, request).await?;
        pages_fetched += 1;
        latest_ledger = page.latest_ledger;
        oldest_ledger = page.oldest_ledger;
        latest_ledger_close_time = page.latest_ledger_close_time.clone();
        oldest_ledger_close_time = page.oldest_ledger_close_time.clone();

        // Drop events past the inclusive end bound. Ledgers arrive in
        // order, so once such an event appears the scan has passed the
        // bound and no later page can contribute an in-range event.
        let mut page_events = page.events;
        let mut passed_end_bound = false;
        if let Some(end) = inclusive_end {
            let kept = page_events.len();
            page_events.retain(|event| event.ledger.is_none_or(|ledger| ledger <= end));
            passed_end_bound = page_events.len() < kept;
        }

        // Termination: an event past the RPC's latest ledger means the page
        // set is inconsistent; stop instead of following the cursor further.
        let passed_latest = match latest_ledger {
            Some(latest) => page_events
                .iter()
                .any(|event| event.ledger.is_some_and(|ledger| ledger > latest)),
            None => false,
        };

        // Advance the scan frontier: an empty page means the RPC scanned a
        // full window without a match, so the frontier moves to the last
        // ledger of that window (start + window - 1): the first unscanned
        // ledger must not be counted as complete — with start 1000 and
        // end 11000 the RPC scans through 10999, and a match at 11000
        // still needs another page. A page with events means the scan
        // reached at least the last event's ledger.
        let empty_page = page_events.is_empty();
        if empty_page {
            if let Some(frontier) = scan_frontier {
                scan_frontier =
                    Some(frontier.saturating_add(RPC_MAX_LEDGERS_PER_GET_EVENTS_REQUEST - 1));
            }
        } else if let Some(last_ledger) = page_events.iter().filter_map(|e| e.ledger).max() {
            scan_frontier = Some(scan_frontier.map_or(last_ledger, |f| f.max(last_ledger)));
        }

        // An empty page is terminal only when the scan is proven to have
        // reached the query boundary (the inclusive end ledger, else the
        // RPC's latest ledger). An empty page before the boundary is a
        // mid-scan gap — the RPC scanned a full window without a match —
        // and the loop follows its cursor instead of dropping it. When the
        // frontier is unknown (resumed query, no events seen yet) the
        // boundary cannot be proven reached, so the loop continues; the
        // page cap still bounds it.
        let boundary = inclusive_end.or(latest_ledger);
        let scan_reached_boundary = match (scan_frontier, boundary) {
            (Some(frontier), Some(boundary)) => frontier >= boundary,
            _ => false,
        };

        let cursor_after = page.next_cursor.clone();

        // An empty page that returns the request cursor unchanged is a
        // confirmed end-of-ledger checkpoint at the tip: the RPC scanned
        // forward from the checkpoint and found nothing new, so there is
        // nothing left to scan right now. This is terminal, not a replay
        // — otherwise resuming at the node tip would fail with a replay
        // error and the CLI would exit 1. (A non-empty page with an
        // unchanged cursor is still a replay; see below.)
        let cursor_unchanged =
            matches!((&request_cursor, &cursor_after), (Some(a), Some(b)) if a == b);

        // Exhaustion takes precedence over the replay/cycle checks below: a
        // terminal page stops cleanly, it is not an error.
        let exhausted = cursor_after.is_none()
            || passed_end_bound
            || (empty_page && scan_reached_boundary)
            || (empty_page && cursor_unchanged);
        if !exhausted && !passed_latest {
            if let (Some(requested), Some(returned)) = (&request_cursor, &cursor_after) {
                if requested == returned {
                    return Err(RpcError::Rpc(format!(
                        "getEvents pagination cursor did not advance (cursor {returned} \
                         returned again); refusing to replay the same page"
                    )));
                }
                // A returned cursor that repeats any cursor already used
                // in this run is a cycle (A -> B -> A), not progress:
                // adjacent tokens always differ, so the check above
                // cannot catch it. Reject it before appending the page,
                // or the loop would return duplicate events.
                if seen_cursors.contains(returned) {
                    return Err(RpcError::Rpc(format!(
                        "getEvents pagination cursor cycle detected (cursor {returned} \
                         was already used in this run); refusing to fetch the same page again"
                    )));
                }
            }
        }

        events.extend(page_events);
        if exhausted {
            next_cursor = None;
            break;
        }
        next_cursor = cursor_after;
        if passed_latest {
            break;
        }
    }

    Ok(PaginatedEvents {
        events,
        next_cursor,
        latest_ledger,
        oldest_ledger,
        latest_ledger_close_time,
        oldest_ledger_close_time,
        pages_fetched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_ledger_range_defaults() {
        // When both start and end are omitted, look back up to 1000 ledgers from latest
        let (start, end) = resolve_ledger_range(None, None, 2500).unwrap();
        assert_eq!(start, 1500);
        assert_eq!(end, None);

        // When latest ledger is < 1000, start ledger saturates at 1
        let (start, end) = resolve_ledger_range(None, None, 500).unwrap();
        assert_eq!(start, 1);
        assert_eq!(end, None);
    }

    #[test]
    fn test_resolve_ledger_range_explicit_range() {
        let (start, end) = resolve_ledger_range(Some(1000), Some(2000), 5000).unwrap();
        assert_eq!(start, 1000);
        assert_eq!(end, Some(2000));

        // Single ledger range is valid
        let (start, end) = resolve_ledger_range(Some(1000), Some(1000), 5000).unwrap();
        assert_eq!(start, 1000);
        assert_eq!(end, Some(1000));
    }

    #[test]
    fn test_resolve_ledger_range_start_only() {
        // start_ledger without end_ledger leaves end_ledger as None (uses latest ledger as upper bound)
        let (start, end) = resolve_ledger_range(Some(1000), None, 5000).unwrap();
        assert_eq!(start, 1000);
        assert_eq!(end, None);
    }

    #[test]
    fn test_resolve_ledger_range_end_only() {
        // end_ledger without start_ledger computes start from end.saturating_sub(1000).max(1)
        let (start, end) = resolve_ledger_range(None, Some(2500), 5000).unwrap();
        assert_eq!(start, 1500);
        assert_eq!(end, Some(2500));

        let (start, end) = resolve_ledger_range(None, Some(500), 5000).unwrap();
        assert_eq!(start, 1);
        assert_eq!(end, Some(500));
    }

    #[test]
    fn test_resolve_ledger_range_rejects_inverted() {
        let err = resolve_ledger_range(Some(5000), Some(1000), 10000).unwrap_err();
        match err {
            RpcError::Rpc(msg) => {
                assert!(
                    msg.contains("start ledger (5000) cannot be greater than end ledger (1000)")
                );
            }
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn test_resolve_ledger_range_rejects_end_zero() {
        let err = resolve_ledger_range(None, Some(0), 10000).unwrap_err();
        match err {
            RpcError::Rpc(msg) => {
                assert!(msg.contains("start ledger (1) cannot be greater than end ledger (0)"));
            }
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn test_get_events_request_serialization_with_end_ledger() {
        let req = GetEventsRequest {
            start_ledger: Some(1000),
            end_ledger: Some(2000),
            pagination: None,
            filters: vec![EventFilter {
                filter_type: "contract".to_string(),
                contract_ids: vec![
                    "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
                ],
                topics: None,
            }],
        };

        let json = serde_json::to_string(&req).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(value["startLedger"], 1000);
        assert_eq!(value["endLedger"], 2000);
        assert_eq!(value["filters"][0]["type"], "contract");
        assert_eq!(
            value["filters"][0]["contractIds"][0],
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW"
        );
    }

    #[test]
    fn test_get_events_request_serialization_omits_none_end_ledger() {
        let req = GetEventsRequest {
            start_ledger: Some(1000),
            end_ledger: None,
            pagination: None,
            filters: vec![EventFilter {
                filter_type: "contract".to_string(),
                contract_ids: vec![
                    "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
                ],
                topics: None,
            }],
        };

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"startLedger\":1000"));
        assert!(!json.contains("endLedger"));

        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["startLedger"], 1000);
        assert!(value.get("endLedger").is_none());
    }

    #[test]
    fn test_event_filter_omits_topics_when_absent() {
        let filter = EventFilter {
            filter_type: "contract".to_string(),
            contract_ids: vec![
                "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
            ],
            topics: None,
        };
        // Byte-identical to the pre-`topics` wire format.
        assert_eq!(
            serde_json::to_string(&filter).unwrap(),
            r#"{"type":"contract","contractIds":["CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW"]}"#
        );
    }

    #[test]
    fn test_event_filter_serializes_topics_when_present() {
        let filter = EventFilter {
            filter_type: "contract".to_string(),
            contract_ids: vec![
                "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
            ],
            topics: Some(vec![first_topic_filter("AAAADwAAAAhUcmFuc2Zlcg==")]),
        };
        let value = serde_json::to_value(&filter).unwrap();
        assert_eq!(
            value["topics"],
            serde_json::json!([["AAAADwAAAAhUcmFuc2Zlcg==", "**"]])
        );
        assert_eq!(value["type"], "contract");

        // Round-trips, and a filter without `topics` deserializes to `None`.
        let back: EventFilter = serde_json::from_value(value).unwrap();
        assert_eq!(back, filter);
        let legacy: EventFilter =
            serde_json::from_str(r#"{"type":"contract","contractIds":[]}"#).unwrap();
        assert_eq!(legacy.topics, None);
    }

    #[test]
    fn test_event_filter_constructors() {
        let id = "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW";
        let plain = EventFilter::contract([id]);
        assert_eq!(plain.filter_type, "contract");
        assert_eq!(plain.contract_ids, vec![id.to_string()]);
        assert_eq!(plain.topics, None);

        let filtered = EventFilter::contract([id]).with_topics(vec![first_topic_filter("AAAA")]);
        assert_eq!(
            filtered.topics,
            Some(vec![vec!["AAAA".to_string(), "**".to_string()]])
        );
    }

    #[test]
    fn test_first_topic_filter_matches_any_trailing_topics() {
        assert_eq!(
            first_topic_filter("AAAA"),
            vec!["AAAA".to_string(), TOPIC_WILDCARD_REST.to_string()]
        );
    }

    #[tokio::test]
    async fn test_get_contract_events_rejects_inverted_range_before_network() {
        let client = SorobanRpcClient::new("http://127.0.0.1:9999");
        let result = get_contract_events(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(5000),
            Some(1000),
        )
        .await;

        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => {
                assert!(
                    msg.contains("start ledger (5000) cannot be greater than end ledger (1000)")
                );
            }
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_get_contract_events_rejects_u32_max_end_ledger_overflow() {
        let client = SorobanRpcClient::new("http://127.0.0.1:9999");
        let result = get_contract_events(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(1000),
            Some(u32::MAX),
        )
        .await;

        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => {
                assert!(msg.contains("exceeds maximum supported ledger sequence"));
            }
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn test_get_events_request_serialization_omits_pagination_when_absent() {
        let req = GetEventsRequest {
            start_ledger: Some(1000),
            end_ledger: Some(2000),
            filters: vec![EventFilter {
                filter_type: "contract".to_string(),
                contract_ids: vec![
                    "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
                ],
                topics: None,
            }],
            pagination: None,
        };
        // Byte-identical to the pre-pagination wire format.
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"startLedger":1000,"endLedger":2000,"filters":[{"type":"contract","contractIds":["CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW"]}]}"#
        );
    }

    #[test]
    fn test_get_events_request_serialization_with_pagination() {
        let req = GetEventsRequest {
            start_ledger: None,
            end_ledger: None,
            filters: vec![EventFilter {
                filter_type: "contract".to_string(),
                contract_ids: vec![
                    "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW".to_string()
                ],
                topics: None,
            }],
            pagination: Some(GetEventsPagination {
                cursor: Some("abc123".to_string()),
                limit: Some(25),
            }),
        };
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(
            value["pagination"],
            serde_json::json!({"cursor": "abc123", "limit": 25})
        );
        // A cursor-only request omits the ledger range on the wire.
        assert!(value.get("startLedger").is_none());
        assert!(value.get("endLedger").is_none());
    }

    #[test]
    fn test_get_events_response_deserializes_cursor_and_latest_ledger() {
        let response: GetEventsResponse = serde_json::from_str(
            r#"{"events":[{"ledger":100,"contractId":"C","topic":[],"value":"AAAA"}],"cursor":"next","latestLedger":500}"#,
        )
        .unwrap();
        assert_eq!(response.events.len(), 1);
        assert_eq!(response.cursor.as_deref(), Some("next"));
        assert_eq!(response.latest_ledger, Some(500));

        // A legacy response without cursor/latestLedger still parses.
        let legacy: GetEventsResponse = serde_json::from_str(r#"{"events":[]}"#).unwrap();
        assert_eq!(legacy.cursor, None);
        assert_eq!(legacy.latest_ledger, None);
    }

    /// Full-field `getEvents` payload in the documented protocol shape
    /// (developers.stellar.org getEvents): every per-event and
    /// response-level field present. Committed as a fixture so the decode
    /// surface is pinned without any network access in tests.
    const GETEVENTS_FIXTURE: &str = include_str!("../tests/fixtures/getevents-response.json");

    #[test]
    fn test_get_events_full_field_payload_decodes_every_field() {
        let response: GetEventsResponse = serde_json::from_str(GETEVENTS_FIXTURE).unwrap();

        // Response-level fields are all reachable.
        assert_eq!(response.latest_ledger, Some(2500));
        assert_eq!(response.oldest_ledger, Some(1000));
        assert_eq!(
            response.latest_ledger_close_time.as_deref(),
            Some("1767225605")
        );
        assert_eq!(
            response.oldest_ledger_close_time.as_deref(),
            Some("1767218105")
        );
        assert_eq!(response.cursor.as_deref(), Some("2000-1"));

        // Per-event fields survive the mapping onto the public type.
        assert_eq!(response.events.len(), 1);
        let event = ContractEvent::from(response.events.into_iter().next().unwrap());
        assert_eq!(
            event.contract_id,
            "CCVVW7N4R3KNY72QJQKQY3T753C2H34E6XJIVJQOQSQE3C3M3U72QJQK"
        );
        assert_eq!(event.ledger, Some(2000));
        assert_eq!(event.topics, vec!["AAAAAwAAACo=", "AAAAAwAAAAc="]);
        assert_eq!(event.value.as_deref(), Some("AAAAAwAAACo="));
        assert_eq!(event.event_type.as_deref(), Some("contract"));
        assert_eq!(event.id.as_deref(), Some("0000000008589934592-0000000001"));
        assert_eq!(
            event.tx_hash.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            event.ledger_closed_at.as_deref(),
            Some("2026-01-01T00:00:05Z")
        );
        assert_eq!(event.transaction_index, Some(3));
        assert_eq!(event.operation_index, Some(1));
        assert_eq!(event.in_successful_contract_call, Some(true));

        // The JSON `sdkt events --format json` renders reports the new
        // fields alongside the original four, under their existing names.
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json["contract_id"],
            "CCVVW7N4R3KNY72QJQKQY3T753C2H34E6XJIVJQOQSQE3C3M3U72QJQK"
        );
        assert_eq!(json["ledger"], 2000);
        assert_eq!(json["type"], "contract");
        assert_eq!(json["id"], "0000000008589934592-0000000001");
        assert_eq!(
            json["tx_hash"],
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(json["ledger_closed_at"], "2026-01-01T00:00:05Z");
        assert_eq!(json["transaction_index"], 3);
        assert_eq!(json["operation_index"], 1);
        assert_eq!(json["in_successful_contract_call"], true);
    }

    #[test]
    fn test_get_events_minimal_payload_decodes_with_absent_fields_none() {
        // A node that returns only the original four per-event fields (and
        // no response-level metadata) still decodes; absent fields are None.
        let response: GetEventsResponse = serde_json::from_str(
            r#"{"events":[{"ledger":100,"contractId":"C","topic":[],"value":"AAAA"}]}"#,
        )
        .unwrap();
        assert_eq!(response.latest_ledger, None);
        assert_eq!(response.oldest_ledger, None);
        assert_eq!(response.latest_ledger_close_time, None);
        assert_eq!(response.oldest_ledger_close_time, None);
        assert_eq!(response.cursor, None);

        let event = ContractEvent::from(response.events.into_iter().next().unwrap());
        assert_eq!(event.event_type, None);
        assert_eq!(event.id, None);
        assert_eq!(event.tx_hash, None);
        assert_eq!(event.ledger_closed_at, None);
        assert_eq!(event.transaction_index, None);
        assert_eq!(event.operation_index, None);
        assert_eq!(event.in_successful_contract_call, None);

        // Absent fields are omitted from the rendered JSON, so output for a
        // minimal node is byte-identical to the pre-existing shape.
        let json = serde_json::to_value(&event).unwrap();
        let keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 4);
        assert!(json.get("contract_id").is_some());
        assert!(json.get("ledger").is_some());
        assert!(json.get("topics").is_some());
        assert!(json.get("value").is_some());
    }

    #[test]
    fn test_get_events_unknown_future_fields_do_not_fail_decode() {
        let response: GetEventsResponse = serde_json::from_str(
            r#"{"events":[{"ledger":100,"contractId":"C","topic":[],"value":"AAAA","futureField":{"nested":true}}],"futureResponseField":42}"#,
        )
        .unwrap();
        assert_eq!(response.events.len(), 1);
    }

    #[test]
    fn test_validate_pagination_request_rejects_cursor_with_start_ledger() {
        let pagination = GetEventsPagination::with_cursor("abc");
        let err = validate_pagination_request(Some(100), None, Some(&pagination)).unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("cannot be combined"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }

        // A cursor alone, a cursor with an end ledger (a client-side-only
        // bound, never sent on the wire), and no pagination at all are fine.
        assert!(validate_pagination_request(None, None, Some(&pagination)).is_ok());
        assert!(validate_pagination_request(None, Some(200), Some(&pagination)).is_ok());
        assert!(validate_pagination_request(Some(100), Some(200), None).is_ok());
    }

    #[test]
    fn test_validate_pagination_request_rejects_zero_limit() {
        let pagination = GetEventsPagination::with_limit(0);
        let err = validate_pagination_request(None, None, Some(&pagination)).unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("at least 1"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    /// Minimal async JSON-RPC mock for the paging tests. `getLatestLedger`
    /// reports sequence 500. `getEvents` answers by the `pagination.cursor`
    /// in the request:
    /// - no cursor: 1 event (ledger 100), cursor "page-2", latestLedger 500
    /// - "page-2": 1 event (ledger 200), cursor "page-3", latestLedger 500
    /// - "page-3": 1 event (ledger 201), no cursor, latestLedger 500
    /// - "loop": 1 event (ledger 100), cursor "loop", latestLedger 500
    /// - "beyond": 1 event (ledger 999, past latestLedger 500), cursor "page-2"
    /// - "cap-N": 1 event (ledger 100), cursor "cap-{N+1}" (always advances)
    /// - "empty-1": no events, cursor "empty-2" (exhausted window)
    /// - "edge-2": one event (ledger 12000), no cursor (the match just
    ///   past a 10,000-ledger window starting at 2000)
    /// - "tip-stuck": no events, same cursor "tip-stuck" (checkpoint
    ///   already at the node tip)
    /// - "cyc-a": one event (ledger 100), cursor "cyc-b"; "cyc-b": one
    ///   event (ledger 101), cursor "cyc-a" (a two-cursor cycle)
    /// - fresh query with `startLedger` 300: no events, cursor "scan-2"
    ///   (the 300..400 window is shorter than one 10,000-ledger scan
    ///   window, so the empty page is terminal)
    /// - fresh query with `startLedger` 1000: no events, cursor "scan-2";
    ///   "scan-2": no events, cursor "scan-3"; "scan-3": one event
    ///   (ledger 300), no cursor (two empty pages before the 25,000
    ///   boundary, so both are followed)
    async fn spawn_mock_paged_events_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const CONTRACT: &str = "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW";

        fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack
                .windows(needle.len())
                .position(|window| window == needle)
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                                for line in headers.lines() {
                                    if let Some((key, value)) = line.split_once(':') {
                                        if key.trim().eq_ignore_ascii_case("content-length") {
                                            content_length = value.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_length {
                                break;
                            }
                        }
                    }
                    let Some(end) = header_end else { return };
                    let body = String::from_utf8_lossy(&buf[end..]).to_string();
                    let request: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or_default();
                    let method = request["method"].as_str().unwrap_or("");
                    let resp_body = if method == "getLatestLedger" {
                        r#"{"jsonrpc":"2.0","id":1,"result":{"id":"mock","protocolVersion":22,"sequence":500}}"#
                            .to_string()
                    } else if method == "getEvents" {
                        let cursor = request["params"]["pagination"]["cursor"]
                            .as_str()
                            .unwrap_or("");
                        let start_ledger = request["params"]["startLedger"].as_u64();
                        let event_json = |ledger: u32| {
                            format!(
                                r#"{{"ledger":{ledger},"contractId":"{CONTRACT}","topic":[],"value":"AAAA"}}"#
                            )
                        };
                        // Each arm returns (events JSON fragment, cursor JSON).
                        // Fresh queries (no cursor) key on the requested
                        // start ledger; resumed queries key on the cursor.
                        let (events_json, cursor_json) = if cursor.is_empty() {
                            match start_ledger {
                                // The first scan window holds no matching event.
                                Some(300) | Some(1000) => {
                                    (String::new(), r#""scan-2""#.to_string())
                                }
                                // Window 2000..11999 holds no match; the only
                                // match sits at 12000, the first unscanned
                                // ledger of the next window.
                                Some(2000) => (String::new(), r#""edge-2""#.to_string()),
                                _ => (event_json(100), r#""page-2""#.to_string()),
                            }
                        } else {
                            match cursor {
                                "page-2" => (event_json(200), r#""page-3""#.to_string()),
                                "page-3" => (event_json(201), "null".to_string()),
                                "loop" => (event_json(100), r#""loop""#.to_string()),
                                "beyond" => (event_json(999), r#""page-2""#.to_string()),
                                "empty-1" => (String::new(), r#""empty-2""#.to_string()),
                                "scan-2" => (String::new(), r#""scan-3""#.to_string()),
                                "scan-3" => (event_json(300), "null".to_string()),
                                "edge-2" => (event_json(12000), "null".to_string()),
                                "tip-stuck" => (String::new(), r#""tip-stuck""#.to_string()),
                                "cyc-a" => (event_json(100), r#""cyc-b""#.to_string()),
                                "cyc-b" => (event_json(101), r#""cyc-a""#.to_string()),
                                _ if cursor.starts_with("cap-") => {
                                    let n: u32 = cursor[4..].parse().unwrap_or(1);
                                    (event_json(100), format!(r#""cap-{}""#, n + 1))
                                }
                                _ => (event_json(100), r#""page-2""#.to_string()),
                            }
                        };
                        format!(
                            r#"{{"jsonrpc":"2.0","id":1,"result":{{"events":[{events_json}],"cursor":{cursor_json},"latestLedger":500}}}}"#
                        )
                    } else {
                        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#
                            .to_string()
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                });
            }
        });
        url
    }

    /// Mock for the stale-tip regression: `getLatestLedger` reports 11000
    /// (so a fresh query with no bounds resolves start=10000), but the
    /// `getEvents` responses report a node at 21000. The first page is
    /// empty with cursor "tip-2" (the scan reached only 19999); the
    /// second page holds the match at 20500.
    async fn spawn_mock_tip_advance_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const CONTRACT: &str = "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW";

        fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack
                .windows(needle.len())
                .position(|window| window == needle)
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                                for line in headers.lines() {
                                    if let Some((key, value)) = line.split_once(':') {
                                        if key.trim().eq_ignore_ascii_case("content-length") {
                                            content_length = value.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_length {
                                break;
                            }
                        }
                    }
                    let Some(end) = header_end else { return };
                    let body = String::from_utf8_lossy(&buf[end..]).to_string();
                    let request: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or_default();
                    let method = request["method"].as_str().unwrap_or("");
                    let resp_body = if method == "getLatestLedger" {
                        r#"{"jsonrpc":"2.0","id":1,"result":{"id":"mock","protocolVersion":22,"sequence":11000}}"#
                            .to_string()
                    } else if method == "getEvents" {
                        let cursor = request["params"]["pagination"]["cursor"]
                            .as_str()
                            .unwrap_or("");
                        let event_json = |ledger: u32| {
                            format!(
                                r#"{{"ledger":{ledger},"contractId":"{CONTRACT}","topic":[],"value":"AAAA"}}"#
                            )
                        };
                        let (events_json, cursor_json) = if cursor == "tip-2" {
                            (event_json(20500), "null".to_string())
                        } else {
                            (String::new(), r#""tip-2""#.to_string())
                        };
                        format!(
                            r#"{{"jsonrpc":"2.0","id":1,"result":{{"events":[{events_json}],"cursor":{cursor_json},"latestLedger":21000}}}}"#
                        )
                    } else {
                        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#
                            .to_string()
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn test_get_contract_events_page_returns_next_cursor() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let page = get_contract_events_page(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(100),
            Some(200),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].ledger, Some(100));
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
        assert_eq!(page.latest_ledger, Some(500));
        assert_eq!(page.pages_fetched, 1);
    }

    #[tokio::test]
    async fn test_get_contract_events_page_applies_end_bound_to_resumed_query() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        // Resuming from "page-2" returns one event at ledger 200. With an
        // end bound of 150 the event is past the bound: it is dropped and
        // the continuation cursor is suppressed (later pages can only be
        // further past the bound).
        let page = get_contract_events_page(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            Some(150),
            None,
            Some(GetEventsPagination::with_cursor("page-2")),
        )
        .await
        .unwrap();
        assert_eq!(page.events.len(), 0);
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.pages_fetched, 1);

        // With an end bound of 250 the same event is in range and the
        // cursor is kept.
        let page = get_contract_events_page(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            Some(250),
            None,
            Some(GetEventsPagination::with_cursor("page-2")),
        )
        .await
        .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].ledger, Some(200));
        assert_eq!(page.next_cursor.as_deref(), Some("page-3"));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_follows_cursor() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(100),
            Some(200),
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 2);
        assert_eq!(
            paged
                .events
                .iter()
                .map(|event| event.ledger)
                .collect::<Vec<_>>(),
            vec![Some(100), Some(200)]
        );
        // The third page returns an event at ledger 201, past the end
        // bound of 200: it is fetched, dropped, and the loop stops, so the
        // pagination is complete within the bound.
        assert_eq!(paged.pages_fetched, 3);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(500));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_enforces_end_ledger_bound() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        // The reported repro: start=100, end=200, limit=1. The first page
        // carries endLedger=201; the cursor-only follow-ups do not, so the
        // bound must be enforced client-side.
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(100),
            Some(200),
            None,
            PaginationOptions {
                cursor: None,
                limit: Some(1),
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        // Before the bound (100), exactly at it (200), and past it (201,
        // fetched then dropped): only the first two survive.
        assert_eq!(
            paged
                .events
                .iter()
                .map(|event| event.ledger)
                .collect::<Vec<_>>(),
            vec![Some(100), Some(200)]
        );
        assert_eq!(paged.pages_fetched, 3);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(500));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_stops_at_page_cap() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("cap-1".to_string()),
                limit: None,
                max_pages: 3,
            },
        )
        .await
        .unwrap();
        // The mock advances the cursor on every page (cap-1 -> cap-2 ->
        // cap-3 -> cap-4); the cap must stop the loop.
        assert_eq!(paged.events.len(), 3);
        assert_eq!(paged.pages_fetched, 3);
        assert_eq!(paged.next_cursor.as_deref(), Some("cap-4"));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_rejects_non_advancing_cursor() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let result = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("loop".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await;
        // The mock returns the same cursor and the same event forever;
        // following it would replay the page until the cap. Fail instead,
        // before appending the replayed page.
        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("did not advance"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    // Regression: the resolved start must be carried from resolution
    // time, not re-derived from a newer response tip. getLatestLedger
    // reports 11000 (start 10000) but the getEvents responses report a
    // node at 21000; the empty first page confirms a scan only through
    // 19999, so the match at 20500 must still be found on the next page.
    #[tokio::test]
    async fn test_get_contract_events_paginated_carries_resolved_start() {
        let url = spawn_mock_tip_advance_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 1);
        assert_eq!(paged.events[0].ledger, Some(20500));
        assert_eq!(paged.pages_fetched, 2);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(21000));
    }

    // Regression: the first scan window (2000..11999) holds no match and
    // the only match sits at 12000, the first unscanned ledger. The old
    // frontier arithmetic counted 12000 as complete and stopped after
    // one page; the loop must follow the cursor and find the match.
    #[tokio::test]
    async fn test_get_contract_events_paginated_does_not_skip_first_unscanned_ledger() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(2000),
            Some(12000),
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 1);
        assert_eq!(paged.events[0].ledger, Some(12000));
        assert_eq!(paged.pages_fetched, 2);
        assert_eq!(paged.next_cursor, None);

        // The exact-boundary case is complete after one window: with end
        // 11999 the same empty first page is terminal.
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(2000),
            Some(11999),
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 0);
        assert_eq!(paged.pages_fetched, 1);
        assert_eq!(paged.next_cursor, None);
    }

    // Resuming from a checkpoint already at the node tip returns an empty
    // page with the same cursor. That is a confirmed terminal checkpoint,
    // not a replay: the loop stops cleanly with zero events instead of
    // erroring and making the CLI exit 1. The same holds for a bounded
    // query whose end lies ahead of the tip.
    #[tokio::test]
    async fn test_get_contract_events_paginated_accepts_empty_terminal_response_at_tip() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("tip-stuck".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 0);
        assert_eq!(paged.pages_fetched, 1);
        assert_eq!(paged.next_cursor, None);

        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            Some(5000),
            None,
            PaginationOptions {
                cursor: Some("tip-stuck".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 0);
        assert_eq!(paged.pages_fetched, 1);
        assert_eq!(paged.next_cursor, None);
    }

    // A faulty endpoint cycling A -> B -> A -> B must be rejected before
    // the loop returns duplicate events: adjacent tokens always differ,
    // so the non-advancing check cannot catch it.
    #[tokio::test]
    async fn test_get_contract_events_paginated_rejects_cursor_cycle() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let result = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("cyc-a".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await;
        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("cycle"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    // The old behaviour stopped on any empty page. That is wrong: the RPC
    // scans at most 10,000 ledgers per request, so an empty page before the
    // boundary is a mid-scan gap and its cursor must be followed. An empty
    // page is terminal only when the scan frontier has reached the
    // boundary. A resumed query has no known frontier, so an empty page
    // there is followed too (bounded by the page cap).
    #[tokio::test]
    async fn test_get_contract_events_paginated_stops_on_empty_page_at_boundary() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(300),
            Some(400),
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        // The first window (300..10300) already covers the whole 300..400
        // query, so the empty page is terminal: the loop stops after one
        // page even though the RPC returned a cursor.
        assert_eq!(paged.events.len(), 0);
        assert_eq!(paged.pages_fetched, 1);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(500));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_continues_after_empty_page_before_boundary() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(1000),
            Some(25000),
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        // Frontier after the empty pages: 1000 -> 11000 -> 21000, still
        // short of the 25000 boundary, so both empty pages are followed
        // and the event on the third page is found. (The mock's
        // latestLedger is fixed at 500, so the event ledger is kept small;
        // the test exercises the window arithmetic.)
        assert_eq!(paged.events.len(), 1);
        assert_eq!(paged.events[0].ledger, Some(300));
        assert_eq!(paged.pages_fetched, 3);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(500));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_continues_after_empty_page_with_unknown_frontier() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("empty-1".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        // A resumed query has no known scan frontier, so an empty page
        // cannot be proven terminal: the loop follows the cursor
        // ("empty-2" -> the default arm) instead of silently reporting
        // zero events.
        assert_eq!(paged.events.len(), 3);
        assert_eq!(paged.pages_fetched, 4);
        assert_eq!(paged.next_cursor, None);
        assert_eq!(paged.latest_ledger, Some(500));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_stops_when_latest_ledger_passed() {
        let url = spawn_mock_paged_events_server().await;
        let client = SorobanRpcClient::new(&url);
        let paged = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: Some("beyond".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(paged.events.len(), 1);
        assert_eq!(paged.events[0].ledger, Some(999));
        assert_eq!(paged.pages_fetched, 1);
        assert_eq!(paged.latest_ledger, Some(500));
        // The cursor is still returned so the caller can resume if it chooses.
        assert_eq!(paged.next_cursor.as_deref(), Some("page-2"));
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_rejects_cursor_with_range_before_network() {
        let client = SorobanRpcClient::new("http://127.0.0.1:9999");
        let result = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            Some(100),
            None,
            None,
            PaginationOptions {
                cursor: Some("abc".to_string()),
                limit: None,
                max_pages: 10,
            },
        )
        .await;
        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("cannot be combined"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_get_contract_events_paginated_rejects_zero_page_cap_before_network() {
        let client = SorobanRpcClient::new("http://127.0.0.1:9999");
        let result = get_contract_events_paginated(
            &client,
            "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5CWVMOMG2P3T2YYW",
            None,
            None,
            None,
            PaginationOptions {
                cursor: None,
                limit: None,
                max_pages: 0,
            },
        )
        .await;
        let err = result.unwrap_err();
        match err {
            RpcError::Rpc(msg) => assert!(msg.contains("at least 1"), "{msg}"),
            other => panic!("Unexpected error variant: {other:?}"),
        }
    }
}
