//! Brokered LLM grouping for the files the deterministic categoriser can't
//! place (§3.1).
//!
//! ┌─────────────────────────────────────────────────────────────────────┐
//! │ DIRECTIVE: inference is reached through the BROKER, never direct.    │
//! │ This module calls the `wylde-ollama` service pipe                    │
//! │   ipc::call_action("wylde-ollama", "ollama.chat", { .. })           │
//! │ and MUST NOT POST to http://127.0.0.1:11434 (raw Ollama).           │
//! │ `ollama.chat` acquires a VRAM-broker lease and reuses the resident, │
//! │ keep-alive'd model. A Service reaches it by calling the owning      │
//! │ service's pipe directly — the documented brokered path.             │
//! └─────────────────────────────────────────────────────────────────────┘
//!
//! It is a pure ENHANCEMENT: the deterministic pipeline works fully without it,
//! and any failure (broker down, model absent, malformed reply, timeout) is
//! swallowed into "no suggestions" so a propose never fails because the LLM was
//! unavailable.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::categorize::ALL_CATEGORIES;

/// Per-call ceiling so a stuck broker can't hang `organize.propose`.
const CHAT_TIMEOUT: Duration = Duration::from_secs(45);

/// Ask the brokered model to bucket each uncategorised file name into one of
/// the known [`ALL_CATEGORIES`] (or skip it). Returns `path -> category`. Never
/// errors outward — an unreachable / unhelpful broker yields an empty map.
///
/// `model: None` lets the broker reuse whatever model is resident.
pub async fn classify_ambiguous(
    paths: &[String],
    model: Option<&str>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if paths.is_empty() {
        return out;
    }

    let names: Vec<&str> = paths
        .iter()
        .map(|p| Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p.as_str()))
        .collect();

    let system = format!(
        "You sort files into folders. Reply with ONLY a JSON object mapping each \
         given file name to exactly one of these categories: {}. If a file fits \
         none, map it to \"\". No prose.",
        ALL_CATEGORIES.join(", ")
    );
    let user = format!("File names:\n{}", names.join("\n"));

    let mut body = json!({
        "stream": false,
        "format": "json",
        "keep_alive": "24h",
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    if let Some(m) = model {
        body["model"] = json!(m);
    }

    let call = wylde_shared::ipc::call_action("wylde-ollama", "ollama.chat", body);
    let reply = match tokio::time::timeout(CHAT_TIMEOUT, call).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::info!("organize: LLM grouping unavailable (broker error): {e}");
            return out;
        }
        Err(_) => {
            tracing::info!("organize: LLM grouping timed out — skipping");
            return out;
        }
    };

    // `ollama.chat` returns { message: { content: "<json string>" }, ... }.
    let content = reply
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let parsed: Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(_) => {
            tracing::info!("organize: LLM reply was not parseable JSON — skipping");
            return out;
        }
    };
    let Some(map) = parsed.as_object() else {
        return out;
    };

    // Map returned names back to the full input paths; keep only valid,
    // non-empty categories.
    for p in paths {
        let name = Path::new(p)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(p.as_str());
        if let Some(cat) = map.get(name).and_then(Value::as_str) {
            if !cat.is_empty() && ALL_CATEGORIES.contains(&cat) {
                out.insert(p.clone(), cat.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_input_is_empty_output() {
        assert!(classify_ambiguous(&[], None).await.is_empty());
    }

    #[tokio::test]
    async fn unreachable_broker_yields_empty_not_error() {
        // No `wylde-ollama` pipe in the test env — the call fails, and we must
        // degrade to an empty map (propose never fails on a missing broker).
        let paths = vec!["C:/Users/x/Downloads/mystery.xyzq".to_string()];
        let out = classify_ambiguous(&paths, None).await;
        assert!(out.is_empty());
    }
}
