# wylde-organize

The autonomous **whole-PC file organizer** Service. Point it at chaos — up to a
whole drive — and it:

1. **Understands** files (deterministic signals + the shared `wylde-fswalk`
   detectors + an optional brokered-LLM grouping pass for ambiguous files).
2. **Proposes** a read-only plan: moves/renames to group loose files into typed
   folders, plus removal *candidates* (junk, duplicates, stale, temp).
3. Lets you **review/edit** the plan (nothing has happened yet).
4. **Applies** the curated plan — reversibly, batched, journaled; removals go to
   the **OS recycle bin, never a hard delete**.
5. **Undoes** an applied plan from the journal.

It is a **removable sibling Service**: Core builds and boots with or without it.
Drop this folder away and nothing in Core breaks; the Organize panel greys out
via `required_services`.

## Safety is the spine (not a setting)

Because the blast radius is the machine, every guardrail ships *with* the ops:

| Guarantee | How |
|---|---|
| **Narrow default scope** | `user_data` (Documents/Downloads/Desktop/…) by default. `user_profile` needs explicit `opt_in`. A whole **drive** needs `opt_in` **and** the typed phrase `organize my whole drive`. |
| **Hard protected-path denylist** | OS dirs, `Program Files`/`ProgramData`, `AppData`/credential subtrees, `.ssh`, Wylde's own footprint, `$Recycle.Bin`/`System Volume Information`/pagefile, hidden/system-attributed files, dot-dirs, and **drive roots themselves**. No scope tier can override it; users may only *extend* it (`WYLDE_ORGANIZE_PROTECT_EXTRA`). Deny-by-default near a protected zone (a path that is under **or contains** a protected root is refused — you can't reorganize *into* `C:\Windows` either). Enforced at propose **and re-asserted at apply**. |
| **Trash, never hard delete** | Every removal flows through the one removal seam (`trasher::Trasher`) to the OS recycle bin. The engine has **no `fs::remove_*` removal path**. |
| **Dry-run always** | `organize.propose` / `organize.scan_removals` mutate nothing. |
| **No silent overwrite** | A colliding move destination is uniquified (` (1)`, ` (2)`, …), never clobbered. |
| **Append-only undo journal** | The one persisted artifact (`<data_dir>/undo-journal.jsonl`) — powers undo across restarts. Keep-last-20 retention. Not a database, not the RAG index. |

## Verbs (`\\.\pipe\wylde-organize`)

| Verb | What |
|---|---|
| `organize.propose` | Scan a scope → read-only `OrganizationPlan` (ops + removals + skipped + stats). |
| `organize.scan_removals` | Read-only — only the removal candidates + skipped paths. |
| `organize.apply` | Execute a curated plan (re-validated, journaled, trashed). → `{applied, skipped, failed, undo_token, results}`. |
| `organize.undo` | Reverse an applied plan newest-first (best-effort recycle-bin restore). |
| `organize.maintain.status` | Maintenance-watcher status — **deferred to phase 1.1** (`{enabled:false}`). |
| `organize.capabilities` | Declare tiers + gates, denylist policy, trash mode, undo-journal, categories, LLM flag. |

### Scope payload (propose / scan_removals)

```json
{
  "tier": "user_data | user_profile | drive",
  "roots": ["C:/Users/x/Downloads"],
  "opt_in": false,
  "typed_confirmation": "organize my whole drive",
  "options": { "stale_days": 180, "organize": true, "dedup": true, "junk": true, "stale": true }
}
```

## Architecture

- **`fswalk` reuse, not storage.** The `ExclusionMatcher` (junk detection), the
  content-hash duplicate grouper, and the metadata walk come from the shared
  `wylde-fswalk` crate — the same detectors the workspaces RAG indexer uses.
  This service **never touches the RAG index**; it only borrows detection logic.
- **Brokered inference only.** Ambiguous-file grouping calls the `wylde-ollama`
  pipe (`ollama.chat`), **never** raw Ollama (`:11434`). It is a pure
  enhancement — a missing/slow broker just leaves those files ungrouped; a
  propose never fails because the LLM was unavailable.
- **Data home** is env-driven (`WYLDE_ORGANIZE_DATA_DIR`, injected by the
  lifecycle daemon). Falls back to `$WYLDE_ROOT/data/organize`.

## Configuration (env)

| Var | Default | Meaning |
|---|---|---|
| `WYLDE_ORGANIZE_DATA_DIR` | `$WYLDE_ROOT/data/organize` | Undo-journal home. |
| `WYLDE_ORGANIZE_LLM_ENABLED` | `true` | Allow the brokered grouping pass. |
| `WYLDE_ORGANIZE_LLM_MODEL` | (broker picks) | Model for `ollama.chat`. |
| `WYLDE_ORGANIZE_STALE_DAYS` | `180` | "Unused" = not modified in N days (mtime). |
| `WYLDE_ORGANIZE_PROTECT_EXTRA` | — | `;`-separated extra "never touch" paths (additive only). |

## Enabling

`manifest.json` ships `enabled: false` (safe-by-default for a whole-PC-capable
tool). Flip it to `true` to have the lifecycle daemon spawn it, then feel-test
from the Organize panel.

## Deferred (phase 1.1)

The **maintenance watcher** (auto-surface fresh suggestions over time) is
deferred. `organize.maintain.status` reports `{enabled:false, phase:"1.1"}`. When
it ships it is **suggest-only** by default.

## License

GPL-3.0-or-later — this service links the GPLv3 Wylde Core crates (`wylde-shared`,
`wylde-fswalk`).
