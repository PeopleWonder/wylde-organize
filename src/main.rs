//! wylde-organize service entry point.
//!
//! Four-phase startup, the same shape as `wylde-tabulate` / `wylde-images` /
//! `wylde-ollama`: configure_logging -> ManifestWriter::write -> start_heartbeat
//! -> register actions -> ipc::serve, then `mark_stopped` on shutdown.
//!
//! Discovery: this binary lives at `Services/wylde-organize/wylde-organize.exe`
//! beside its `manifest.json`. The lifecycle daemon's registry walk descends
//! into `Services/*`, reads the manifest, and (when `enabled:true`) spawns this
//! binary via `start_discovered`, injecting `WYLDE_ROOT`, `WYLDE_SERVICE_NAME`,
//! and `WYLDE_ORGANIZE_DATA_DIR`. No edit to Core is needed to install/remove it.

use std::time::Duration;

use anyhow::Result;
use serde_json::json;
use tracing::Level;
use wylde_shared::ipc;
use wylde_shared::logging::configure_logging;
use wylde_shared::manifest::ManifestWriter;

use wylde_organize::config::Config;

const SERVICE_NAME: &str = "wylde-organize";

#[tokio::main]
async fn main() -> Result<()> {
    // PHASE 1 — logging.
    configure_logging(Some(SERVICE_NAME), Level::INFO);
    tracing::info!("wylde-organize: starting (whole-PC file organizer; safety-spine active)");

    let cfg = Config::get();
    // Ensure the data home (undo journal lives here) exists.
    if let Err(e) = std::fs::create_dir_all(&cfg.data_dir) {
        tracing::warn!("wylde-organize: could not create data dir {:?}: {e}", cfg.data_dir);
    }

    // PHASE 2 — manifest (identity; runtime doc at
    // data/manifests/wylde-organize.json). Pipe-only liveness, port=None.
    let manifest = ManifestWriter::write(
        SERVICE_NAME,
        None,
        "standard",
        "Whole-PC file organizer: propose -> review -> apply (recycle-bin, journaled) -> undo. Safety-first.",
        json!({
            "wylde_organize": {
                "actions": [
                    "organize.propose",
                    "organize.scan_removals",
                    "organize.apply",
                    "organize.undo",
                    "organize.maintain.status",
                    "organize.capabilities",
                ],
                "data_dir": cfg.data_dir.display().to_string(),
                "trash": "os_recycle_bin",
                "status": "v1",
            },
        }),
        Some("rust:wylde-organize"),
    )?;

    // PHASE 3 — heartbeat.
    let _heartbeat = manifest.start_heartbeat(Duration::from_secs(60));

    // Register the action surface (must precede serve so the contract write at
    // serve() sees them).
    wylde_organize::install();

    tracing::info!(
        "wylde-organize: actions registered; opening pipe at \\\\.\\pipe\\wylde-organize"
    );

    // PHASE 4 — serve until Ctrl-C / SIGTERM.
    let serve_fut = ipc::serve(SERVICE_NAME, None);
    tokio::select! {
        result = serve_fut => {
            if let Err(e) = result {
                tracing::error!("wylde-organize: serve() exited with error: {e}");
            }
        }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("wylde-organize: ctrl-c received, shutting down");
        }
    }

    wylde_organize::stop();
    if let Err(e) = manifest.mark_stopped() {
        tracing::warn!("wylde-organize: mark_stopped failed: {e}");
    }
    Ok(())
}
