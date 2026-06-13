// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Tauri command surface for Node.js runtime: bundle status, per-site
// dev-server lifecycle, and per-site process status. Mirrors the shape of
// `composer_status` for the bundle presence query and dispatches to
// `domain::node` for the per-site supervision logic.

use serde::Serialize;
use tauri::State;

use crate::domain::node;
use crate::domain::process::ProcessStatus;
use crate::domain::sites;
use crate::error::{ForgeError, ForgeResult};
use crate::AppState;

/// Status of the Node bundle, mirroring `ComposerStatus` for parity.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatus {
    pub found: bool,
    pub version: Option<String>,
    pub source: Option<String>,
    pub binary: Option<String>,
}

#[tauri::command]
pub fn node_status() -> NodeStatus {
    match crate::platform::macos::detect_node() {
        Some(detected) => NodeStatus {
            found: true,
            version: detected.version,
            source: Some(detected.source),
            binary: Some(detected.binary.to_string_lossy().to_string()),
        },
        None => NodeStatus {
            found: false,
            version: None,
            source: None,
            binary: None,
        },
    }
}

#[tauri::command]
pub async fn start_node_site(state: State<'_, AppState>, id: i64) -> ForgeResult<u32> {
    let site = sites::fetch_site(&state.pool, id).await?;
    if site.web_server != "node" {
        return Err(ForgeError::Other(format!(
            "site {} is not a node site (web_server={})",
            site.name, site.web_server
        )));
    }
    node::start_site(&state.pool, &state.supervisor, &site).await
}

#[tauri::command]
pub async fn stop_node_site(state: State<'_, AppState>, id: i64) -> ForgeResult<()> {
    let site = sites::fetch_site(&state.pool, id).await?;
    if site.web_server != "node" {
        // Not a node site — treat as success (idempotent stop).
        return Ok(());
    }
    node::stop_site(&state.supervisor, &site).await
}

#[tauri::command]
pub async fn node_site_status(state: State<'_, AppState>, id: i64) -> ForgeResult<ProcessStatus> {
    let site = sites::fetch_site(&state.pool, id).await?;
    if site.web_server != "node" {
        return Ok(ProcessStatus {
            name: node::process_name(&site.name),
            state: crate::domain::process::ProcessState::Stopped,
            pid: None,
        });
    }
    Ok(node::status_site(&state.supervisor, &site).await)
}
