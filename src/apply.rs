//! Apply a curated plan — the only place the organizer mutates the filesystem.
//!
//! Safety is re-asserted HERE, not just at propose time (defence in depth): a
//! plan handed to `organize.apply` is **re-validated against the denylist and
//! the resolved roots before every op** — a buggy or hand-tampered plan that
//! names a protected path is refused, not trusted. Removals flow through the
//! injected [`Trasher`] (recycle bin), never a hard delete. Collisions never
//! overwrite — the destination is uniquified. Every executed op is journaled so
//! it can be undone.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::denylist::Denylist;
use crate::journal::{Journal, JournalEntry, JournalOp, TrashedOp};
use crate::plan::{OpKind, OrganizationPlan, PlanOp};
use crate::trasher::Trasher;

/// Per-op outcome line for the reply.
#[derive(Debug, Clone, Serialize)]
pub struct OpResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    pub kind: String,
    pub path: String,
    /// "applied" | "skipped" | "failed".
    pub status: String,
    pub detail: String,
}

/// The result of applying a plan.
#[derive(Debug, Clone, Serialize)]
pub struct ApplyOutcome {
    pub applied: u32,
    pub skipped: u32,
    pub failed: u32,
    /// The token to pass to `organize.undo`.
    pub undo_token: String,
    pub results: Vec<OpResult>,
}

/// Apply `plan`'s ops + removals, re-validating each against `denylist` and the
/// plan's `roots`, journaling executed mutations to `journal`, and routing
/// removals through `trasher`. `now_secs` stamps the journal entry (passed in
/// for deterministic tests).
pub fn apply_plan(
    plan: &OrganizationPlan,
    denylist: &Denylist,
    trasher: &dyn Trasher,
    journal: &Journal,
    now_secs: f64,
) -> Result<ApplyOutcome, String> {
    let roots: Vec<PathBuf> = plan.roots.iter().map(PathBuf::from).collect();
    let mut results: Vec<OpResult> = Vec::new();
    let mut jops: Vec<JournalOp> = Vec::new();
    let mut jtrashed: Vec<TrashedOp> = Vec::new();
    let (mut applied, mut skipped, mut failed) = (0u32, 0u32, 0u32);

    // ── Structural ops (Mkdir / Move / Rename) ──────────────────────────
    for op in &plan.ops {
        match run_op(op, denylist, &roots) {
            OpExec::Applied { actual_to } => {
                applied += 1;
                jops.push(JournalOp {
                    kind: op.kind,
                    from: op.from.clone(),
                    to: actual_to.clone(),
                    applied: true,
                });
                results.push(OpResult {
                    id: Some(op.id),
                    kind: kind_str(op.kind).into(),
                    path: actual_to,
                    status: "applied".into(),
                    detail: op.rationale.clone(),
                });
            }
            OpExec::Skipped(reason) => {
                skipped += 1;
                results.push(OpResult {
                    id: Some(op.id),
                    kind: kind_str(op.kind).into(),
                    path: op.to.clone(),
                    status: "skipped".into(),
                    detail: reason,
                });
            }
            OpExec::Failed(reason) => {
                failed += 1;
                results.push(OpResult {
                    id: Some(op.id),
                    kind: kind_str(op.kind).into(),
                    path: op.to.clone(),
                    status: "failed".into(),
                    detail: reason,
                });
            }
        }
    }

    // ── Removals — recycle bin, never hard delete ────────────────────────
    for rem in &plan.removals {
        let path = Path::new(&rem.path);
        if let Some(reason) = denylist.protected_reason(path) {
            // A removal that targets a protected path is refused outright.
            skipped += 1;
            results.push(OpResult {
                id: None,
                kind: "trash".into(),
                path: rem.path.clone(),
                status: "skipped".into(),
                detail: reason,
            });
            continue;
        }
        if !under_any_root(path, &roots) {
            skipped += 1;
            results.push(OpResult {
                id: None,
                kind: "trash".into(),
                path: rem.path.clone(),
                status: "skipped".into(),
                detail: "out_of_scope".into(),
            });
            continue;
        }
        if !path.exists() {
            skipped += 1;
            results.push(OpResult {
                id: None,
                kind: "trash".into(),
                path: rem.path.clone(),
                status: "skipped".into(),
                detail: "already_gone".into(),
            });
            continue;
        }
        match trasher.trash(path) {
            Ok(_) => {
                applied += 1;
                jtrashed.push(TrashedOp {
                    original_path: rem.path.clone(),
                    applied: true,
                });
                results.push(OpResult {
                    id: None,
                    kind: "trash".into(),
                    path: rem.path.clone(),
                    status: "applied".into(),
                    detail: format!("{:?} -> recycle bin", rem.reason),
                });
            }
            Err(e) => {
                failed += 1;
                results.push(OpResult {
                    id: None,
                    kind: "trash".into(),
                    path: rem.path.clone(),
                    status: "failed".into(),
                    detail: e,
                });
            }
        }
    }

    // ── Journal the applied plan (only if anything ran) ──────────────────
    if !jops.is_empty() || !jtrashed.is_empty() {
        let entry = JournalEntry {
            plan_id: plan.plan_id.clone(),
            applied_at: now_secs,
            scope_tier: plan.scope_tier.clone(),
            roots: plan.roots.clone(),
            ops: jops,
            trashed: jtrashed,
            undone: false,
        };
        journal
            .append(&entry)
            .map_err(|e| format!("journal append failed: {e}"))?;
    }

    Ok(ApplyOutcome {
        applied,
        skipped,
        failed,
        undo_token: plan.plan_id.clone(),
        results,
    })
}

enum OpExec {
    Applied { actual_to: String },
    Skipped(String),
    Failed(String),
}

fn run_op(op: &PlanOp, denylist: &Denylist, roots: &[PathBuf]) -> OpExec {
    let to = Path::new(&op.to);

    // Re-validate destination: protected zones are refused even mid-apply.
    if let Some(reason) = denylist.protected_reason(to) {
        return OpExec::Skipped(reason);
    }
    if !under_any_root(to, roots) {
        return OpExec::Skipped("out_of_scope".into());
    }

    match op.kind {
        OpKind::Mkdir => match std::fs::create_dir_all(to) {
            Ok(_) => OpExec::Applied { actual_to: op.to.clone() },
            Err(e) => OpExec::Failed(format!("mkdir failed: {e}")),
        },
        OpKind::Move | OpKind::Rename => {
            let Some(from_s) = &op.from else {
                return OpExec::Failed("move/rename missing `from`".into());
            };
            let from = Path::new(from_s);
            if let Some(reason) = denylist.protected_reason(from) {
                return OpExec::Skipped(reason);
            }
            if !under_any_root(from, roots) {
                return OpExec::Skipped("source_out_of_scope".into());
            }
            if !from.exists() {
                return OpExec::Skipped("source_missing".into());
            }
            // Ensure the destination parent exists.
            if let Some(parent) = to.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return OpExec::Failed(format!("mkdir parent failed: {e}"));
                }
            }
            // No silent overwrite — uniquify a colliding destination.
            let dest = uniquify(to);
            match move_file(from, &dest) {
                Ok(_) => OpExec::Applied {
                    actual_to: dest.to_string_lossy().into_owned(),
                },
                Err(e) => OpExec::Failed(e),
            }
        }
    }
}

/// Move `from` to `dest`, with a cross-volume copy+remove fallback. (The
/// source removal here is the move completing, not a "delete" — the bytes
/// survive at `dest`.) Shared with [`crate::undo`] for the reverse direction.
pub(crate) fn move_file(from: &Path, dest: &Path) -> Result<(), String> {
    if std::fs::rename(from, dest).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, dest).map_err(|e| format!("copy failed: {e}"))?;
    std::fs::remove_file(from).map_err(|e| format!("source cleanup failed: {e}"))?;
    Ok(())
}

/// If `path` is taken, return `path` with ` (1)`, ` (2)`, … inserted before the
/// extension until a free name is found. Never overwrites.
pub fn uniquify(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned());
    for n in 1..10_000 {
        let name = match &ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    // Pathological: fall back to the original (apply will then fail/skip).
    path.to_path_buf()
}

/// Whether `path` is at or under any of `roots` (case-insensitive on Windows).
/// An empty root set means "unconfined" — used only by callers that already
/// validated scope (tests pass explicit roots).
fn under_any_root(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return true;
    }
    roots.iter().any(|r| path_under(path, r))
}

fn path_under(child: &Path, parent: &Path) -> bool {
    let cc: Vec<_> = child.components().collect();
    let pc: Vec<_> = parent.components().collect();
    if pc.len() > cc.len() {
        return false;
    }
    pc.iter().zip(&cc).all(|(a, b)| {
        #[cfg(windows)]
        {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        }
        #[cfg(not(windows))]
        {
            a == b
        }
    })
}

fn kind_str(k: OpKind) -> &'static str {
    match k {
        OpKind::Mkdir => "mkdir",
        OpKind::Move => "move",
        OpKind::Rename => "rename",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{RemovalCandidate, RemovalReason};
    use crate::trasher::MoveTrasher;

    /// Non-dot temp dir so the denylist doesn't protect the test root via its
    /// dot-prefixed `tempfile` name.
    fn wylde_tmp() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("wylde-org-test").tempdir().unwrap()
    }

    fn open_denylist() -> Denylist {
        Denylist::with_roots([])
    }

    #[test]
    fn applies_mkdir_and_move_and_journals() {
        let td = wylde_tmp();
        let root = td.path();
        let src = root.join("a.pdf");
        std::fs::write(&src, "pdf").unwrap();
        let cat = root.join("Documents");
        let dest = cat.join("a.pdf");

        let plan = OrganizationPlan {
            plan_id: "p1".into(),
            scope_tier: "user_data".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            ops: vec![
                PlanOp {
                    id: 1,
                    kind: OpKind::Mkdir,
                    from: None,
                    to: cat.to_string_lossy().into_owned(),
                    rationale: "category folder".into(),
                    confidence: 1.0,
                },
                PlanOp {
                    id: 2,
                    kind: OpKind::Move,
                    from: Some(src.to_string_lossy().into_owned()),
                    to: dest.to_string_lossy().into_owned(),
                    rationale: "group PDFs".into(),
                    confidence: 0.95,
                },
            ],
            removals: vec![],
            skipped: vec![],
            stats: Default::default(),
        };

        let journal = Journal::in_dir(root);
        let trasher = MoveTrasher::new(root.join("_holding"));
        let out = apply_plan(&plan, &open_denylist(), &trasher, &journal, 100.0).unwrap();
        assert_eq!(out.applied, 2);
        assert!(dest.exists());
        assert!(!src.exists());
        // Journaled.
        assert_eq!(journal.find("p1").unwrap().ops.len(), 2);
    }

    #[test]
    fn apply_refuses_protected_destination_even_in_plan() {
        // A plan that tries to move a file INTO a protected zone is refused at
        // apply time — the safety check is not just at propose.
        let td = wylde_tmp();
        let root = td.path();
        let src = root.join("a.txt");
        std::fs::write(&src, "x").unwrap();
        let denylist = Denylist::with_roots([root.join("Protected")]);
        std::fs::create_dir(root.join("Protected")).unwrap();

        let plan = OrganizationPlan {
            plan_id: "p2".into(),
            scope_tier: "user_data".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            ops: vec![PlanOp {
                id: 1,
                kind: OpKind::Move,
                from: Some(src.to_string_lossy().into_owned()),
                to: root.join("Protected").join("a.txt").to_string_lossy().into_owned(),
                rationale: "should be refused".into(),
                confidence: 0.9,
            }],
            removals: vec![],
            skipped: vec![],
            stats: Default::default(),
        };
        let journal = Journal::in_dir(root);
        let trasher = MoveTrasher::new(root.join("_holding"));
        let out = apply_plan(&plan, &denylist, &trasher, &journal, 1.0).unwrap();
        assert_eq!(out.applied, 0);
        assert_eq!(out.skipped, 1);
        // Source untouched.
        assert!(src.exists());
        // Nothing journaled (no executed op).
        assert!(journal.find("p2").is_none());
    }

    #[test]
    fn removal_goes_to_trash_not_hard_delete() {
        let td = wylde_tmp();
        let root = td.path();
        let junk = root.join("old.tmp");
        std::fs::write(&junk, "junk").unwrap();
        let holding = root.join("_holding");
        let trasher = MoveTrasher::new(&holding);

        let plan = OrganizationPlan {
            plan_id: "p3".into(),
            scope_tier: "user_data".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            ops: vec![],
            removals: vec![RemovalCandidate {
                path: junk.to_string_lossy().into_owned(),
                reason: RemovalReason::Temp,
                size: 4,
                detail: "temp".into(),
            }],
            skipped: vec![],
            stats: Default::default(),
        };
        let journal = Journal::in_dir(root);
        let out = apply_plan(&plan, &open_denylist(), &trasher, &journal, 1.0).unwrap();
        assert_eq!(out.applied, 1);
        // Left its place …
        assert!(!junk.exists());
        // … but survived in the holding dir (NOT hard-deleted).
        assert!(holding.join("old.tmp").exists());
        assert_eq!(journal.find("p3").unwrap().trashed.len(), 1);
    }

    #[test]
    fn move_collision_uniquifies_never_overwrites() {
        let td = wylde_tmp();
        let root = td.path();
        let src = root.join("a.txt");
        std::fs::write(&src, "new").unwrap();
        let dest = root.join("sub").join("a.txt");
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(&dest, "EXISTING — must not be clobbered").unwrap();

        let plan = OrganizationPlan {
            plan_id: "p4".into(),
            scope_tier: "user_data".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            ops: vec![PlanOp {
                id: 1,
                kind: OpKind::Move,
                from: Some(src.to_string_lossy().into_owned()),
                to: dest.to_string_lossy().into_owned(),
                rationale: "move".into(),
                confidence: 0.9,
            }],
            removals: vec![],
            skipped: vec![],
            stats: Default::default(),
        };
        let journal = Journal::in_dir(root);
        let trasher = MoveTrasher::new(root.join("_holding"));
        let out = apply_plan(&plan, &open_denylist(), &trasher, &journal, 1.0).unwrap();
        assert_eq!(out.applied, 1);
        // The pre-existing file is intact.
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "EXISTING — must not be clobbered");
        // The moved file landed at a uniquified name.
        assert!(root.join("sub").join("a (1).txt").exists());
    }
}
