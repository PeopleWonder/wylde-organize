//! The trash abstraction — the single seam through which removals happen.
//!
//! Removals go to the **OS recycle bin, never a hard delete** (§4.3). The
//! engine has NO `std::fs::remove_file` / `remove_dir` removal path; every
//! removal flows through a [`Trasher`]. That makes the "trash, never delete"
//! guarantee structural (not a convention) AND testable: production wires
//! [`OsTrasher`] (the `trash` crate -> recycle bin); tests wire
//! [`MoveTrasher`], which relocates into a holding dir so a test can assert the
//! file LEFT its place **and still exists** (i.e. was not hard-deleted) without
//! polluting the real recycle bin.

use std::path::{Path, PathBuf};

/// Where a trashed file went (for the journal / outcome).
#[derive(Debug, Clone, PartialEq)]
pub struct TrashOutcome {
    /// The original path the file lived at.
    pub original_path: String,
}

/// The removal seam. `trash` sends `path` to the recycle bin (or the test
/// double's holding dir). Implementors MUST NOT hard-delete.
pub trait Trasher: Send + Sync {
    fn trash(&self, path: &Path) -> Result<TrashOutcome, String>;
    /// A short identifier for diagnostics ("os_recycle_bin" / "move_holding").
    fn kind(&self) -> &'static str;
}

/// Production trasher — routes to the OS recycle bin via the `trash` crate.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsTrasher;

impl Trasher for OsTrasher {
    fn trash(&self, path: &Path) -> Result<TrashOutcome, String> {
        trash::delete(path).map_err(|e| format!("recycle-bin send failed: {e}"))?;
        Ok(TrashOutcome {
            original_path: path.to_string_lossy().into_owned(),
        })
    }
    fn kind(&self) -> &'static str {
        "os_recycle_bin"
    }
}

/// Test / headless double — moves the target into a holding directory instead
/// of the recycle bin. The file is NOT destroyed (so a test can prove
/// not-hard-deleted), and it can be restored from the holding dir by undo logic
/// under test.
#[derive(Debug, Clone)]
pub struct MoveTrasher {
    holding: PathBuf,
}

impl MoveTrasher {
    pub fn new(holding: impl Into<PathBuf>) -> Self {
        Self { holding: holding.into() }
    }

    /// Where a given original path was relocated to inside the holding dir.
    pub fn holding_path_for(&self, original: &Path) -> PathBuf {
        let name = original
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        self.holding.join(name)
    }
}

impl Trasher for MoveTrasher {
    fn trash(&self, path: &Path) -> Result<TrashOutcome, String> {
        std::fs::create_dir_all(&self.holding).map_err(|e| e.to_string())?;
        let dest = self.holding_path_for(path);
        std::fs::rename(path, &dest)
            .or_else(|_| {
                // Cross-volume fallback: copy then remove the source.
                std::fs::copy(path, &dest)
                    .and_then(|_| std::fs::remove_file(path))
                    .map(|_| ())
            })
            .map_err(|e| format!("holding-move failed: {e}"))?;
        Ok(TrashOutcome {
            original_path: path.to_string_lossy().into_owned(),
        })
    }
    fn kind(&self) -> &'static str {
        "move_holding"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn move_trasher_relocates_without_destroying() {
        let td = tempdir().unwrap();
        let holding = td.path().join("_holding");
        let f = td.path().join("victim.txt");
        std::fs::write(&f, "bytes").unwrap();
        let t = MoveTrasher::new(&holding);
        let out = t.trash(&f).unwrap();
        // Original is gone from its place …
        assert!(!f.exists());
        // … but NOT hard-deleted — it lives in the holding dir.
        assert!(t.holding_path_for(Path::new(&out.original_path)).exists());
        assert_eq!(out.original_path, f.to_string_lossy());
    }
}
