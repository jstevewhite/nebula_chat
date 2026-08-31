//! MCP server lifecycle: add, edit, remove, restart, and enumerate.

use crate::AppState;
use crate::mcp::config::McpServerConfig;
use crate::mcp::config::Settings;
use std::collections::HashMap;
use tauri::State;
use anyhow::Result;
use tauri::Manager;

#[tauri::command]
pub async fn add_mcp_server(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    name: String,
    transport_type: String, // "stdio", "sse", or "streamable-http"
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    url: Option<String>,
    headers: Option<HashMap<String, String>>,
    auto_approve: Option<bool>,
) -> Result<(), String> {
    use crate::mcp::config::McpTransport;

    let transport = match transport_type.as_str() {
        "stdio" => McpTransport::Stdio {
            command: command.ok_or("Command required for Stdio")?,
            args: args.unwrap_or_default(),
            env: env.unwrap_or_default(),
        },
        "sse" => McpTransport::Sse {
            url: url.ok_or("URL required for SSE")?,
            headers: headers.unwrap_or_default(),
        },
        "streamable-http" => McpTransport::StreamableHttp {
            url: url.ok_or("URL required for StreamableHttp")?,
            headers: headers.unwrap_or_default(),
        },
        _ => return Err("Invalid transport type".to_string()),
    };

    let config = McpServerConfig {
        transport,
        auto_approve: auto_approve.unwrap_or(false),
        auto_approve_tools: vec![],
        permissions: Default::default(),
    };

    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    if settings.mcp_servers.contains_key(&name) {
        return Err(format!("Server '{}' already exists", name));
    }

    settings.mcp_servers.insert(name.clone(), config.clone());
    settings.save(&settings_path).map_err(|e| e.to_string())?;

    // Update runtime
    let mut runtime_config = Settings::default();
    runtime_config.mcp_servers.insert(name, config);
    state
        .mcp_manager
        .initialize(runtime_config)
        .await
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn edit_mcp_server(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    original_name: String, // In case we allow renaming later, but for now fixed
    new_config: McpServerConfig,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    if !settings.mcp_servers.contains_key(&original_name) {
        return Err(format!("Server '{}' not found", original_name));
    }

    // Update config
    settings
        .mcp_servers
        .insert(original_name.clone(), new_config.clone());
    settings.save(&settings_path).map_err(|e| e.to_string())?;

    // Restart in manager
    state
        .mcp_manager
        .restart_server(original_name, new_config)
        .await
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn delete_mcp_server(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    if settings.mcp_servers.remove(&name).is_none() {
        return Err(format!("Server '{}' not found", name));
    }

    settings.save(&settings_path).map_err(|e| e.to_string())?;

    // Remove from runtime (best-effort; may not kill an external stdio process today).
    state.mcp_manager.remove_server(&name).await;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());

    Ok(())
}

#[tauri::command]
pub async fn restart_mcp_server(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let config = settings
        .mcp_servers
        .get(&name)
        .ok_or_else(|| format!("Server '{}' not found in settings", name))?
        .clone();

    state
        .mcp_manager
        .restart_server(name, config)
        .await
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());

    Ok(())
}

#[tauri::command]
pub async fn get_mcp_servers(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    Ok(state.mcp_manager.list_servers().await)
}

#[tauri::command]
pub async fn get_active_mcp_servers(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    Ok(state.mcp_manager.list_servers().await)
}
