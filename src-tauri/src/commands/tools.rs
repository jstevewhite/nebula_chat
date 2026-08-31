//! Tool discovery, execution, and the enable/auto-approve policy surface.

use crate::AppState;
use crate::mcp::config::Settings;
use crate::memory::ObjectKind;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::State;
use tokio::sync::Mutex;
use anyhow::Result;
use tauri::Manager;

pub async fn dispatch_memory_tool(
    store: &Arc<crate::memory::docs::DocStore>,
    librarian: &Arc<Mutex<crate::memory::librarian::Librarian>>,
    name: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, String> {
    use crate::memory::docs::api::*;
    use crate::memory::docs::tools::*;

    fn err_value(e: &DocsError) -> serde_json::Value {
        serde_json::to_value(e).unwrap_or_else(|_| serde_json::json!({"code": e.code, "message": e.message}))
    }

    match name {
        n if n == TOOL_DOC_REMEMBER => {
            let input: RememberInput = serde_json::from_value(args)
                .map_err(|e| format!("memory_doc_remember: invalid args: {e}"))?;
            match store.remember(input).await {
                Ok(out) => Ok(serde_json::to_value(out).unwrap()),
                Err(e) => Ok(err_value(&e)),
            }
        }
        n if n == TOOL_DOC_FETCH => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_doc_fetch: missing id".to_string())?;
            match store.fetch(id).await.map_err(|e| e.to_string())? {
                Some(doc) => Ok(serde_json::to_value(doc).unwrap()),
                None => Ok(err_value(&DocsError::new("NOT_FOUND", "no such doc"))),
            }
        }
        n if n == TOOL_DOC_EDIT => {
            let input: EditInput = serde_json::from_value(args)
                .map_err(|e| format!("memory_doc_edit: invalid args: {e}"))?;
            match store.edit(input).await {
                Ok(out) => Ok(serde_json::to_value(out).unwrap()),
                Err(e) => Ok(err_value(&e)),
            }
        }
        n if n == TOOL_DOC_FORGET => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_doc_forget: missing id".to_string())?;
            match store.forget(id).await {
                Ok(()) => Ok(serde_json::json!({"ok": true, "id": id})),
                Err(e) => Ok(err_value(&e)),
            }
        }
        n if n == TOOL_DOC_RECALL => {
            let input: RecallInput = serde_json::from_value(args)
                .map_err(|e| format!("memory_doc_recall: invalid args: {e}"))?;
            let out = store.recall(input).await.map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(out).unwrap())
        }
        n if n == TOOL_DOC_LINK_CONTEXT => {
            let input: LinkContextInput = serde_json::from_value(args)
                .map_err(|e| format!("memory_doc_link_context: invalid args: {e}"))?;
            let out = store.link_context(input).await.map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(out).unwrap())
        }
        n if n == TOOL_FACT_REMEMBER => {
            let subject = args
                .get("subject")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_fact_remember: missing subject".to_string())?
                .trim();
            let predicate = args
                .get("predicate")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_fact_remember: missing predicate".to_string())?
                .trim();
            let object = args
                .get("object")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_fact_remember: missing object".to_string())?
                .trim();
            if subject.is_empty() || predicate.is_empty() || object.is_empty() {
                return Err("memory_fact_remember: subject/predicate/object must be non-empty".into());
            }
            let object_kind = match args
                .get("object_kind")
                .and_then(|v| v.as_str())
                .map(|s| s.to_lowercase())
                .as_deref()
            {
                Some("entity") => ObjectKind::Entity,
                _ => ObjectKind::Literal,
            };
            let confidence = args
                .get("confidence")
                .and_then(|v| v.as_f64())
                .map(|f| f as f32)
                .unwrap_or(0.9)
                .clamp(0.0, 1.0);

            let new_fact = crate::memory::NewFact::new(
                crate::memory::extraction::FactExtractor::normalize_key(subject),
                crate::memory::extraction::FactExtractor::normalize_key(predicate),
                object.to_string(),
                object_kind,
                confidence,
                None,
            );
            let lib = librarian.lock().await;
            let id = lib
                .upsert_fact(new_fact)
                .map_err(|e| format!("memory_fact_remember: {e}"))?;
            Ok(serde_json::json!({ "id": id, "ok": true }))
        }
        n if n == TOOL_FACT_RECALL => {
            let subject = args.get("subject").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            let predicate = args.get("predicate").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            let object = args.get("object").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(20)
                .clamp(1, 100);
            let lib = librarian.lock().await;
            let facts = lib
                .sqlite
                .search_facts_like(subject, predicate, object, limit)
                .map_err(|e| format!("memory_fact_recall: {e}"))?;
            Ok(serde_json::json!({ "facts": facts }))
        }
        n if n == TOOL_FACT_FORGET => {
            let id = args
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "memory_fact_forget: missing id".to_string())?;
            let lib = librarian.lock().await;
            lib.delete_fact(id).map_err(|e| format!("memory_fact_forget: {e}"))?;
            Ok(serde_json::json!({ "ok": true, "id": id }))
        }
        _ => Err(format!("memory dispatch: unknown tool '{name}'")),
    }
}

#[tauri::command]
pub async fn execute_tool(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    name: String,
    args: serde_json::Value,
    conversation_id: Option<String>,
    tool_call_id: Option<String>,
) -> Result<serde_json::Value, String> {
    // 1. Load Settings for Permissions
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    // Short-circuit: the built-in `update_tasks` tool is handled in-process,
    // bypasses MCP routing, and bypasses the per-tool approval flow because
    // it has no external side effects — it only updates local UI state.
    if name == "update_tasks" {
        use tauri::Emitter;

        // Parse arguments.
        let tasks_arr = args
            .get("tasks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "update_tasks: missing 'tasks' array".to_string())?;

        let mut rows = Vec::with_capacity(tasks_arr.len());
        for t in tasks_arr {
            let content = t.get("content").and_then(|v| v.as_str())
                .ok_or_else(|| "update_tasks: task missing 'content'".to_string())?
                .to_string();
            let active_form = t.get("active_form").and_then(|v| v.as_str())
                .ok_or_else(|| "update_tasks: task missing 'active_form'".to_string())?
                .to_string();
            let status = t.get("status").and_then(|v| v.as_str())
                .ok_or_else(|| "update_tasks: task missing 'status'".to_string())?
                .to_string();
            if !["pending", "in_progress", "completed"].contains(&status.as_str()) {
                return Err(format!("update_tasks: invalid status '{}'", status));
            }
            rows.push(crate::memory::sqlite_manager::TaskRow { content, active_form, status });
        }

        // Require a conversation_id — tasks are scoped to a conversation.
        let cid = conversation_id
            .as_ref()
            .ok_or_else(|| "update_tasks: conversation_id is required".to_string())?
            .clone();

        let saved = {
            let lib = state.librarian.lock().await;
            lib.set_tasks(&cid, &rows).map_err(|e| e.to_string())?
        };

        // Notify the frontend.
        let _ = app.emit(
            "tasks-updated",
            serde_json::json!({ "conversation_id": cid, "tasks": saved }),
        );

        return Ok(serde_json::json!({
            "ok": true,
            "count": rows.len(),
            "message": "Task list updated."
        }));
    }

    // Memory tools are in-process, bypass MCP routing, and bypass the per-tool
    // approval flow (they only touch local docs the user can audit on disk).
    if crate::memory::docs::tools::is_memory_tool(&name) {
        let store = {
            let slot = state.doc_store.lock().await;
            slot.clone()
        };
        let Some(store) = store else {
            return Err("Memory subsystem is not ready yet. Try again in a moment.".into());
        };
        let result = dispatch_memory_tool(&store, &state.librarian, &name, args.clone()).await;

        // memory3 Phase 4: log every memory-tool call to the audit log so the
        // user can see exactly what the LLM wrote into their local stores.
        if let Some(cid) = conversation_id.as_deref() {
            let (status, preview, full) = match &result {
                Ok(v) => {
                    let s = v.to_string();
                    let preview: String = s.chars().take(240).collect();
                    ("success", preview, s)
                }
                Err(e) => ("error", e.clone(), e.clone()),
            };
            let lib = state.librarian.lock().await;
            let _ = lib.audit.log_execution(
                cid,
                tool_call_id.as_deref().unwrap_or("memory-tool"),
                &name,
                "memory",
                &args.to_string(),
                &preview,
                &full,
                status,
            );
        }

        return result;
    }

    // The `use_skill` tool is in-process: load the skill body and return it as
    // the tool result. Audit-logged like memory tools so the user can see
    // which skills the model has pulled into context.
    if crate::skills::tools::is_skill_tool(&name) {
        use crate::skills::tools::{TOOL_LIST_SKILLS, TOOL_USE_SKILL};
        let result: Result<serde_json::Value, String> = match name.as_str() {
            n if n == TOOL_USE_SKILL => {
                let slug = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "use_skill: missing name".to_string())?
                    .trim()
                    .to_string();
                match state.skills.get(&slug).await {
                    Some(skill) => Ok(serde_json::json!({
                        "slug": skill.slug,
                        "name": skill.name,
                        "description": skill.description,
                        "body": skill.body,
                    })),
                    None => Err(format!(
                        "use_skill: no such skill '{slug}'. Call list_skills to see what's available."
                    )),
                }
            }
            n if n == TOOL_LIST_SKILLS => {
                let summaries = state.skills.list().await;
                Ok(serde_json::json!({ "skills": summaries }))
            }
            other => Err(format!("skills dispatch: unknown tool '{other}'")),
        };
        if let Some(cid) = conversation_id.as_deref() {
            let (status, preview, full) = match &result {
                Ok(v) => {
                    let s = v.to_string();
                    let preview: String = s.chars().take(240).collect();
                    ("success", preview, s)
                }
                Err(e) => ("error", e.clone(), e.clone()),
            };
            let lib = state.librarian.lock().await;
            let _ = lib.audit.log_execution(
                cid,
                tool_call_id.as_deref().unwrap_or(&name),
                &name,
                "skills",
                &args.to_string(),
                &preview,
                &full,
                status,
            );
        }
        return result;
    }

    // 2. Identify Server
    let server_name = state
        .mcp_manager
        .get_server_for_tool(&name)
        .await
        .ok_or_else(|| format!("Tool not found: {}", name))?;

    // 3. Check Permissions (Gatekeeper)
    if let Some(server_config) = settings.mcp_servers.get(&server_name) {
        let perms = &server_config.permissions;

        // Denylist check
        if perms.denylist.contains(&name) {
            // Log denial
            if let Some(cid) = &conversation_id {
                let lib = state.librarian.lock().await;
                let _ = lib.audit.log_execution(
                    cid,
                    tool_call_id.as_deref().unwrap_or("unknown"),
                    &name,
                    &server_name,
                    &args.to_string(),
                    "Denied by policy",
                    "",
                    "denied",
                );
            }
            return Err(format!("Tool '{}' is in the denylist.", name));
        }

        // Allowlist check (if not empty, must be in it)
        if !perms.allowlist.is_empty() && !perms.allowlist.contains(&name) {
            // Log denial
            if let Some(cid) = &conversation_id {
                let lib = state.librarian.lock().await;
                let _ = lib.audit.log_execution(
                    cid,
                    tool_call_id.as_deref().unwrap_or("unknown"),
                    &name,
                    &server_name,
                    &args.to_string(),
                    "Denied (not in allowlist)",
                    "",
                    "denied",
                );
            }
            return Err(format!("Tool '{}' is not in the allowlist.", name));
        }
    }

    // 4. Execute
    let result = state
        .mcp_manager
        .call_tool(&name, args.clone())
        .await
        .map_err(|e| e.to_string())?;

    // 5. Shape Output
    let (preview, full_json) = crate::llm::tool_shaping::shape_tool_output(&result);

    // 6. Audit Log
    if let Some(cid) = &conversation_id {
        let lib = state.librarian.lock().await;
        let _ = lib.audit.log_execution(
            cid,
            tool_call_id.as_deref().unwrap_or("unknown"),
            &name,
            &server_name,
            &args.to_string(),
            &preview,
            &full_json,
            "success",
        );
    }

    // Return the result
    if preview != full_json {
        return Ok(serde_json::Value::String(preview));
    }

    Ok(result)
}

#[tauri::command]
pub async fn get_tool_execution(
    state: State<'_, AppState>,
    tool_call_id: String,
) -> Result<String, String> {
    let lib = state.librarian.lock().await;
    lib.audit
        .get_execution_by_tool_call_id(&tool_call_id)
        .map_err(|e| e.to_string())
}

/// Every tool execution recorded for a conversation, oldest first. The
/// Trajectory view pairs these with the assistant messages' `tool_calls` so a
/// row can show the exact arguments, the full result, and the failure status.
#[tauri::command]
pub async fn get_conversation_tool_executions(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<Vec<crate::memory::audit_logger::ToolExecutionRecord>, String> {
    let lib = state.librarian.lock().await;
    lib.audit
        .list_executions_for_conversation(&conversation_id)
        .map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
pub struct ToolStatus {
    name: String,
    description: String,
    server: String,
    enabled: bool,
    /// Raw JSON Schema advertised by the server. Consumed by the Trajectory
    /// inspector's Schema tab; other callers ignore it.
    input_schema: serde_json::Value,
}

#[tauri::command]
pub async fn get_tools(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<ToolStatus>, String> {
    let all_tools = state.mcp_manager.get_all_tools().await;

    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let mut result = Vec::new();
    for t in all_tools {
        // Resolve the real server config key via the manager rather than
        // splitting the advertised name: that name may be sanitized (e.g. a
        // server keyed "jina.ai" surfaces as "jina_ai__<tool>"), so a naive
        // split yields a key that doesn't exist in `mcp_servers`.
        let server = state
            .mcp_manager
            .get_server_for_tool(&t.name)
            .await
            .unwrap_or_else(|| "unknown".to_string());

        result.push(ToolStatus {
            name: t.name.clone(),
            description: t.description,
            server,
            enabled: !settings.disabled_tools.contains(&t.name),
            input_schema: t.input_schema,
        });
    }

    Ok(result)
}

#[tauri::command]
pub async fn get_tool_policies(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<HashMap<String, bool>, String> {
    let all_tools = state.mcp_manager.get_all_tools().await;
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let mut policies = HashMap::new();
    for t in all_tools {
        // Resolve the real server config key via the manager (the advertised
        // name may be sanitized, so splitting it can produce a key that isn't
        // in `mcp_servers`, e.g. "jina_ai" vs the real "jina.ai"). The simple
        // tool name stored in `auto_approve_tools` is the part after the first
        // "__", matching what the UI toggle writes.
        let server = state.mcp_manager.get_server_for_tool(&t.name).await;
        let simple_name = t.name.splitn(2, "__").nth(1).unwrap_or(t.name.as_str());
        let auto_approve = server
            .as_deref()
            .and_then(|s| settings.mcp_servers.get(s))
            .map(|c| c.auto_approve || c.auto_approve_tools.contains(&simple_name.to_string()))
            .unwrap_or(false);
        policies.insert(t.name.clone(), auto_approve);
    }

    Ok(policies)
}

#[tauri::command]
pub async fn toggle_mcp_server_auto_approve(
    app: tauri::AppHandle,
    _state: State<'_, AppState>,
    server_name: String,
    auto_approve: bool,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    if let Some(config) = settings.mcp_servers.get_mut(&server_name) {
        config.auto_approve = auto_approve;
        settings.save(&settings_path).map_err(|e| e.to_string())?;

        use tauri::Emitter;
        let _ = app.emit("tools-updated", ());
        Ok(())
    } else {
        Err(format!("Server '{}' not found", server_name))
    }
}

#[tauri::command]
pub async fn toggle_tool_auto_approve(
    app: tauri::AppHandle,
    _state: State<'_, AppState>,
    server_name: String,
    tool_name: String,
    auto_approve: bool,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    if let Some(config) = settings.mcp_servers.get_mut(&server_name) {
        if auto_approve {
            if !config.auto_approve_tools.contains(&tool_name) {
                config.auto_approve_tools.push(tool_name);
            }
        } else {
            config.auto_approve_tools.retain(|t| t != &tool_name);
        }
        settings.save(&settings_path).map_err(|e| e.to_string())?;

        use tauri::Emitter;
        let _ = app.emit("tools-updated", ());
        Ok(())
    } else {
        Err(format!("Server '{}' not found", server_name))
    }
}

#[tauri::command]
pub async fn toggle_tool(
    app: tauri::AppHandle,
    tool_name: String,
    enabled: bool,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    // Tools are locked to protect the prompt cache (the tool array renders first
    // in the cached prefix). Reject the change instead of silently busting it.
    if settings.tools_locked {
        return Err("Tools are locked to preserve the prompt cache. Unlock in the Tools panel to change them.".to_string());
    }

    if enabled {
        settings.disabled_tools.retain(|t| t != &tool_name);
    } else {
        if !settings.disabled_tools.contains(&tool_name) {
            settings.disabled_tools.push(tool_name);
        }
    }

    settings.save(&settings_path).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn toggle_tool_list(
    app: tauri::AppHandle,
    tool_names: Vec<String>,
    enabled: bool,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    // See toggle_tool: locking freezes the tool array to protect the prompt cache.
    if settings.tools_locked {
        return Err("Tools are locked to preserve the prompt cache. Unlock in the Tools panel to change them.".to_string());
    }

    for tool_name in tool_names {
        if enabled {
            settings.disabled_tools.retain(|t| t != &tool_name);
        } else {
            if !settings.disabled_tools.contains(&tool_name) {
                settings.disabled_tools.push(tool_name);
            }
        }
    }

    settings.save(&settings_path).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("tools-updated", ());
    Ok(())
}
