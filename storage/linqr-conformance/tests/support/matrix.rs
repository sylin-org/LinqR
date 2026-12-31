//! Repository tests only. The published matrix never decides what the engine supports.
use linqr_conformance::{CapabilityTag, MANDATORY_BASELINE_CAPABILITIES, TckReport};
use std::collections::BTreeMap;

pub const MATRIX: &str = include_str!("../../../../docs/PROVIDERS.md");

const HEADERS: [&str; 11] = [
    "Capability",
    "Mandatory",
    "Managed SQLite",
    "SQLx SQLite",
    "PostgreSQL",
    "PostgreSQL + `pgvector`",
    "`linqr-jsondoc`",
    "`linqr-mongodb` (live)",
    "`linqr-parquet`",
    "`linqr-redb`",
    "`linqr-qdrant` (live)",
];

pub fn check(report: &TckReport) {
    compare(report, MATRIX).unwrap_or_else(|why| panic!("{}: {why}", report.driver_name));
}

fn cells(line: &str) -> Vec<&str> {
    line.trim_matches('|').split('|').map(str::trim).collect()
}

// These qualifications are independently reviewed. Stripping them changes
// the claim even when the observed pass/refusal bit is unchanged.
fn claim(tag: CapabilityTag, verified: bool, profile: &str) -> &'static str {
    use CapabilityTag::*;
    let mongo = profile == "`linqr-mongodb` (live)";
    match (tag, verified) {
        (NonFiniteFloatGuard, true) => "verified by rejecting the value",
        (NulInText, true)
            if matches!(
                profile,
                "Managed SQLite" | "SQLx SQLite" | "PostgreSQL" | "PostgreSQL + `pgvector`"
            ) =>
        {
            "verified by rejecting the value"
        }
        (NulInText, true) => "verified by executing it",
        (AnalyticWindow, true) if mongo => "verified (single-key `rank`/`dense_rank`)",
        (CaseFold, false) if mongo => "refused: `$toLower`/`$toUpper` fold ASCII only",
        (BytesOrder, false) if mongo => "refused: the server orders binary data by length first",
        (SubMillisecondTimestamps, false) if mongo => "refused: a BSON date holds milliseconds",
        (_, true) => "verified",
        (_, false) => "refused",
    }
}

pub fn compare(report: &TckReport, document: &str) -> Result<(), String> {
    if report.local_budget.is_some() {
        return Err("a budgeted run cannot certify native capabilities".into());
    }
    if !report.is_compliant() {
        return Err("failed, incomplete or inconsistent certification".into());
    }
    let profile = match report.driver_name {
        "linqr-sqlite" => "Managed SQLite",
        "linqr-sqlx (SQLite)" => "SQLx SQLite",
        "linqr-sqlx (postgres)" => "PostgreSQL",
        "linqr-sqlx (PostgreSQL + pgvector)" => "PostgreSQL + `pgvector`",
        "linqr-jsondoc" => "`linqr-jsondoc`",
        "linqr-mongodb" | "linqr-mongodb (async)" => "`linqr-mongodb` (live)",
        "linqr-parquet" => "`linqr-parquet`",
        "linqr-redb" => "`linqr-redb`",
        "linqr-qdrant" => "`linqr-qdrant` (live)",
        other => return Err(format!("unknown profile {other}")),
    };
    let mut lines = document
        .lines()
        .skip_while(|s| !s.starts_with("| Capability |"));
    let header = cells(lines.next().ok_or("missing provider matrix")?);
    if header != HEADERS {
        return Err(format!("unexpected matrix columns {header:?}"));
    }
    let column = header
        .iter()
        .position(|s| *s == profile)
        .ok_or("missing profile")?;
    let mut inventory: BTreeMap<_, _> = CapabilityTag::ALL
        .iter()
        .map(|&t| (format!("`{t:?}`"), t))
        .collect();
    for line in lines.skip(1).take_while(|s| s.starts_with('|')) {
        let row = cells(line);
        if row.len() != header.len() {
            return Err(format!("invalid matrix row {line}"));
        }
        let tag = inventory
            .remove(row[0])
            .ok_or_else(|| format!("unknown or repeated {}", row[0]))?;
        let mandatory = if MANDATORY_BASELINE_CAPABILITIES.contains(&tag) {
            "yes"
        } else {
            ""
        };
        if row[1] != mandatory {
            return Err(format!("incorrect mandatory flag for {tag:?}"));
        }
        let expected = claim(tag, report.verified_capabilities.contains(&tag), profile);
        if row[column] != expected {
            return Err(format!(
                "{tag:?} expected {expected}, found {}",
                row[column]
            ));
        }
    }
    if !inventory.is_empty() {
        return Err(format!("missing capabilities {inventory:?}"));
    }
    Ok(())
}
