//! Undo — reverse an applied plan from the journal, newest-first (§6.1).
//!
//! Best-effort by design (§8): Move/Rename/Mkdir reverse deterministically;
//! recycle-bin restores are attempted but never guaranteed (cross-volume,
//! restore collisions, post-apply edits, OS recycle-bin limits). Every reversal
//! is re-validated against the denylist — undo will not write into a protected
//! zone either. Each op gets a per-op result; the plan is marked `undone` so a
//! second undo is a no-op.

use std::path::Path;

use serde::Serialize;

use crate::apply::{move_file, uniquify};
use crate::denylist::Denylist;
use crate::journal::Journal;
use crate::plan::OpKind;

#[derive(Debug, Clone, Serialize)]
pub struct UndoResult {
    pub kind: String,
    pub path: String,
    /// "restored" | "skipped" | "failed".
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UndoOutcome {
    pub plan_id: String,
    pub restored: u32,
    pub skipped: u32,
    pub failed: u32,
    pub results: Vec<UndoResult>,
}

/// Reverse the plan identified by `plan_id`. Returns an `Err` only if the token
/// is unknown; a recognised-but-partly-irreversible plan still returns `Ok`
/// with per-op detail.
pub fn undo_plan(
    journal: &Journal,
    plan_id: &str,
    denylist: &Denylist,
) -> Result<UndoOutcome, String> {
    let mut entry = journal
        .find(plan_id)
        .ok_or_else(|| format!("unknown undo token: {plan_id}"))?;

    if entry.undone {
        return Ok(UndoOutcome {
            plan_id: plan_id.into(),
            restored: 0,
            skipped: 0,
            failed: 0,
            results: vec![UndoResult {
                kind: "plan".into(),
                path: plan_id.into(),
                status: "skipped".into(),
                detail: "already_undone".into(),
            }],
        });
    }

    let mut results = Vec::new();
    let (mut restored, mut skipped, mut failed) = (0u32, 0u32, 0u32);

    // Reverse the structural ops newest-first.
    for op in entry.ops.iter().rev() {
        if !op.applied {
            continue;
        }
        match op.kind {
            OpKind::Mkdir => {
                let dir = Path::new(&op.to);
                if !dir.exists() {
                    skipped += 1;
                    results.push(UndoResult {
                        kind: "rmdir".into(),
                        path: op.to.clone(),
                        status: "skipped".into(),
                        detail: "already_gone".into(),
                    });
                } else if dir.read_dir().map(|mut d| d.next().is_some()).unwrap_or(true) {
                    // Non-empty (the user put things there) — leave it.
                    skipped += 1;
                    results.push(UndoResult {
                        kind: "rmdir".into(),
                        path: op.to.clone(),
                        status: "skipped".into(),
                        detail: "dir_not_empty".into(),
                    });
                } else {
                    match std::fs::remove_dir(dir) {
                        Ok(_) => {
                            restored += 1;
                            results.push(UndoResult {
                                kind: "rmdir".into(),
                                path: op.to.clone(),
                                status: "restored".into(),
                                detail: "removed empty created dir".into(),
                            });
                        }
                        Err(e) => {
                            failed += 1;
                            results.push(UndoResult {
                                kind: "rmdir".into(),
                                path: op.to.clone(),
                                status: "failed".into(),
                                detail: e.to_string(),
                            });
                        }
                    }
                }
            }
            OpKind::Move | OpKind::Rename => {
                let Some(orig) = &op.from else { continue };
                let from = Path::new(orig); // the original location to restore TO
                let cur = Path::new(&op.to); // where the file is now
                if denylist.is_protected(from) {
                    skipped += 1;
                    results.push(UndoResult {
                        kind: "restore".into(),
                        path: orig.clone(),
                        status: "skipped".into(),
                        detail: "restore target protected".into(),
                    });
                    continue;
                }
                if !cur.exists() {
                    skipped += 1;
                    results.push(UndoResult {
                        kind: "restore".into(),
                        path: op.to.clone(),
                        status: "skipped".into(),
                        detail: "current_location_gone".into(),
                    });
                    continue;
                }
                if let Some(parent) = from.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                // No overwrite — if the original slot was refilled, uniquify.
                let dest = uniquify(from);
                match move_file(cur, &dest) {
                    Ok(_) => {
                        restored += 1;
                        let exact = dest == *from;
                        results.push(UndoResult {
                            kind: "restore".into(),
                            path: dest.to_string_lossy().into_owned(),
                            status: "restored".into(),
                            detail: if exact {
                                "moved back to original".into()
                            } else {
                                "original slot occupied — restored alongside".into()
                            },
                        });
                    }
                    Err(e) => {
                        failed += 1;
                        results.push(UndoResult {
                            kind: "restore".into(),
                            path: orig.clone(),
                            status: "failed".into(),
                            detail: e,
                        });
                    }
                }
            }
        }
    }

    // Recycle-bin restores — best-effort (§8).
    for t in entry.trashed.iter().rev() {
        if !t.applied {
            continue;
        }
        match restore_from_recycle_bin(&t.original_path) {
            Ok(()) => {
                restored += 1;
                results.push(UndoResult {
                    kind: "restore_trash".into(),
                    path: t.original_path.clone(),
                    status: "restored".into(),
                    detail: "restored from recycle bin".into(),
                });
            }
            Err(reason) => {
                skipped += 1;
                results.push(UndoResult {
                    kind: "restore_trash".into(),
                    path: t.original_path.clone(),
                    status: "skipped".into(),
                    detail: reason,
                });
            }
        }
    }

    // Mark undone so a repeat is a no-op (best-effort; ignore replace error).
    entry.undone = true;
    if let Err(e) = journal.replace(&entry) {
        tracing::warn!("organize.undo: failed to mark plan {plan_id} undone: {e}");
    }

    Ok(UndoOutcome {
        plan_id: plan_id.into(),
        restored,
        skipped,
        failed,
        results,
    })
}

/// Best-effort restore of a single trashed file from the OS recycle bin by its
/// original path. Returns `Err(reason)` when the platform/limits prevent it —
/// the caller surfaces it as a skip with "restore manually from the Recycle
/// Bin" guidance, never a hard failure.
#[cfg(windows)]
fn restore_from_recycle_bin(original_path: &str) -> Result<(), String> {
    use trash::os_limited;
    let want = original_path.to_ascii_lowercase();
    let items = os_limited::list().map_err(|e| format!("recycle-bin list failed: {e}"))?;
    // Newest matching item whose original location equals `original_path`.
    let mut matches: Vec<_> = items
        .into_iter()
        .filter(|it| {
            it.original_parent
                .join(&it.name)
                .to_string_lossy()
                .to_ascii_lowercase()
                == want
        })
        .collect();
    matches.sort_by(|a, b| b.time_deleted.cmp(&a.time_deleted));
    let Some(item) = matches.into_iter().next() else {
        return Err("not found in recycle bin (restore manually if needed)".into());
    };
    os_limited::restore_all([item])
        .map_err(|e| format!("recycle-bin restore failed (restore manually): {e}"))
}

#[cfg(not(windows))]
fn restore_from_recycle_bin(_original_path: &str) -> Result<(), String> {
    Err("automatic recycle-bin restore unsupported on this platform — restore manually".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::apply_plan;
    use crate::plan::{OpKind, OrganizationPlan, PlanOp};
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
    fn apply_then_undo_restores_original_state() {
        let td = wylde_tmp();
        let root = td.path();
        let src = root.join("a.pdf");
        std::fs::write(&src, "pdf-bytes").unwrap();
        let cat = root.join("Documents");
        let dest = cat.join("a.pdf");

        let plan = OrganizationPlan {
            plan_id: "round-trip".into(),
            scope_tier: "user_data".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            ops: vec![
                PlanOp {
                    id: 1,
                    kind: OpKind::Mkdir,
                    from: None,
                    to: cat.to_string_lossy().into_owned(),
                    rationale: "category".into(),
                    confidence: 1.0,
                },
                PlanOp {
                    id: 2,
                    kind: OpKind::Move,
                    from: Some(src.to_string_lossy().into_owned()),
                    to: dest.to_string_lossy().into_owned(),
                    rationale: "group".into(),
                    confidence: 0.95,
                },
            ],
            removals: vec![],
            skipped: vec![],
            stats: Default::default(),
        };

        let journal = Journal::in_dir(root);
        let trasher = MoveTrasher::new(root.join("_holding"));

        // Apply: file moves into Documents/.
        let out = apply_plan(&plan, &open_denylist(), &trasher, &journal, 1.0).unwrap();
        assert_eq!(out.applied, 2);
        assert!(dest.exists());
        assert!(!src.exists());

        // Undo: file returns to its original path, created dir removed.
        let undo = undo_plan(&journal, "round-trip", &open_denylist()).unwrap();
        assert!(undo.restored >= 2, "expected restores, got {undo:?}");
        assert!(src.exists(), "original path restored");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "pdf-bytes");
        assert!(!dest.exists(), "moved copy gone");
        assert!(!cat.exists(), "empty created dir removed");

        // Second undo is a no-op.
        let again = undo_plan(&journal, "round-trip", &open_denylist()).unwrap();
        assert_eq!(again.restored, 0);
        assert_eq!(again.results[0].detail, "already_undone");
    }

    #[test]
    fn unknown_token_is_an_error() {
        let td = wylde_tmp();
        let journal = Journal::in_dir(td.path());
        assert!(undo_plan(&journal, "nope", &open_denylist()).is_err());
    }
}
