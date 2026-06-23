//! Action-verb surface on `\\.\pipe\wylde-organize`.
//!
//! Six `organize.*` verbs. Same registration shape as `wylde-tabulate` /
//! `wylde-images`:
//!   * `organize.propose`       — scan a scope -> read-only [`OrganizationPlan`].
//!   * `organize.scan_removals` — just the removal candidates (read-only).
//!   * `organize.apply`         — execute a curated plan (journaled, trashed).
//!   * `organize.undo`          — reverse an applied plan from the journal.
//!   * `organize.maintain.status` — watcher status (DEFERRED to phase 1.1).
//!   * `organize.capabilities`  — tiers, denylist policy, trash mode, categories.
//!
//! `propose` / `scan_removals` mutate nothing. `apply` / `undo` re-validate
//! every path against the denylist + scope before touching it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use wylde_shared::ipc::{register_action_with_meta, unregister_action, Reply};

use crate::apply::apply_plan;
use crate::categorize::ALL_CATEGORIES;
use crate::config::Config;
use crate::denylist::Denylist;
use crate::journal::Journal;
use crate::plan::{OpKind, OrganizationPlan, PlanOp};
use crate::scan::{scan, ScanOptions};
use crate::scope::{self, ScopeError, ScopeRequest, ScopeTier, DRIVE_CONFIRMATION_PHRASE};
use crate::trasher::OsTrasher;
use crate::undo::undo_plan;

pub const ALL_ACTIONS: [&str; 6] = [
    "organize.propose",
    "organize.scan_removals",
    "organize.apply",
    "organize.undo",
    "organize.maintain.status",
    "organize.capabilities",
];

static INSTALLED: AtomicBool = AtomicBool::new(false);
static PLAN_SEQ: AtomicU64 = AtomicU64::new(0);

/// Register every `organize.*` action. Idempotent.
pub fn install() {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }

    register_action_with_meta(
        "organize.propose",
        |payload: Value| async move { handle_propose(payload).await },
        "Scan a chosen scope and return a READ-ONLY OrganizationPlan (moves/\
         renames to group loose files, plus removal candidates). Mutates nothing. \
         Payload: {tier?: \"user_data\"|\"user_profile\"|\"drive\" (default user_data), \
         roots?:[..], opt_in?, typed_confirmation?, options?:{stale_days?, organize?, \
         dedup?, junk?, stale?}}. Reply: the OrganizationPlan {plan_id, ops, removals, \
         skipped, stats}.",
        "wylde_organize::service",
    );
    register_action_with_meta(
        "organize.scan_removals",
        |payload: Value| async move { handle_scan_removals(payload).await },
        "Read-only scan returning ONLY removal candidates (junk / duplicate / \
         stale / temp) + skipped (protected) paths. Same scope payload as \
         organize.propose. Reply: {plan_id, roots, removals, skipped, stats}.",
        "wylde_organize::service",
    );
    register_action_with_meta(
        "organize.apply",
        |payload: Value| async move { handle_apply(payload).await },
        "Apply a curated plan: execute its ops + approved removals, re-validating \
         each path against the denylist + scope, journaling every mutation, and \
         sending removals to the OS recycle bin (never hard delete). Payload: \
         {plan: <OrganizationPlan>}. Reply: {applied, skipped, failed, undo_token, results}.",
        "wylde_organize::service",
    );
    register_action_with_meta(
        "organize.undo",
        |payload: Value| async move { handle_undo(payload).await },
        "Reverse an applied plan from the undo journal, newest-first (best-effort: \
         recycle-bin restores are attempted, not guaranteed). Payload: {undo_token: \
         <plan_id> | \"latest\"}. Reply: {plan_id, restored, skipped, failed, results}.",
        "wylde_organize::service",
    );
    register_action_with_meta(
        "organize.maintain.status",
        |_payload: Value| async move { handle_maintain_status() },
        "Maintenance-watcher status. DEFERRED to phase 1.1 — always reports \
         {enabled:false, phase:\"1.1\"}. Reply: {enabled, phase, note}.",
        "wylde_organize::service",
    );
    register_action_with_meta(
        "organize.capabilities",
        |_payload: Value| async move { handle_capabilities() },
        "Declare what this service can do: scope tiers + their gates, the \
         protected-path denylist policy, trash mode (recycle-bin), undo-journal \
         presence, category folders, and whether LLM grouping is enabled. Reply: \
         {status, tiers, denylist, trash, undo, categories, llm_enabled}.",
        "wylde_organize::service",
    );

    tracing::info!("wylde-organize: registered {} actions", ALL_ACTIONS.len());
}

/// No background workers in v1 (the maintenance watcher is deferred).
pub fn stop() {}

/// Test-only: clear the registry + install flag.
pub fn reset_for_tests() {
    for n in ALL_ACTIONS {
        unregister_action(n);
    }
    INSTALLED.store(false, Ordering::SeqCst);
}

// ── shared helpers ──────────────────────────────────────────────────────

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn new_plan_id() -> String {
    let seq = PLAN_SEQ.fetch_add(1, Ordering::SeqCst);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("plan-{millis}-{seq}")
}

/// The hard denylist for this run: machine-derived roots + the user's
/// additive-only "never touch" set from config.
fn build_denylist() -> Denylist {
    let mut d = Denylist::from_env();
    d.extend_roots(Config::get().protect_extra.clone());
    d
}

fn journal() -> Journal {
    Journal::in_dir(&Config::get().data_dir)
}

/// Map a [`ScopeError`] onto a typed IPC error reply.
fn scope_err_reply(e: ScopeError) -> Reply {
    Reply::err_msg(e.code(), e.message())
}

/// Parse the shared scope fields from a propose/scan payload.
fn parse_scope(payload: &Value) -> ScopeRequest {
    let tier = payload
        .get("tier")
        .and_then(Value::as_str)
        .and_then(ScopeTier::from_str)
        .unwrap_or(ScopeTier::UserData);
    let roots = payload
        .get("roots")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let opt_in = payload.get("opt_in").and_then(Value::as_bool).unwrap_or(false);
    let typed_confirmation = payload
        .get("typed_confirmation")
        .and_then(Value::as_str)
        .map(str::to_owned);
    ScopeRequest { tier, roots, opt_in, typed_confirmation }
}

fn parse_options(payload: &Value) -> ScanOptions {
    let o = payload.get("options").cloned().unwrap_or(Value::Null);
    let mut opts = ScanOptions {
        stale_days: Config::get().stale_days,
        ..Default::default()
    };
    if let Some(v) = o.get("stale_days").and_then(Value::as_u64) {
        opts.stale_days = v;
    }
    if let Some(v) = o.get("organize").and_then(Value::as_bool) {
        opts.organize = v;
    }
    if let Some(v) = o.get("dedup").and_then(Value::as_bool) {
        opts.dedup = v;
    }
    if let Some(v) = o.get("junk").and_then(Value::as_bool) {
        opts.junk = v;
    }
    if let Some(v) = o.get("stale").and_then(Value::as_bool) {
        opts.stale = v;
    }
    opts
}

// ── handlers ──────────────────────────────────────────────────────────

async fn handle_propose(payload: Value) -> Reply {
    let denylist = build_denylist();
    let req = parse_scope(&payload);
    let resolved = match scope::resolve(&req, &denylist) {
        Ok(r) => r,
        Err(e) => return scope_err_reply(e),
    };
    let opts = parse_options(&payload);
    let plan_id = new_plan_id();
    let mut result = scan(&resolved, &denylist, &opts, plan_id, now_secs());

    // Optional brokered-LLM grouping for the files the categoriser couldn't
    // place. Pure enhancement — a missing broker just leaves them ungrouped.
    if opts.organize && Config::get().llm_enabled && !result.uncategorized.is_empty() {
        let cfg = Config::get();
        let suggestions =
            crate::inference::classify_ambiguous(&result.uncategorized, cfg.llm_model.as_deref())
                .await;
        if !suggestions.is_empty() {
            append_llm_moves(&mut result.plan, suggestions);
            result.plan.recompute_stats(result.files_scanned);
        }
    }

    match serde_json::to_value(&result.plan) {
        Ok(v) => Reply::ok(v),
        Err(e) => Reply::err_msg("serialize_failed", e.to_string()),
    }
}

/// Append Mkdir+Move ops for LLM-suggested groupings (lower confidence than the
/// deterministic rules). Mirrors the deterministic emit in `scan`.
fn append_llm_moves(plan: &mut OrganizationPlan, suggestions: std::collections::HashMap<String, String>) {
    let mut next_id = plan.ops.iter().map(|o| o.id).max().unwrap_or(0) + 1;
    let mut made_dirs: std::collections::BTreeSet<String> = plan
        .ops
        .iter()
        .filter(|o| o.kind == OpKind::Mkdir)
        .map(|o| o.to.clone())
        .collect();
    for (path, cat) in suggestions {
        let p = PathBuf::from(&path);
        let Some(parent) = p.parent() else { continue };
        let cat_dir = parent.join(&cat);
        let cat_dir_s = cat_dir.to_string_lossy().into_owned();
        let dest = cat_dir.join(p.file_name().unwrap_or_default());
        if !cat_dir.exists() && made_dirs.insert(cat_dir_s.clone()) {
            plan.ops.push(PlanOp {
                id: next_id,
                kind: OpKind::Mkdir,
                from: None,
                to: cat_dir_s,
                rationale: "create category folder (LLM-grouped)".into(),
                confidence: 0.6,
            });
            next_id += 1;
        }
        plan.ops.push(PlanOp {
            id: next_id,
            kind: OpKind::Move,
            from: Some(path),
            to: dest.to_string_lossy().into_owned(),
            rationale: "group by LLM content classification".into(),
            confidence: 0.6,
        });
        next_id += 1;
    }
}

async fn handle_scan_removals(payload: Value) -> Reply {
    let denylist = build_denylist();
    let req = parse_scope(&payload);
    let resolved = match scope::resolve(&req, &denylist) {
        Ok(r) => r,
        Err(e) => return scope_err_reply(e),
    };
    // Removals only — turn organization off.
    let mut opts = parse_options(&payload);
    opts.organize = false;
    let plan_id = new_plan_id();
    let result = scan(&resolved, &denylist, &opts, plan_id, now_secs());
    Reply::ok(json!({
        "plan_id": result.plan.plan_id,
        "roots": result.plan.roots,
        "removals": result.plan.removals,
        "skipped": result.plan.skipped,
        "stats": result.plan.stats,
    }))
}

async fn handle_apply(payload: Value) -> Reply {
    let plan_val = match payload.get("plan") {
        Some(v) if v.is_object() => v.clone(),
        _ => {
            return Reply::err_msg(
                "bad_request",
                "payload must include a `plan` object (the curated OrganizationPlan)",
            )
        }
    };
    let plan: OrganizationPlan = match serde_json::from_value(plan_val) {
        Ok(p) => p,
        Err(e) => return Reply::err_msg("bad_request", format!("malformed plan: {e}")),
    };
    let denylist = build_denylist();
    let trasher = OsTrasher;
    match apply_plan(&plan, &denylist, &trasher, &journal(), now_secs()) {
        Ok(outcome) => match serde_json::to_value(&outcome) {
            Ok(v) => Reply::ok(v),
            Err(e) => Reply::err_msg("serialize_failed", e.to_string()),
        },
        Err(e) => Reply::err_msg("apply_failed", e),
    }
}

async fn handle_undo(payload: Value) -> Reply {
    let token = payload
        .get("undo_token")
        .and_then(Value::as_str)
        .unwrap_or("latest");
    let journal = journal();
    let resolved_token = if token == "latest" {
        match journal.latest() {
            Some(e) => e.plan_id,
            None => return Reply::err_msg("nothing_to_undo", "the undo journal is empty"),
        }
    } else {
        token.to_owned()
    };
    let denylist = build_denylist();
    match undo_plan(&journal, &resolved_token, &denylist) {
        Ok(outcome) => match serde_json::to_value(&outcome) {
            Ok(v) => Reply::ok(v),
            Err(e) => Reply::err_msg("serialize_failed", e.to_string()),
        },
        Err(e) => Reply::err_msg("unknown_undo_token", e),
    }
}

fn handle_maintain_status() -> Reply {
    Reply::ok(json!({
        "enabled": false,
        "phase": "1.1",
        "note": "The maintenance watcher (auto-surface fresh suggestions) is \
                 deferred to phase 1.1 and is suggest-only by design when it ships.",
    }))
}

fn handle_capabilities() -> Reply {
    let cfg = Config::get();
    let denylist = build_denylist();
    Reply::ok(json!({
        "status": "ready",
        "tiers": {
            "user_data": { "gate": "default", "covers": "Documents/Downloads/Desktop/Pictures/Music/Videos" },
            "user_profile": { "gate": "opt_in", "covers": "the whole %USERPROFILE% (minus denylist)" },
            "drive": {
                "gate": "opt_in + typed_confirmation",
                "phrase": DRIVE_CONFIRMATION_PHRASE,
                "covers": "a named drive / the PC (minus denylist)"
            },
        },
        "denylist": {
            "policy": "hard, non-overridable, deny-by-default near protected zones; users may only EXTEND it",
            "protected_root_count": denylist.root_count(),
        },
        "trash": { "mode": "os_recycle_bin", "hard_delete": false },
        "undo": { "journal": true, "data_dir": cfg.data_dir.display().to_string() },
        "categories": ALL_CATEGORIES,
        "llm_enabled": cfg.llm_enabled,
        "maintenance_watcher": { "enabled": false, "phase": "1.1" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
    use wylde_shared::ipc::{dispatch_action, list_actions};

    /// Temp dir for service-level tests. Created UNDER the crate dir rather than
    /// the system temp, because on Windows the system temp lives inside
    /// `AppData\Local\Temp` — which `build_denylist()` (= `Denylist::from_env`)
    /// correctly protects, so a scan root there would be (rightly) refused. The
    /// crate dir is not under any protected zone, and the non-dot prefix avoids
    /// the dot-component rule. `TempDir` cleans up on drop.
    fn wylde_tmp() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("wylde-org-test")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap()
    }

    async fn registry_guard() -> MutexGuard<'static, ()> {
        static LOCK: AsyncMutex<()> = AsyncMutex::const_new(());
        LOCK.lock().await
    }

    #[tokio::test]
    async fn install_registers_all_actions() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let actions = list_actions();
        for n in ALL_ACTIONS {
            assert!(actions.contains(&n.to_string()), "missing {n}");
        }
        reset_for_tests();
    }

    #[tokio::test]
    async fn capabilities_declares_safety_posture() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let reply = dispatch_action(json!({
            "action": "organize.capabilities",
            "payload": null,
        }))
        .await;
        assert!(reply.ok);
        assert_eq!(reply.data["trash"]["hard_delete"], false);
        assert_eq!(reply.data["trash"]["mode"], "os_recycle_bin");
        assert_eq!(reply.data["undo"]["journal"], true);
        assert!(reply.data["categories"].is_array());
        reset_for_tests();
    }

    #[tokio::test]
    async fn propose_on_a_tempdir_returns_a_plan() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let td = wylde_tmp();
        std::fs::write(td.path().join("a.pdf"), "p").unwrap();
        let reply = dispatch_action(json!({
            "action": "organize.propose",
            "payload": {
                "tier": "user_data",
                "roots": [td.path().to_string_lossy()],
                "options": { "junk": true, "dedup": true }
            },
        }))
        .await;
        assert!(reply.ok, "propose failed: {:?}", reply.error);
        assert!(reply.data["plan_id"].is_string());
        assert!(reply.data["ops"].is_array());
        reset_for_tests();
    }

    #[tokio::test]
    async fn drive_tier_without_confirmation_is_gated() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let td = wylde_tmp();
        let reply = dispatch_action(json!({
            "action": "organize.propose",
            "payload": {
                "tier": "drive",
                "roots": [td.path().to_string_lossy()],
                "opt_in": true
            },
        }))
        .await;
        assert!(!reply.ok);
        assert_eq!(reply.error.unwrap().code, "scope_typed_confirmation_required");
        reset_for_tests();
    }

    #[tokio::test]
    async fn apply_without_plan_is_bad_request() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let reply = dispatch_action(json!({
            "action": "organize.apply",
            "payload": {},
        }))
        .await;
        assert!(!reply.ok);
        assert_eq!(reply.error.unwrap().code, "bad_request");
        reset_for_tests();
    }

    #[tokio::test]
    async fn maintain_status_is_deferred() {
        let _g = registry_guard().await;
        reset_for_tests();
        install();
        let reply = dispatch_action(json!({
            "action": "organize.maintain.status",
            "payload": null,
        }))
        .await;
        assert!(reply.ok);
        assert_eq!(reply.data["enabled"], false);
        assert_eq!(reply.data["phase"], "1.1");
        reset_for_tests();
    }
}
