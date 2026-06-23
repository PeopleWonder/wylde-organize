//! Scan + propose — "understand -> propose" (§3.1), read-only.
//!
//! Walks the resolved scope and produces an [`OrganizationPlan`]: organization
//! moves (group loose files into typed folders), plus removal *candidates*
//! (junk via the [`ExclusionMatcher`], duplicates via content-hash, temp files,
//! stale-by-mtime). It mutates NOTHING — every path it would touch is recorded,
//! not acted on. Protected paths (denylist) are skipped and reported.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use wylde_fswalk::{group_file_stats, ExclusionMatcher, FileStat};

use crate::categorize::{category_for, is_temp_file};
use crate::denylist::Denylist;
use crate::plan::{
    OpKind, OrganizationPlan, PlanOp, RemovalCandidate, RemovalReason, SkippedPath,
};
use crate::scope::ResolvedScope;

/// Knobs for a scan. Defaults are conservative.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// "Unused" = not modified in this many days (mtime-based, OQ-8 default 180).
    pub stale_days: u64,
    /// Propose move/rename grouping of loose files into typed folders.
    pub organize: bool,
    /// Propose duplicate removals (content-hash).
    pub dedup: bool,
    /// Propose junk + temp removals (build artifacts, caches, `*.tmp`, …).
    pub junk: bool,
    /// Propose stale removals.
    pub stale: bool,
    /// Hard cap on files visited per scan (whole-PC safety: bounded work).
    pub max_files: u32,
    /// Hard cap on recursion depth.
    pub max_depth: u32,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            stale_days: 180,
            organize: true,
            dedup: true,
            junk: true,
            stale: true,
            max_files: 50_000,
            max_depth: 16,
        }
    }
}

/// What a scan produced.
#[derive(Debug, Clone)]
pub struct ScanResult {
    pub plan: OrganizationPlan,
    /// Depth-1 files the deterministic categoriser couldn't place — candidates
    /// for an optional LLM grouping pass ([`crate::inference`]).
    pub uncategorized: Vec<String>,
    pub files_scanned: u32,
}

/// Internal accumulator threaded through the walk.
struct Acc {
    content: Vec<FileStat>,
    junk: Vec<RemovalCandidate>,
    temp: Vec<RemovalCandidate>,
    skipped: Vec<SkippedPath>,
    /// Depth-1 (loose, directly-in-a-root) content files eligible for grouping.
    depth1: Vec<PathBuf>,
    files_scanned: u32,
}

/// Run a read-only scan of `scope` and build the proposal.
pub fn scan(
    scope: &ResolvedScope,
    denylist: &Denylist,
    opts: &ScanOptions,
    plan_id: String,
    now_secs: f64,
) -> ScanResult {
    let mut acc = Acc {
        content: Vec::new(),
        junk: Vec::new(),
        temp: Vec::new(),
        skipped: Vec::new(),
        depth1: Vec::new(),
        files_scanned: 0,
    };

    // Roots dropped by the scope resolver (protected) are surfaced too.
    for d in &scope.dropped_protected {
        acc.skipped.push(SkippedPath {
            path: d.to_string_lossy().into_owned(),
            reason: "protected: scope_root".into(),
        });
    }

    for root in &scope.roots {
        let matcher = ExclusionMatcher::for_root(root);
        walk(root, root, &matcher, denylist, opts, 1, &mut acc);
    }

    // ── Removal candidates, in priority order, de-duplicated by path ─────
    let mut removals: Vec<RemovalCandidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push_removal = |r: RemovalCandidate, removals: &mut Vec<RemovalCandidate>, seen: &mut HashSet<String>| {
        if seen.insert(r.path.clone()) {
            removals.push(r);
        }
    };

    if opts.junk {
        for r in std::mem::take(&mut acc.junk) {
            push_removal(r, &mut removals, &mut seen);
        }
        for r in std::mem::take(&mut acc.temp) {
            push_removal(r, &mut removals, &mut seen);
        }
    }

    if opts.dedup {
        for group in group_file_stats(&acc.content) {
            // Keep the first path (stable order); suggest removing the rest.
            let kept = group.paths.first().cloned().unwrap_or_default();
            for dup in group.paths.iter().skip(1) {
                push_removal(
                    RemovalCandidate {
                        path: dup.clone(),
                        reason: RemovalReason::Duplicate,
                        size: group.size,
                        detail: format!("duplicate of {kept}"),
                    },
                    &mut removals,
                    &mut seen,
                );
            }
        }
    }

    if opts.stale {
        let threshold = now_secs - (opts.stale_days as f64) * 86_400.0;
        for f in &acc.content {
            if f.mtime > 0.0 && f.mtime < threshold {
                let days = ((now_secs - f.mtime) / 86_400.0).round() as i64;
                push_removal(
                    RemovalCandidate {
                        path: f.path.clone(),
                        reason: RemovalReason::Stale,
                        size: f.size,
                        detail: format!("{days} days since modified"),
                    },
                    &mut removals,
                    &mut seen,
                );
            }
        }
    }

    // ── Organization moves (depth-1 loose files not already a removal) ───
    let mut ops: Vec<PlanOp> = Vec::new();
    let mut uncategorized: Vec<String> = Vec::new();
    if opts.organize {
        let mut mkdirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut move_ops: Vec<(PathBuf, PathBuf)> = Vec::new();
        for file in &acc.depth1 {
            let path_s = file.to_string_lossy().into_owned();
            if seen.contains(&path_s) {
                continue; // already a removal suggestion — don't also move it.
            }
            let Some(parent) = file.parent() else { continue };
            match category_for(file) {
                Some(cat) => {
                    let cat_dir = parent.join(cat);
                    // Already inside the right category folder? (Shouldn't be at
                    // depth 1, but guard anyway.)
                    if file.parent() == Some(cat_dir.as_path()) {
                        continue;
                    }
                    let dest = cat_dir.join(file.file_name().unwrap_or_default());
                    if !cat_dir.exists() {
                        mkdirs.insert(cat_dir);
                    }
                    move_ops.push((file.clone(), dest));
                }
                None => uncategorized.push(path_s),
            }
        }
        // Emit Mkdir ops first (so a viewer reads create-then-fill), then Moves.
        let mut id = 1u32;
        for dir in mkdirs {
            ops.push(PlanOp {
                id,
                kind: OpKind::Mkdir,
                from: None,
                to: dir.to_string_lossy().into_owned(),
                rationale: "create category folder".into(),
                confidence: 0.97,
            });
            id += 1;
        }
        for (from, to) in move_ops {
            ops.push(PlanOp {
                id,
                kind: OpKind::Move,
                from: Some(from.to_string_lossy().into_owned()),
                to: to.to_string_lossy().into_owned(),
                rationale: "group loose file by type".into(),
                confidence: 0.95,
            });
            id += 1;
        }
    }

    let mut plan = OrganizationPlan {
        plan_id,
        scope_tier: scope.tier.as_str().into(),
        roots: scope.roots.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        ops,
        removals,
        skipped: std::mem::take(&mut acc.skipped),
        stats: Default::default(),
    };
    plan.recompute_stats(acc.files_scanned);

    ScanResult {
        plan,
        uncategorized,
        files_scanned: acc.files_scanned,
    }
}

fn walk(
    dir: &Path,
    root: &Path,
    matcher: &ExclusionMatcher,
    denylist: &Denylist,
    opts: &ScanOptions,
    depth: u32,
    acc: &mut Acc,
) {
    if depth > opts.max_depth || acc.files_scanned >= opts.max_files {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if acc.files_scanned >= opts.max_files {
            return;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir();

        // SAFETY FIRST: protected paths are never touched, never descended.
        if let Some(reason) = denylist.protected_reason(&path) {
            acc.skipped.push(SkippedPath {
                path: path.to_string_lossy().into_owned(),
                reason,
            });
            continue;
        }

        if is_dir {
            // A non-protected directory the matcher excludes is a build/cache
            // artifact — suggest trashing the whole dir, don't descend into it.
            if opts.junk && matcher.is_excluded(&path, true) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                acc.junk.push(RemovalCandidate {
                    path: path.to_string_lossy().into_owned(),
                    reason: RemovalReason::Junk,
                    size,
                    detail: "build/cache directory".into(),
                });
                continue;
            }
            walk(&path, root, matcher, denylist, opts, depth + 1, acc);
        } else if ft.is_file() {
            acc.files_scanned += 1;
            let meta = entry.metadata().ok();
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);

            // Junk file (lockfile / minified / artifact the matcher flags).
            if opts.junk && matcher.is_excluded(&path, false) {
                acc.junk.push(RemovalCandidate {
                    path: path.to_string_lossy().into_owned(),
                    reason: RemovalReason::Junk,
                    size,
                    detail: "generated/artifact file".into(),
                });
                continue;
            }
            // Temp / scratch file.
            if opts.junk && is_temp_file(&path) {
                acc.temp.push(RemovalCandidate {
                    path: path.to_string_lossy().into_owned(),
                    reason: RemovalReason::Temp,
                    size,
                    detail: "temp/scratch file".into(),
                });
                continue;
            }
            // A real content file: feed dedup/stale, and (if loose) organize.
            let mtime = meta.as_ref().map(wylde_fswalk::mtime_secs).unwrap_or(0.0);
            acc.content.push(FileStat {
                path: path.to_string_lossy().into_owned(),
                mtime,
                size,
            });
            if depth == 1 {
                acc.depth1.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::ScopeTier;

    /// Non-dot temp dir (see scope.rs note) so the denylist doesn't protect the
    /// test root via its dot-prefixed `tempfile` name.
    fn wylde_tmp() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("wylde-org-test").tempdir().unwrap()
    }

    fn resolved(root: &Path) -> ResolvedScope {
        ResolvedScope {
            tier: ScopeTier::UserData,
            roots: vec![root.to_path_buf()],
            dropped_protected: vec![],
        }
    }

    fn open_denylist() -> Denylist {
        Denylist::with_roots([])
    }

    #[test]
    fn proposes_organization_moves_for_loose_files() {
        let td = wylde_tmp();
        let root = td.path();
        std::fs::write(root.join("report.pdf"), "p").unwrap();
        std::fs::write(root.join("photo.png"), "i").unwrap();
        let res = scan(&resolved(root), &open_denylist(), &ScanOptions::default(), "p".into(), 1000.0);
        // Two Mkdir (Documents, Images) + two Move.
        let moves = res.plan.ops.iter().filter(|o| o.kind == OpKind::Move).count();
        let mkdirs = res.plan.ops.iter().filter(|o| o.kind == OpKind::Mkdir).count();
        assert_eq!(moves, 2);
        assert_eq!(mkdirs, 2);
        // Read-only: the files are untouched.
        assert!(root.join("report.pdf").exists());
    }

    #[test]
    fn detects_junk_dir_without_descending() {
        let td = wylde_tmp();
        let root = td.path();
        std::fs::create_dir(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules").join("dep.js"), "x").unwrap();
        std::fs::write(root.join("keep.pdf"), "p").unwrap();
        let res = scan(&resolved(root), &open_denylist(), &ScanOptions::default(), "p".into(), 1000.0);
        let junk: Vec<_> = res
            .plan
            .removals
            .iter()
            .filter(|r| r.reason == RemovalReason::Junk)
            .collect();
        assert_eq!(junk.len(), 1, "the node_modules dir, as ONE candidate");
        assert!(junk[0].path.ends_with("node_modules"));
    }

    #[test]
    fn detects_duplicates() {
        let td = wylde_tmp();
        let root = td.path();
        std::fs::write(root.join("a.txt"), "same bytes").unwrap();
        std::fs::write(root.join("b.txt"), "same bytes").unwrap();
        let res = scan(&resolved(root), &open_denylist(), &ScanOptions::default(), "p".into(), 1000.0);
        let dups: Vec<_> = res
            .plan
            .removals
            .iter()
            .filter(|r| r.reason == RemovalReason::Duplicate)
            .collect();
        assert_eq!(dups.len(), 1, "one of the pair suggested for removal");
    }

    #[test]
    fn detects_temp_and_stale() {
        let td = wylde_tmp();
        let root = td.path();
        std::fs::write(root.join("scratch.tmp"), "t").unwrap();
        std::fs::write(root.join("ancient.dat"), "old").unwrap();
        // A "now" well past any real file mtime so the just-written .dat reads
        // as older than the 180-day default threshold.
        let future = 2_000_000_000.0; // ~year 2033, > real mtime + 180 days.
        let res = scan(&resolved(root), &open_denylist(), &ScanOptions::default(), "p".into(), future);
        assert!(res.plan.removals.iter().any(|r| r.reason == RemovalReason::Temp));
        assert!(res.plan.removals.iter().any(|r| r.reason == RemovalReason::Stale));
    }

    #[test]
    fn protected_paths_are_skipped_not_proposed() {
        let td = wylde_tmp();
        let root = td.path();
        let prot = root.join("AppData");
        std::fs::create_dir(&prot).unwrap();
        std::fs::write(prot.join("state.pdf"), "secret").unwrap();
        std::fs::write(root.join("ok.pdf"), "p").unwrap();
        let denylist = Denylist::with_roots([prot.clone()]);
        let res = scan(&resolved(root), &denylist, &ScanOptions::default(), "p".into(), 1000.0);
        // The protected dir is reported skipped … (match the exact protected
        // dir, not the substring "AppData" which the Windows temp ancestor path
        // also contains).
        let prot_s = prot.to_string_lossy().into_owned();
        assert!(res.plan.skipped.iter().any(|s| s.path == prot_s));
        // … and the file INSIDE it (state.pdf) is never proposed for anything.
        assert!(!res.plan.ops.iter().any(|o| o.to.contains("state.pdf")
            || o.from.as_deref().map(|f| f.contains("state.pdf")).unwrap_or(false)));
        assert!(!res.plan.removals.iter().any(|r| r.path.contains("state.pdf")));
        // The innocent file is still organized.
        assert!(res.plan.ops.iter().any(|o| o.to.contains("ok.pdf")));
    }

    #[test]
    fn uncategorised_files_are_reported_for_llm() {
        let td = wylde_tmp();
        let root = td.path();
        std::fs::write(root.join("mystery.xyzq"), "?").unwrap();
        let res = scan(&resolved(root), &open_denylist(), &ScanOptions::default(), "p".into(), 1000.0);
        assert_eq!(res.uncategorized.len(), 1);
        assert!(res.uncategorized[0].ends_with("mystery.xyzq"));
    }
}
