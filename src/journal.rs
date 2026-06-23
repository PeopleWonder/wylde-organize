//! The append-only **undo journal** — the one thing the organizer persists
//! (§6.1). Organizing folders is otherwise stateless; the journal exists solely
//! so an applied plan can be reversed, and so undo survives a service restart.
//!
//! Format: JSON Lines at `<data_dir>/undo-journal.jsonl`, one
//! [`JournalEntry`] per applied plan, appended newest-last. It is NOT a
//! database and NOT the RAG index — just a log. Old entries age out by a simple
//! keep-last-N retention ([`Journal::append`], OQ-5 default 20).

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plan::OpKind;

/// Keep at most this many applied-plan entries (OQ-5: last 20, no time limit).
pub const DEFAULT_RETENTION: usize = 20;

/// One executed operation, with everything undo needs to reverse it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalOp {
    pub kind: OpKind,
    /// For Move/Rename: the original location to restore to. None for Mkdir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Where it ended up (the created dir, or the move/rename destination).
    pub to: String,
    /// Whether this op actually executed (failed ops are journaled too, so the
    /// record is complete, but undo skips them).
    pub applied: bool,
}

/// One executed op that sent a file to the recycle bin. Trashing is journaled
/// separately from reversible Move/Rename/Mkdir because restoring from the OS
/// recycle bin is best-effort (§8) — undo attempts it but never guarantees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrashedOp {
    /// The path the file used to live at.
    pub original_path: String,
    pub applied: bool,
}

/// One applied plan's full record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    /// The plan id — doubles as the undo token.
    pub plan_id: String,
    /// Epoch seconds at apply time.
    pub applied_at: f64,
    pub scope_tier: String,
    pub roots: Vec<String>,
    /// Move/Rename/Mkdir ops, in execution order (undo reverses them).
    pub ops: Vec<JournalOp>,
    /// Recycle-bin removals (best-effort restore on undo).
    pub trashed: Vec<TrashedOp>,
    /// Set once this plan has been undone, so a second undo is a no-op.
    #[serde(default)]
    pub undone: bool,
}

/// A handle to the on-disk journal file. Cheap to construct; every mutation
/// reads + rewrites the file under the retention cap (the journal is tiny —
/// last-N plans — so this is fine and keeps it crash-consistent line-by-line).
#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
    retention: usize,
}

impl Journal {
    /// Open (do not create) the journal at `<data_dir>/undo-journal.jsonl`.
    pub fn in_dir(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("undo-journal.jsonl"),
            retention: DEFAULT_RETENTION,
        }
    }

    /// Override the keep-last-N retention (tests).
    pub fn with_retention(mut self, n: usize) -> Self {
        self.retention = n;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read every entry (oldest-first). Tolerant of a torn final line (returns
    /// what parsed); missing file => empty.
    pub fn read_all(&self) -> Vec<JournalEntry> {
        let Ok(file) = File::open(&self.path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<JournalEntry>(line) {
                out.push(entry);
            }
        }
        out
    }

    /// Append `entry`, then enforce keep-last-N retention by rewriting the file.
    /// Creates the parent dir if needed.
    pub fn append(&self, entry: &JournalEntry) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut all = self.read_all();
        all.push(entry.clone());
        let start = all.len().saturating_sub(self.retention);
        self.rewrite(&all[start..])
    }

    /// Find an entry by plan id / undo token.
    pub fn find(&self, plan_id: &str) -> Option<JournalEntry> {
        self.read_all().into_iter().find(|e| e.plan_id == plan_id)
    }

    /// Replace the stored entry with the same `plan_id` (used to flip `undone`
    /// after a successful undo). No-op if not present.
    pub fn replace(&self, updated: &JournalEntry) -> std::io::Result<()> {
        let mut all = self.read_all();
        let mut found = false;
        for e in all.iter_mut() {
            if e.plan_id == updated.plan_id {
                *e = updated.clone();
                found = true;
            }
        }
        if found {
            self.rewrite(&all)?;
        }
        Ok(())
    }

    /// The most recently applied entry (for "undo last").
    pub fn latest(&self) -> Option<JournalEntry> {
        self.read_all().pop()
    }

    fn rewrite(&self, entries: &[JournalEntry]) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Write to a temp sibling then rename, so a crash never leaves a torn
        // journal.
        let tmp = self.path.with_extension("jsonl.tmp");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)?;
            for e in entries {
                let line = serde_json::to_string(e)?;
                f.write_all(line.as_bytes())?;
                f.write_all(b"\n")?;
            }
            f.flush()?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn entry(id: &str) -> JournalEntry {
        JournalEntry {
            plan_id: id.into(),
            applied_at: 1.0,
            scope_tier: "user_data".into(),
            roots: vec![],
            ops: vec![JournalOp {
                kind: OpKind::Mkdir,
                from: None,
                to: "d".into(),
                applied: true,
            }],
            trashed: vec![],
            undone: false,
        }
    }

    #[test]
    fn append_and_read_round_trip() {
        let td = tempdir().unwrap();
        let j = Journal::in_dir(td.path());
        assert!(j.read_all().is_empty());
        j.append(&entry("p1")).unwrap();
        j.append(&entry("p2")).unwrap();
        let all = j.read_all();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].plan_id, "p1");
        assert_eq!(j.latest().unwrap().plan_id, "p2");
        assert_eq!(j.find("p1").unwrap().plan_id, "p1");
        assert!(j.find("nope").is_none());
    }

    #[test]
    fn retention_keeps_last_n() {
        let td = tempdir().unwrap();
        let j = Journal::in_dir(td.path()).with_retention(2);
        for i in 0..5 {
            j.append(&entry(&format!("p{i}"))).unwrap();
        }
        let all = j.read_all();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].plan_id, "p3");
        assert_eq!(all[1].plan_id, "p4");
    }

    #[test]
    fn replace_flips_undone() {
        let td = tempdir().unwrap();
        let j = Journal::in_dir(td.path());
        j.append(&entry("p1")).unwrap();
        let mut e = j.find("p1").unwrap();
        e.undone = true;
        j.replace(&e).unwrap();
        assert!(j.find("p1").unwrap().undone);
    }

    #[test]
    fn survives_restart_via_disk() {
        let td = tempdir().unwrap();
        {
            let j = Journal::in_dir(td.path());
            j.append(&entry("persisted")).unwrap();
        }
        // Fresh handle = fresh "process".
        let j2 = Journal::in_dir(td.path());
        assert_eq!(j2.find("persisted").unwrap().plan_id, "persisted");
    }
}
