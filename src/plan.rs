//! The serializable, read-only `OrganizationPlan` — what `organize.propose`
//! returns and what `organize.apply` consumes (after the panel curates it).
//!
//! A plan is pure data: a list of [`PlanOp`] (Mkdir / Move / Rename) and
//! [`RemovalCandidate`]s, plus the [`SkippedPath`]s the safety layer refused
//! (protected / locked) so the user can SEE what was held back. Producing a
//! plan mutates nothing — it is a dry-run.

use serde::{Deserialize, Serialize};

/// The kind of filesystem mutation an op performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    /// Create a directory (idempotent — already-exists is success).
    Mkdir,
    /// Move a file into a different directory (`from` -> `to`).
    Move,
    /// Rename a file within its directory (`from` -> `to`).
    Rename,
}

/// One proposed, reversible filesystem operation. `Mkdir` uses only `to`;
/// `Move` / `Rename` use both `from` and `to`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanOp {
    /// Stable per-plan id so the panel can accept/reject individual ops and
    /// apply echoes back which ones ran.
    pub id: u32,
    pub kind: OpKind,
    /// Source path (absolute, canonical). `None` for `Mkdir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Destination path (absolute). The directory for `Mkdir`, the new path
    /// for `Move` / `Rename`.
    pub to: String,
    /// Human-readable reason this op was proposed.
    pub rationale: String,
    /// 0.0–1.0 confidence; deterministic rules score high, LLM-suggested
    /// groupings lower. The panel can sort / threshold on it.
    pub confidence: f32,
}

/// Why a file is a removal *candidate*. Removal is ALWAYS a suggestion — the
/// engine never auto-removes; the user reviews then approves, and approved
/// removals go to the OS recycle bin, never a hard delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalReason {
    /// A build/tooling artifact or cache the ExclusionMatcher flags
    /// (node_modules, target, __pycache__, lockfiles, minified assets, …).
    Junk,
    /// Byte-identical to another kept file (content-hash duplicate).
    Duplicate,
    /// Not modified in longer than the stale threshold (mtime-based).
    Stale,
    /// A temp / scratch file (`*.tmp`, `~$*`, `*.bak`, `Thumbs.db`, …).
    Temp,
}

/// One suggested removal. `size` lets the panel show reclaimable space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemovalCandidate {
    pub path: String,
    pub reason: RemovalReason,
    /// Bytes (a directory candidate reports its own entry size, not recursive).
    pub size: u64,
    /// Extra context — e.g. "duplicate of <path>", "186 days since modified".
    pub detail: String,
}

/// A path the safety layer refused to touch, with the reason — surfaced so the
/// user understands exactly what was held back (deny-by-default transparency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedPath {
    pub path: String,
    /// "protected: <zone>" or "locked" or "out_of_scope".
    pub reason: String,
}

/// Aggregate counts for the plan header.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanStats {
    pub files_scanned: u32,
    pub ops_proposed: u32,
    pub removals_proposed: u32,
    pub skipped_protected: u32,
    /// Total bytes the removal candidates could reclaim.
    pub reclaimable_bytes: u64,
}

/// The full read-only proposal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrganizationPlan {
    /// Unique id; doubles as the `undo_token` once applied.
    pub plan_id: String,
    /// Which scope tier produced it (echoed for the audit trail).
    pub scope_tier: String,
    /// The resolved roots the scan ran over (after denylist filtering).
    pub roots: Vec<String>,
    pub ops: Vec<PlanOp>,
    pub removals: Vec<RemovalCandidate>,
    pub skipped: Vec<SkippedPath>,
    pub stats: PlanStats,
}

impl OrganizationPlan {
    /// Recompute [`PlanStats`] from the current op / removal / skip vectors.
    pub fn recompute_stats(&mut self, files_scanned: u32) {
        self.stats = PlanStats {
            files_scanned,
            ops_proposed: self.ops.len() as u32,
            removals_proposed: self.removals.len() as u32,
            skipped_protected: self
                .skipped
                .iter()
                .filter(|s| s.reason.starts_with("protected"))
                .count() as u32,
            reclaimable_bytes: self.removals.iter().map(|r| r.size).sum(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_round_trips_through_json() {
        let plan = OrganizationPlan {
            plan_id: "plan-1".into(),
            scope_tier: "user_data".into(),
            roots: vec!["C:/Users/x/Downloads".into()],
            ops: vec![PlanOp {
                id: 1,
                kind: OpKind::Move,
                from: Some("C:/Users/x/Downloads/a.pdf".into()),
                to: "C:/Users/x/Downloads/Documents/a.pdf".into(),
                rationale: "group PDFs".into(),
                confidence: 0.95,
            }],
            removals: vec![RemovalCandidate {
                path: "C:/Users/x/Downloads/old.tmp".into(),
                reason: RemovalReason::Temp,
                size: 12,
                detail: "temp file".into(),
            }],
            skipped: vec![SkippedPath {
                path: "C:/Windows/system32/x".into(),
                reason: "protected: os_directory".into(),
            }],
            stats: PlanStats::default(),
        };
        let s = serde_json::to_string(&plan).unwrap();
        let back: OrganizationPlan = serde_json::from_str(&s).unwrap();
        assert_eq!(plan, back);
    }

    #[test]
    fn recompute_stats_counts_protected_skips_and_bytes() {
        let mut plan = OrganizationPlan {
            plan_id: "p".into(),
            scope_tier: "user_data".into(),
            roots: vec![],
            ops: vec![PlanOp {
                id: 1,
                kind: OpKind::Mkdir,
                from: None,
                to: "d".into(),
                rationale: "r".into(),
                confidence: 1.0,
            }],
            removals: vec![RemovalCandidate {
                path: "a".into(),
                reason: RemovalReason::Duplicate,
                size: 100,
                detail: "".into(),
            }],
            skipped: vec![
                SkippedPath { path: "p1".into(), reason: "protected: os_directory".into() },
                SkippedPath { path: "p2".into(), reason: "locked".into() },
            ],
            stats: PlanStats::default(),
        };
        plan.recompute_stats(42);
        assert_eq!(plan.stats.files_scanned, 42);
        assert_eq!(plan.stats.ops_proposed, 1);
        assert_eq!(plan.stats.removals_proposed, 1);
        assert_eq!(plan.stats.skipped_protected, 1);
        assert_eq!(plan.stats.reclaimable_bytes, 100);
    }
}
