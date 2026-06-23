//! wylde-organize — the autonomous whole-PC file organizer Service.
//!
//! Point it at chaos (up to a whole PC) → it **understands** files (the shared
//! `wylde-fswalk` detectors + an optional brokered-LLM grouping pass) →
//! **proposes** a reviewable plan of moves/renames + removal candidates →
//! the user reviews/edits → **applies** reversibly (recycle-bin, journaled) →
//! **undo**.
//!
//! ## Safety is the spine (not a setting)
//!
//! Because the blast radius is the machine, every layer ships WITH the ops:
//!   * **Scope tiers** ([`scope`]) — default narrow (`user_data`); whole-profile
//!     is opt-in; whole-drive needs opt-in **and** a typed confirmation.
//!   * **Protected-path denylist** ([`denylist`]) — hard, non-overridable, deny-
//!     by-default near protected zones; users may only EXTEND it. Enforced at
//!     propose AND re-asserted at apply.
//!   * **Trash, never hard delete** ([`trasher`]) — removals go to the OS
//!     recycle bin through the one removal seam; the engine has no `fs::remove`
//!     removal path.
//!   * **Dry-run always** — `propose` / `scan_removals` mutate nothing.
//!   * **Append-only undo journal** ([`journal`]) — the one persisted thing,
//!     powering [`undo`] across restarts.
//!
//! Removable sibling Service — Core works with or without it. The maintenance
//! watcher is deferred to phase 1.1 (`organize.maintain.status` is a stub).

pub mod apply;
pub mod categorize;
pub mod config;
pub mod denylist;
pub mod inference;
pub mod journal;
pub mod plan;
pub mod scan;
pub mod scope;
pub mod service;
pub mod trasher;
pub mod undo;

pub use service::{install, reset_for_tests, stop};
