//! Static security analysis types for Soroban contracts.
//!
//! These types are serializable so the CLI can emit them as JSON (the
//! `AuditReport` is the stable output contract for `sdkt audit`).

use serde::{Deserialize, Serialize};

/// Severity of a finding. Ordered most-to-least severe for reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Critical,
    #[default]
    Warning,
    Info,
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
            Severity::Info => "info",
        };
        f.pad(s)
    }
}

/// Metadata describing an available audit rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleInfo {
    /// Stable rule identifier, e.g. `AUTH-001`.
    pub id: String,
    /// Severity emitted by this rule.
    pub severity: Severity,
    /// Human-readable description of what the rule checks.
    pub description: String,
}

/// A single audit finding produced by a rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Stable rule identifier, e.g. `AUTH-001`.
    pub rule_id: String,
    pub severity: Severity,
    pub message: String,
    /// Originating source file for multi-file audits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Optional human-readable location (function name, or `fn:binding`).
    pub location: Option<String>,
    /// 1-based start line of the flagged function, when known (built-in
    /// scanner findings). Serialized only when present so existing JSON
    /// consumers and fixtures are unaffected; absent in old JSON parses as
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// Aggregate counts by severity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AuditSummary {
    pub critical: usize,
    pub warning: usize,
    pub info: usize,
    pub total: usize,
}

/// The full result of an audit run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AuditReport {
    pub findings: Vec<Finding>,
    pub summary: AuditSummary,
}

impl AuditReport {
    /// Append a finding and update the severity counters.
    pub fn add(&mut self, f: Finding) {
        match f.severity {
            Severity::Critical => self.summary.critical += 1,
            Severity::Warning => self.summary.warning += 1,
            Severity::Info => self.summary.info += 1,
        }
        self.summary.total += 1;
        self.findings.push(f);
    }

    /// True when no findings were produced.
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(line: Option<usize>) -> Finding {
        Finding {
            rule_id: "AUTH-001".to_string(),
            severity: Severity::Critical,
            message: "msg".to_string(),
            file: None,
            location: Some("mint".to_string()),
            line,
        }
    }

    #[test]
    fn finding_without_line_omits_line_field_in_json() {
        let json = serde_json::to_string(&finding(None)).unwrap();
        assert!(!json.contains("\"line\""), "no line key expected: {json}");
    }

    #[test]
    fn finding_with_line_serializes_line_field() {
        let json = serde_json::to_string(&finding(Some(7))).unwrap();
        assert!(json.contains("\"line\":7"), "line field expected: {json}");
    }

    #[test]
    fn legacy_finding_json_without_line_still_parses() {
        // Shape emitted before the line field existed.
        let legacy =
            r#"{"rule_id":"AUTH-001","severity":"critical","message":"msg","location":"mint"}"#;
        let parsed: Finding = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.line, None);
        assert_eq!(parsed.location.as_deref(), Some("mint"));
    }
}
