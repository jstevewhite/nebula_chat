//! Conversation and message CRUD, plus history retrieval.

use crate::AppState;
use crate::llm::provider::Message;
use tauri::State;
use anyhow::Result;

#[derive(serde::Serialize)]
pub struct Conversation {
    id: String,
    title: String,
    icon: Option<String>,
    created_at: String,
}

#[tauri::command]
pub async fn list_conversations(state: State<'_, AppState>) -> Result<Vec<Conversation>, String> {
    let lib = state.librarian.lock().await;
    let list = lib.list_conversations().map_err(|e| e.to_string())?;
    Ok(list
        .into_iter()
        .map(|(id, title, icon, created_at)| Conversation {
            id,
            title,
            icon,
            created_at,
        })
        .collect())
}

#[tauri::command]
pub async fn create_conversation(state: State<'_, AppState>, title: String) -> Result<String, String> {
    let lib = state.librarian.lock().await;
    lib.create_conversation(&title).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.delete_conversation(&conversation_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_message(state: State<'_, AppState>, message_id: String) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.delete_messages(&[message_id])
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_messages(
    state: State<'_, AppState>,
    message_ids: Vec<String>,
) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.delete_messages(&message_ids).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rename_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
    new_title: String,
) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.rename_conversation(&conversation_id, &new_title)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_conversation_icon(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    conversation_id: String,
    icon: Option<String>,
) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.update_conversation_icon(&conversation_id, icon.as_deref())
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("conversations-updated", ());

    Ok(())
}

#[tauri::command]
pub async fn get_chat_history(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<Vec<Message>, String> {
    let lib = state.librarian.lock().await;
    let raw = lib
        .get_complete_history(&conversation_id)
        .map_err(|e| e.to_string())?;
    // Collect valid tool_call_ids from assistant messages first
    let mut assistant_tool_call_ids = std::collections::HashSet::new();
    for (
        _id,
        role,
        _content,
        tool_calls_json,
        _tool_call_id,
        _reasoning_content,
        _created_at,
        _attachments_json,
    ) in raw.iter()
    {
        if role == "assistant" {
            if let Some(json_str) = tool_calls_json {
                if !json_str.is_empty() {
                    if let Ok(calls) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) {
                        for call in calls {
                            if let Some(cid) = call.get("id").and_then(|v| v.as_str()) {
                                assistant_tool_call_ids.insert(cid.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut messages = Vec::new();
    for (
        id,
        role,
        content,
        tool_calls_json,
        tool_call_id,
        reasoning_content,
        created_at,
        attachments_json,
    ) in raw
    {
        let tool_calls = if let Some(json_str) = tool_calls_json {
            if !json_str.is_empty() {
                serde_json::from_str(&json_str).ok()
            } else {
                None
            }
        } else {
            None
        };

        let attachments = if !attachments_json.is_empty() {
            serde_json::from_str(&attachments_json).ok()
        } else {
            None
        };

        // Parse created_at (assuming it's compatible with chrono, otherwise None)
        let created_at_ts = if let Ok(dt) =
            chrono::NaiveDateTime::parse_from_str(&created_at, "%Y-%m-%d %H:%M:%S")
        {
            Some(dt.and_utc().timestamp())
        } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&created_at) {
            Some(dt.timestamp())
        } else {
            // Try parsing as raw timestamp (i64) if it's just digits
            if let Ok(ts) = created_at.parse::<i64>() {
                Some(ts)
            } else {
                tracing::error!("Failed to parse timestamp: '{}'", created_at);
                None
            }
        };

        // Validate tool messages have valid tool_call_id before adding to history
        if role == "tool" {
            let has_valid_id = match &tool_call_id {
                Some(id) => !id.trim().is_empty(),
                None => false,
            };
            
            if !has_valid_id {
                tracing::warn!(
                    "get_chat_history: Skipping tool message (id: {}) without valid tool_call_id",
                    id
                );
                continue; // Skip this message
            }

            if let Some(tcid) = &tool_call_id {
                if !assistant_tool_call_ids.contains(tcid) {
                    tracing::warn!(
                        "get_chat_history: Skipping orphan tool message (id: {}, tool_call_id: {})",
                        id,
                        tcid
                    );
                    continue;
                }
            }
        }

        messages.push(Message {
            id: Some(id),
            role,
            content,
            reasoning_content,
            tool_calls,
            tool_call_id,
            attachments,
            created_at: created_at_ts,
        });
    }
    Ok(messages)
}
