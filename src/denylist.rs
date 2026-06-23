//! The protected-path denylist — the hard, always-on safety floor that **no
//! scope tier can override**.
//!
//! Two layers, both enforced authoritatively in the engine (and surfaced to the
//! panel), every time — at propose AND again at apply (defence in depth):
//!
//!   1. **Structural rules** (always on, machine-independent): drive roots
//!      themselves, `$Recycle.Bin`, `System Volume Information`, the
//!      pagefile/hiberfile/swapfile, and any hidden/system-attributed or
//!      dot-prefixed component. These hold even in the test constructor.
//!   2. **Protected roots** (prefix match): OS dirs (`C:\Windows`, …), installed
//!      programs (`Program Files`, `ProgramData`), credential / app-state
//!      subtrees (`AppData`, `.ssh`), and Wylde's own footprint (`WYLDE_ROOT`,
//!      the service data dir). [`Denylist::from_env`] derives these from the
//!      machine; tests pass explicit roots.
//!
//! The policy is **deny-by-default for anything ambiguous near a protected
//! zone**: a path is protected if it equals, or is *under*, OR *contains* a
//! protected root (so you can't reorganize INTO `C:\Windows` either). Users may
//! only ever *extend* the denylist (additive "never touch" set), never shrink
//! it.

use std::path::{Component, Path, PathBuf};

/// The protected-path checker. Build with [`Denylist::from_env`] in the running
/// service; [`Denylist::with_roots`] in tests.
#[derive(Debug, Clone, Default)]
pub struct Denylist {
    /// Absolute, normalised protected roots. A path equal-to / under / above
    /// any of these is refused.
    roots: Vec<PathBuf>,
}

impl Denylist {
    /// Derive the protected roots from the environment: the Windows dir,
    /// Program Files (x86), ProgramData, the user's AppData + `.ssh`, and
    /// Wylde's own footprint (`WYLDE_ROOT`, `WYLDE_ORGANIZE_DATA_DIR`).
    pub fn from_env() -> Self {
        let mut roots: Vec<PathBuf> = Vec::new();
        // Machine-wide protected roots from the environment.
        for var in [
            "WINDIR",
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "ProgramData",
            "WYLDE_ROOT",
            "WYLDE_ORGANIZE_DATA_DIR",
            "LOCALAPPDATA",
            "APPDATA",
        ] {
            if let Some(v) = std::env::var_os(var) {
                let p = PathBuf::from(v);
                if !p.as_os_str().is_empty() {
                    roots.push(p);
                }
            }
        }

        // User-profile-relative protected subtrees: app state + credentials.
        if let Some(profile) =
            std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
        {
            let home = PathBuf::from(profile);
            for sub in ["AppData", ".ssh", ".aws", ".gnupg", ".config/gcloud"] {
                roots.push(home.join(sub));
            }
        }

        Self { roots: roots.into_iter().map(|p| normalize(&p)).collect() }
    }

    /// Build a denylist with an explicit protected-root set (tests / custom
    /// "never touch" additions). The structural rules still apply on top.
    pub fn with_roots(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self { roots: roots.into_iter().map(|p| normalize(&p)).collect() }
    }

    /// Append additional protected roots (the user-editable, additive-only
    /// "never touch" set — §4.2 / OQ-2). Never removes existing protection.
    pub fn extend_roots(&mut self, roots: impl IntoIterator<Item = PathBuf>) {
        for r in roots {
            self.roots.push(normalize(&r));
        }
    }

    /// `Some(reason)` if `path` is protected and must not be moved / renamed /
    /// trashed (or reorganized into); `None` if it is safe to operate on.
    pub fn protected_reason(&self, path: &Path) -> Option<String> {
        let np = normalize(path);

        // ── Layer 1: structural rules (machine-independent) ──────────────
        // A drive root itself — organize WITHIN, never relocate the root.
        if is_drive_root(&np) {
            return Some("protected: drive_root".into());
        }
        // Component-wise structural denials. Catches system junk + hidden /
        // dot-prefixed components anywhere in the path.
        for comp in np.components() {
            if let Component::Normal(os) = comp {
                let name = os.to_string_lossy();
                let lower = name.to_ascii_lowercase();
                if lower == "$recycle.bin"
                    || lower == "system volume information"
                    || lower == "$winre_backup_partition.marker"
                    || lower == "recovery"
                {
                    return Some("protected: system_directory".into());
                }
                if matches!(
                    lower.as_str(),
                    "pagefile.sys" | "hiberfil.sys" | "swapfile.sys" | "dumpstack.log.tmp"
                ) {
                    return Some("protected: system_file".into());
                }
                // Hidden / dot-prefixed component (the blanket hidden-skip).
                // `.` and `..` never appear after normalize().
                if name.starts_with('.') {
                    return Some("protected: hidden_or_dotfile".into());
                }
            }
        }
        // Windows hidden/system file attribute (best-effort; absent off-Windows).
        if has_hidden_or_system_attr(&np) {
            return Some("protected: hidden_or_system_attr".into());
        }

        // ── Layer 2: protected roots (prefix / containment match) ────────
        for root in &self.roots {
            // `path` is under `root`  (e.g. C:\Windows\System32\x)  OR
            // `path` == `root`        (e.g. C:\Windows)             OR
            // `path` is an ancestor of `root` (e.g. organizing C:\ would move
            //   C:\Windows) — deny-by-default near the zone.
            if starts_with(&np, root) || starts_with(root, &np) {
                return Some(format!("protected: {}", zone_label(root)));
            }
        }
        None
    }

    /// Convenience: is this path safe to operate on?
    pub fn is_protected(&self, path: &Path) -> bool {
        self.protected_reason(path).is_some()
    }

    /// Number of protected roots configured (diagnostics / capabilities).
    pub fn root_count(&self) -> usize {
        self.roots.len()
    }
}

/// Whether `path` is a bare drive root (`C:\`, `D:\`, or a Unix `/`).
fn is_drive_root(path: &Path) -> bool {
    let comps: Vec<Component> = path.components().collect();
    match comps.as_slice() {
        // Windows `C:\` => [Prefix, RootDir]; Unix `/` => [RootDir].
        [Component::Prefix(_), Component::RootDir] => true,
        [Component::RootDir] => true,
        [Component::Prefix(_)] => true,
        _ => false,
    }
}

/// A short label for a protected root (best-effort categorisation for the UI).
fn zone_label(root: &Path) -> &'static str {
    let s = root.to_string_lossy().to_ascii_lowercase();
    if s.contains("windows") || s.contains("system32") {
        "os_directory"
    } else if s.contains("program files") || s.contains("programdata") || s.contains("programw6432")
    {
        "installed_programs"
    } else if s.contains("appdata") {
        "app_state"
    } else if s.contains(".ssh") || s.contains(".gnupg") || s.contains(".aws") || s.contains("gcloud")
    {
        "credentials"
    } else if s.contains("wylde") {
        "wylde_footprint"
    } else {
        "protected_root"
    }
}

/// Best-effort Windows hidden/system attribute check. `false` everywhere off
/// Windows and on any path we can't stat.
#[cfg(windows)]
fn has_hidden_or_system_attr(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            let a = m.file_attributes();
            a & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn has_hidden_or_system_attr(_path: &Path) -> bool {
    false
}

/// Case-insensitive (on Windows) prefix test over path components — `child`
/// is at or under `parent`.
fn starts_with(child: &Path, parent: &Path) -> bool {
    let cc: Vec<_> = child.components().collect();
    let pc: Vec<_> = parent.components().collect();
    if pc.len() > cc.len() {
        return false;
    }
    pc.iter().zip(&cc).all(|(a, b)| comp_eq(a, b))
}

fn comp_eq(a: &Component, b: &Component) -> bool {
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
}

/// Strip the Windows verbatim (`\\?\`) prefix and drop any `.` / `..`
/// components so prefix comparison is reliable. Not a canonicalize — works on
/// non-existent paths (a plan's `to` may not exist yet).
fn normalize(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .or_else(|| s.strip_prefix(r"\\?\").map(|r| r.to_owned()))
        .unwrap_or_else(|| s.into_owned());
    let raw = PathBuf::from(s);
    let mut out = PathBuf::new();
    for c in raw.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl() -> Denylist {
        Denylist::with_roots([
            PathBuf::from(r"C:\Windows"),
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Users\x\AppData"),
            PathBuf::from(r"C:\Wylde"),
        ])
    }

    #[test]
    fn rejects_os_and_program_dirs_and_subpaths() {
        let d = dl();
        assert!(d.is_protected(Path::new(r"C:\Windows")));
        assert!(d.is_protected(Path::new(r"C:\Windows\System32\kernel32.dll")));
        assert!(d.is_protected(Path::new(r"C:\Program Files\App\app.exe")));
        assert!(d.is_protected(Path::new(r"C:\Users\x\AppData\Roaming\app\state.db")));
        assert!(d.is_protected(Path::new(r"C:\Wylde\data\organize\undo-journal.jsonl")));
    }

    #[test]
    fn allows_genuine_user_data() {
        let d = dl();
        assert!(!d.is_protected(Path::new(r"C:\Users\x\Downloads\report.pdf")));
        assert!(!d.is_protected(Path::new(r"C:\Users\x\Documents\notes.txt")));
        assert!(!d.is_protected(Path::new(r"D:\Media\movie.mkv")));
    }

    #[test]
    fn drive_root_itself_is_protected() {
        let d = dl();
        assert!(d.is_protected(Path::new(r"C:\")));
        assert!(d.is_protected(Path::new(r"D:\")));
        // Unix root, for the off-Windows test runner.
        assert!(d.is_protected(Path::new("/")));
    }

    #[test]
    fn structural_rules_hold_without_any_roots() {
        // Even an EMPTY denylist refuses system junk + dotfiles + drive roots.
        let d = Denylist::with_roots([]);
        assert!(d.is_protected(Path::new(r"C:\$Recycle.Bin\x")));
        assert!(d.is_protected(Path::new(r"D:\System Volume Information\y")));
        assert!(d.is_protected(Path::new(r"C:\pagefile.sys")));
        assert!(d.is_protected(Path::new(r"C:\Users\x\Downloads\.env")));
        assert!(d.is_protected(Path::new(r"C:\Users\x\.ssh\id_rsa")));
        assert!(d.is_protected(Path::new(r"C:\")));
        // A normal file is fine under an empty root set.
        assert!(!d.is_protected(Path::new(r"C:\Users\x\Downloads\a.pdf")));
    }

    #[test]
    fn cannot_reorganize_into_a_protected_zone() {
        // A plan whose destination is inside Windows must be refused — even
        // though the *file being moved* is innocent.
        let d = dl();
        assert!(d.is_protected(Path::new(r"C:\Windows\Temp\smuggled.pdf")));
    }

    #[test]
    fn organizing_a_drive_root_would_touch_windows_so_is_denied() {
        // `C:\` is an ancestor of `C:\Windows` (a protected root) — the
        // ancestor-containment rule denies it (you can't organize a root whose
        // children include a protected zone).
        let d = dl();
        assert!(d.is_protected(Path::new(r"C:\")));
    }

    #[test]
    fn case_insensitive_on_windows() {
        let d = dl();
        #[cfg(windows)]
        assert!(d.is_protected(Path::new(r"c:\windows\system32\x")));
    }

    #[test]
    fn reason_is_descriptive() {
        let d = dl();
        let r = d.protected_reason(Path::new(r"C:\Windows\x")).unwrap();
        assert!(r.starts_with("protected:"), "got {r}");
    }
}
