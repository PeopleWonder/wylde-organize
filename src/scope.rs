//! Scope tiers + gating — the first half of the safety spine (§4.1).
//!
//! Default narrow, widen only on explicit opt-in:
//!
//! | Tier          | Covers                                   | Gate                              |
//! |---------------|------------------------------------------|-----------------------------------|
//! | `UserData`    | Documents/Downloads/Desktop/Pictures/…   | default-allowed                   |
//! | `UserProfile` | the whole `%USERPROFILE%` / `$HOME`      | explicit `opt_in`                 |
//! | `Drive`       | a drive root / the whole PC              | `opt_in` + TYPED confirmation     |
//!
//! Resolution always runs the candidate roots through the [`Denylist`] so a
//! protected zone is dropped before any scan — the panel sees the exact
//! resolved set, and protected drops are reported.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::denylist::Denylist;

/// The exact phrase the user must type to unlock a whole-drive / whole-PC scan.
/// Case- and whitespace-insensitive compare, but the words must match — a
/// fat-fingered "yes" can't unlock the machine's blast radius.
pub const DRIVE_CONFIRMATION_PHRASE: &str = "organize my whole drive";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeTier {
    /// User-content folders under the profile. The default.
    UserData,
    /// The entire user profile (incl. some app data — minus the denylist).
    UserProfile,
    /// A whole drive / the PC.
    Drive,
}

impl ScopeTier {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeTier::UserData => "user_data",
            ScopeTier::UserProfile => "user_profile",
            ScopeTier::Drive => "drive",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "user_data" => Some(ScopeTier::UserData),
            "user_profile" => Some(ScopeTier::UserProfile),
            "drive" => Some(ScopeTier::Drive),
            _ => None,
        }
    }
}

/// A parsed scope request from the `organize.propose` / `scan_removals`
/// payload. `roots` is optional explicit roots (e.g. a specific drive for the
/// `Drive` tier); when empty, the tier's default roots are used.
#[derive(Debug, Clone)]
pub struct ScopeRequest {
    pub tier: ScopeTier,
    pub roots: Vec<PathBuf>,
    pub opt_in: bool,
    pub typed_confirmation: Option<String>,
}

/// Why a scope request was refused — distinct codes so the panel can prompt
/// for the right thing (toggle the opt-in vs. type the phrase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeError {
    /// A broader tier was requested without `opt_in: true`.
    OptInRequired { tier: ScopeTier },
    /// The `Drive` tier needs the typed confirmation phrase and it was wrong /
    /// missing.
    TypedConfirmationRequired,
    /// After denylist filtering, nothing was left to scan (or no roots exist).
    NoEligibleRoots,
}

impl ScopeError {
    pub fn code(&self) -> &'static str {
        match self {
            ScopeError::OptInRequired { .. } => "scope_opt_in_required",
            ScopeError::TypedConfirmationRequired => "scope_typed_confirmation_required",
            ScopeError::NoEligibleRoots => "scope_no_eligible_roots",
        }
    }

    pub fn message(&self) -> String {
        match self {
            ScopeError::OptInRequired { tier } => format!(
                "the `{}` scope must be explicitly opted into (set opt_in:true)",
                tier.as_str()
            ),
            ScopeError::TypedConfirmationRequired => format!(
                "the whole-drive scope requires typing the exact phrase \"{DRIVE_CONFIRMATION_PHRASE}\" to confirm"
            ),
            ScopeError::NoEligibleRoots => {
                "no eligible roots after the protected-path denylist — nothing to scan".into()
            }
        }
    }
}

/// The resolved, gated, denylist-filtered scan target.
#[derive(Debug, Clone)]
pub struct ResolvedScope {
    pub tier: ScopeTier,
    /// The roots that survived gating + denylist filtering — what the scan runs.
    pub roots: Vec<PathBuf>,
    /// Candidate roots dropped because they were protected (for transparency).
    pub dropped_protected: Vec<PathBuf>,
}

/// Gate + resolve a [`ScopeRequest`] into a [`ResolvedScope`], or a typed
/// [`ScopeError`]. This is the single chokepoint every scan goes through.
pub fn resolve(req: &ScopeRequest, denylist: &Denylist) -> Result<ResolvedScope, ScopeError> {
    // ── Tier gating ──────────────────────────────────────────────────────
    match req.tier {
        ScopeTier::UserData => {}
        ScopeTier::UserProfile => {
            if !req.opt_in {
                return Err(ScopeError::OptInRequired { tier: req.tier });
            }
        }
        ScopeTier::Drive => {
            if !req.opt_in {
                return Err(ScopeError::OptInRequired { tier: req.tier });
            }
            let ok = req
                .typed_confirmation
                .as_deref()
                .map(phrase_matches)
                .unwrap_or(false);
            if !ok {
                return Err(ScopeError::TypedConfirmationRequired);
            }
        }
    }

    // ── Candidate roots ──────────────────────────────────────────────────
    let candidates: Vec<PathBuf> = if !req.roots.is_empty() {
        req.roots.clone()
    } else {
        default_roots(req.tier)
    };

    // ── Denylist filtering — a protected candidate is dropped, reported ──
    let mut roots = Vec::new();
    let mut dropped_protected = Vec::new();
    for c in candidates {
        // Only keep roots that actually exist on disk and aren't protected.
        if denylist.is_protected(&c) {
            dropped_protected.push(c);
        } else if c.is_dir() {
            roots.push(c);
        }
        // Non-existent, non-protected candidates are silently skipped (a user
        // may not have a `Music` folder, say) — not an error.
    }

    if roots.is_empty() {
        return Err(ScopeError::NoEligibleRoots);
    }

    Ok(ResolvedScope { tier: req.tier, roots, dropped_protected })
}

/// Compare a user-typed confirmation against the required phrase —
/// case-insensitive, whitespace-collapsed, but word-exact.
pub fn phrase_matches(typed: &str) -> bool {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };
    norm(typed) == norm(DRIVE_CONFIRMATION_PHRASE)
}

/// The default roots for a tier (env-derived). `UserData` is the curated set of
/// user-content folders; `UserProfile` is the whole home; `Drive` has no
/// default (the user must name the drive) so it returns empty.
pub fn default_roots(tier: ScopeTier) -> Vec<PathBuf> {
    let home = home_dir();
    match tier {
        ScopeTier::UserData => {
            let Some(home) = home else { return Vec::new() };
            [
                "Documents",
                "Downloads",
                "Desktop",
                "Pictures",
                "Music",
                "Videos",
            ]
            .iter()
            .map(|s| home.join(s))
            .collect()
        }
        ScopeTier::UserProfile => home.into_iter().collect(),
        // No safe default for a whole-drive scan — the user names the drive
        // explicitly via `roots`, then types the confirmation phrase.
        ScopeTier::Drive => Vec::new(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Temp dir with a NON-dot prefix — `tempfile`'s default `.tmp*` name would
    /// trip the denylist's (correct) dot-component protection, which never
    /// fires on a real user-data root.
    fn wylde_tmp() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("wylde-org-test").tempdir().unwrap()
    }

    fn open_denylist() -> Denylist {
        Denylist::with_roots([])
    }

    #[test]
    fn user_data_is_allowed_without_opt_in() {
        let td = wylde_tmp();
        let req = ScopeRequest {
            tier: ScopeTier::UserData,
            roots: vec![td.path().to_path_buf()],
            opt_in: false,
            typed_confirmation: None,
        };
        let r = resolve(&req, &open_denylist()).unwrap();
        assert_eq!(r.tier, ScopeTier::UserData);
        assert_eq!(r.roots.len(), 1);
    }

    #[test]
    fn user_profile_requires_opt_in() {
        let td = wylde_tmp();
        let mut req = ScopeRequest {
            tier: ScopeTier::UserProfile,
            roots: vec![td.path().to_path_buf()],
            opt_in: false,
            typed_confirmation: None,
        };
        assert_eq!(
            resolve(&req, &open_denylist()).unwrap_err(),
            ScopeError::OptInRequired { tier: ScopeTier::UserProfile }
        );
        req.opt_in = true;
        assert!(resolve(&req, &open_denylist()).is_ok());
    }

    #[test]
    fn drive_requires_opt_in_and_typed_phrase() {
        let td = wylde_tmp();
        let base = ScopeRequest {
            tier: ScopeTier::Drive,
            roots: vec![td.path().to_path_buf()],
            opt_in: true,
            typed_confirmation: None,
        };
        // opt_in but no phrase -> typed confirmation required.
        assert_eq!(
            resolve(&base, &open_denylist()).unwrap_err(),
            ScopeError::TypedConfirmationRequired
        );
        // Wrong phrase -> still refused.
        let wrong = ScopeRequest {
            typed_confirmation: Some("yes do it".into()),
            ..base.clone()
        };
        assert_eq!(
            resolve(&wrong, &open_denylist()).unwrap_err(),
            ScopeError::TypedConfirmationRequired
        );
        // Correct phrase (case / spacing insensitive) -> allowed.
        let ok = ScopeRequest {
            typed_confirmation: Some("  Organize  MY  whole DRIVE ".into()),
            ..base.clone()
        };
        assert!(resolve(&ok, &open_denylist()).is_ok());
        // No opt_in -> opt-in required wins first.
        let no_opt = ScopeRequest { opt_in: false, ..ok.clone() };
        assert_eq!(
            resolve(&no_opt, &open_denylist()).unwrap_err(),
            ScopeError::OptInRequired { tier: ScopeTier::Drive }
        );
    }

    #[test]
    fn protected_roots_are_dropped_not_scanned() {
        let td = wylde_tmp();
        let good = td.path().join("Downloads");
        std::fs::create_dir(&good).unwrap();
        let denylist = Denylist::with_roots([td.path().join("AppData")]);
        let bad = td.path().join("AppData");
        std::fs::create_dir(&bad).unwrap();
        let req = ScopeRequest {
            tier: ScopeTier::UserData,
            roots: vec![good.clone(), bad.clone()],
            opt_in: false,
            typed_confirmation: None,
        };
        let r = resolve(&req, &denylist).unwrap();
        assert_eq!(r.roots, vec![good]);
        assert_eq!(r.dropped_protected, vec![bad]);
    }

    #[test]
    fn all_protected_roots_yields_no_eligible_roots() {
        let td = wylde_tmp();
        let bad = td.path().join("AppData");
        std::fs::create_dir(&bad).unwrap();
        let denylist = Denylist::with_roots([bad.clone()]);
        let req = ScopeRequest {
            tier: ScopeTier::UserData,
            roots: vec![bad],
            opt_in: false,
            typed_confirmation: None,
        };
        assert_eq!(
            resolve(&req, &denylist).unwrap_err(),
            ScopeError::NoEligibleRoots
        );
    }

    #[test]
    fn tier_str_round_trips() {
        for t in [ScopeTier::UserData, ScopeTier::UserProfile, ScopeTier::Drive] {
            assert_eq!(ScopeTier::from_str(t.as_str()), Some(t));
        }
        assert_eq!(ScopeTier::from_str("bogus"), None);
    }
}
