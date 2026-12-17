//! Network fee information retrieval from Soroban RPC.
//!
//! Provides `get_fee_stats` to fetch current network fee metrics, mapping them
//! to the `sdkt-core` fee estimators.

use crate::{RpcError, SorobanRpcClient};
use sdkt_core::{FeeConfig, FeeEstimator, LedgerFeeSample};
use serde::{Deserialize, Deserializer};

/// Query the current network fee stats.
pub async fn get_fee_stats(client: &SorobanRpcClient) -> Result<FeeStats, RpcError> {
    client.request("getFeeStats", ()).await
}

/// Extract valid fee samples from a percentile distribution.
/// Returns up to 7 valid numeric samples (min, p10..p50, mode).
fn parse_distr_to_samples(d: &FeeDistribution) -> Vec<LedgerFeeSample> {
    let keys = [&d.min, &d.p10, &d.p20, &d.p30, &d.p40, &d.p50, &d.mode];
    let mut samples = Vec::with_capacity(keys.len());
    for s in keys {
        if let Ok(val) = s.parse::<u32>() {
            samples.push(LedgerFeeSample { base_fee: val });
        }
    }
    samples
}

/// Parse FeeStats into estimation samples.
/// Priority 1: soroban_inclusion_fee percentiles.
/// Priority 2: inclusion_fee percentiles (fallback).
/// Returns None if no valid data.
fn parse_fee_stats(stats: &FeeStats) -> Option<Vec<LedgerFeeSample>> {
    let samples = parse_distr_to_samples(&stats.soroban_inclusion_fee);
    if !samples.is_empty() && samples.iter().any(|s| s.base_fee > 0) {
        return Some(samples);
    }

    let fallback = parse_distr_to_samples(&stats.inclusion_fee);
    if !fallback.is_empty() {
        return Some(fallback);
    }

    None
}

/// Estimate fees dynamically based on the current network state via RPC.
///
/// This uses `sdkt-core`'s `FeeEstimator` internally, preventing duplication of
/// fee calculation logic. It translates RPC network fees into `LedgerFeeSample`s.
pub async fn estimate_dynamic_fee(
    client: &SorobanRpcClient,
    config: FeeConfig,
) -> Result<(u64, String), RpcError> {
    let (stroops, xlm, _stats) = estimate_dynamic_fee_with_stats(client, config).await?;
    Ok((stroops, xlm))
}

/// Like [`estimate_dynamic_fee`], but also returns the `getFeeStats`
/// response the estimate was derived from, so callers can surface the
/// sample size (`transactionCount` / `ledgerCount`) behind the estimate.
/// This performs the same single RPC request; the estimator arithmetic is
/// identical.
pub async fn estimate_dynamic_fee_with_stats(
    client: &SorobanRpcClient,
    config: FeeConfig,
) -> Result<(u64, String, FeeStats), RpcError> {
    let stats = get_fee_stats(client).await?;

    let samples = match parse_fee_stats(&stats) {
        Some(s) => s,
        None => {
            return Err(RpcError::Rpc(
                "No valid fee data available from network stats".to_string(),
            ))
        }
    };

    let estimator = FeeEstimator::new(config);
    let (stroops, xlm) = estimator
        .estimate(&samples)
        .map_err(|e| RpcError::Config(format!("Fee estimation failed: {e}")))?;

    Ok((stroops, xlm, stats))
}

/// Soroban fee statistics response.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FeeStats {
    pub soroban_inclusion_fee: FeeDistribution,
    pub inclusion_fee: FeeDistribution,
    pub latest_ledger: u32,
}

/// Distribution of fees across the network.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FeeDistribution {
    pub max: String,
    pub min: String,
    pub mode: String,
    pub p10: String,
    pub p20: String,
    pub p30: String,
    pub p40: String,
    pub p50: String,
    pub p60: String,
    pub p70: String,
    pub p80: String,
    pub p90: String,
    pub p95: String,
    pub p99: String,
    /// Number of transactions the distribution was computed from
    /// (`transactionCount`). The protocol delivers this as a string;
    /// a JSON number is also accepted. `None` when the payload omits it.
    #[serde(default, deserialize_with = "de_opt_count_string")]
    pub transaction_count: Option<String>,
    /// Number of ledgers the distribution covers (`ledgerCount`).
    /// The protocol delivers this as a number; a numeric string is also
    /// accepted. `None` when the payload omits it.
    #[serde(default, deserialize_with = "de_opt_count_u64")]
    pub ledger_count: Option<u64>,
}

/// Deserialize an optional count delivered as a string or a number,
/// preserving it as a string (the protocol's `transactionCount` shape).
fn de_opt_count_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrNumber {
        String(String),
        Number(u64),
    }
    Ok(
        Option::<StringOrNumber>::deserialize(deserializer)?.map(|v| match v {
            StringOrNumber::String(s) => s,
            StringOrNumber::Number(n) => n.to_string(),
        }),
    )
}

/// Deserialize an optional count delivered as a number or a numeric
/// string (the protocol's `ledgerCount` shape).
fn de_opt_count_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrString {
        Number(u64),
        String(String),
    }
    match Option::<NumberOrString>::deserialize(deserializer)? {
        Some(NumberOrString::Number(n)) => Ok(Some(n)),
        Some(NumberOrString::String(s)) => {
            s.parse::<u64>().map(Some).map_err(serde::de::Error::custom)
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_valid_distribution() -> FeeDistribution {
        FeeDistribution {
            max: "1000".to_string(),
            min: "100".to_string(),
            mode: "150".to_string(),
            p10: "110".to_string(),
            p20: "120".to_string(),
            p30: "130".to_string(),
            p40: "140".to_string(),
            p50: "150".to_string(),
            p60: "160".to_string(),
            p70: "170".to_string(),
            p80: "180".to_string(),
            p90: "190".to_string(),
            p95: "195".to_string(),
            p99: "199".to_string(),
            transaction_count: Some("535".to_string()),
            ledger_count: Some(50),
        }
    }

    #[test]
    fn test_valid_parse() {
        let stats = FeeStats {
            soroban_inclusion_fee: mock_valid_distribution(),
            inclusion_fee: mock_valid_distribution(),
            latest_ledger: 100,
        };
        let samples = parse_fee_stats(&stats).unwrap();
        assert_eq!(samples.len(), 7);
        assert_eq!(samples[0].base_fee, 100); // min
        assert_eq!(samples[5].base_fee, 150); // p50
    }

    #[test]
    fn test_malformed_values_are_skipped() {
        let mut valid = mock_valid_distribution();
        valid.p50 = "bad_num".to_string();
        let stats = FeeStats {
            soroban_inclusion_fee: valid,
            inclusion_fee: mock_valid_distribution(),
            latest_ledger: 100,
        };
        let samples = parse_fee_stats(&stats).unwrap();
        assert_eq!(samples.len(), 6);
    }

    #[test]
    fn test_all_zero_primary_uses_fallback() {
        let zero_distr = FeeDistribution {
            max: "0".to_string(),
            min: "0".to_string(),
            mode: "0".to_string(),
            p10: "0".to_string(),
            p20: "0".to_string(),
            p30: "0".to_string(),
            p40: "0".to_string(),
            p50: "0".to_string(),
            p60: "0".to_string(),
            p70: "0".to_string(),
            p80: "0".to_string(),
            p90: "0".to_string(),
            p95: "0".to_string(),
            p99: "0".to_string(),
            transaction_count: None,
            ledger_count: None,
        };
        let stats = FeeStats {
            soroban_inclusion_fee: zero_distr,
            inclusion_fee: mock_valid_distribution(),
            latest_ledger: 100,
        };
        let samples = parse_fee_stats(&stats).unwrap();
        assert_eq!(samples.len(), 7);
        // fallback fee distribution got parsed, meaning some are > 0
        assert!(samples.iter().any(|s| s.base_fee > 0));
    }

    #[test]
    fn test_both_all_zero_gives_some_zero_samples() {
        let zero_distr = FeeDistribution {
            max: "0".to_string(),
            min: "0".to_string(),
            mode: "0".to_string(),
            p10: "0".to_string(),
            p20: "0".to_string(),
            p30: "0".to_string(),
            p40: "0".to_string(),
            p50: "0".to_string(),
            p60: "0".to_string(),
            p70: "0".to_string(),
            p80: "0".to_string(),
            p90: "0".to_string(),
            p95: "0".to_string(),
            p99: "0".to_string(),
            transaction_count: None,
            ledger_count: None,
        };
        let stats = FeeStats {
            soroban_inclusion_fee: zero_distr.clone(),
            inclusion_fee: zero_distr,
            latest_ledger: 100,
        };
        let samples = parse_fee_stats(&stats).unwrap();
        assert!(samples.iter().all(|s| s.base_fee == 0));
    }

    #[test]
    fn test_all_malformed_gives_none() {
        let bad_distr = FeeDistribution {
            max: "aaa".to_string(),
            min: "bbb".to_string(),
            mode: "ccc".to_string(),
            p10: "".to_string(),
            p20: "".to_string(),
            p30: "".to_string(),
            p40: "".to_string(),
            p50: "".to_string(),
            p60: "".to_string(),
            p70: "".to_string(),
            p80: "".to_string(),
            p90: "".to_string(),
            p95: "".to_string(),
            p99: "zzz".to_string(),
            transaction_count: None,
            ledger_count: None,
        };
        let stats = FeeStats {
            soroban_inclusion_fee: bad_distr.clone(),
            inclusion_fee: bad_distr,
            latest_ledger: 100,
        };
        assert!(parse_fee_stats(&stats).is_none());
    }

    #[test]
    fn test_captured_payload_decodes_sample_sizes() {
        // Fixture shape/values follow the captured getFeeStats example in
        // issue #302 (transactionCount as string, ledgerCount as number).
        let payload = include_str!("../tests/fixtures/get_fee_stats.json");
        let stats: FeeStats = serde_json::from_str(payload).unwrap();
        assert_eq!(
            stats.soroban_inclusion_fee.transaction_count.as_deref(),
            Some("535")
        );
        assert_eq!(stats.soroban_inclusion_fee.ledger_count, Some(50));
        assert_eq!(stats.inclusion_fee.transaction_count.as_deref(), Some("87"));
        assert_eq!(stats.inclusion_fee.ledger_count, Some(10));
        // Estimator samples are unchanged by the added fields.
        let samples = parse_fee_stats(&stats).unwrap();
        assert_eq!(samples.len(), 7);
        assert_eq!(samples[0].base_fee, 100);
        assert_eq!(samples[5].base_fee, 150);
    }

    #[test]
    fn test_payload_without_counts_still_decodes() {
        let payload = r#"{"sorobanInclusionFee":{"max":"1","min":"1","mode":"1","p10":"1","p20":"1","p30":"1","p40":"1","p50":"1","p60":"1","p70":"1","p80":"1","p90":"1","p95":"1","p99":"1"},"inclusionFee":{"max":"1","min":"1","mode":"1","p10":"1","p20":"1","p30":"1","p40":"1","p50":"1","p60":"1","p70":"1","p80":"1","p90":"1","p95":"1","p99":"1"},"latestLedger":1}"#;
        let stats: FeeStats = serde_json::from_str(payload).unwrap();
        assert_eq!(stats.soroban_inclusion_fee.transaction_count, None);
        assert_eq!(stats.soroban_inclusion_fee.ledger_count, None);
        assert_eq!(stats.inclusion_fee.transaction_count, None);
        assert_eq!(stats.inclusion_fee.ledger_count, None);
    }

    #[test]
    fn test_counts_accept_swapped_string_and_number() {
        let payload = r#"{"sorobanInclusionFee":{"max":"1","min":"1","mode":"1","p10":"1","p20":"1","p30":"1","p40":"1","p50":"1","p60":"1","p70":"1","p80":"1","p90":"1","p95":"1","p99":"1","transactionCount":42,"ledgerCount":"7"},"inclusionFee":{"max":"1","min":"1","mode":"1","p10":"1","p20":"1","p30":"1","p40":"1","p50":"1","p60":"1","p70":"1","p80":"1","p90":"1","p95":"1","p99":"1"},"latestLedger":1}"#;
        let stats: FeeStats = serde_json::from_str(payload).unwrap();
        assert_eq!(
            stats.soroban_inclusion_fee.transaction_count.as_deref(),
            Some("42")
        );
        assert_eq!(stats.soroban_inclusion_fee.ledger_count, Some(7));
    }
}
