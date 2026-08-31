//! Conversation import/export and history repair.

use crate::AppState;
use crate::llm::provider::Message;
use tauri::State;
use anyhow::Result;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExportData {
    conversation_id: String,
    title: String,
    created_at: String,
    messages: Vec<Message>,
}

#[tauri::command]
pub async fn export_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
    format: String, // "json" or "md"
) -> Result<String, String> {
    tracing::info!(
        "Exporting conversation: {} format: {}",
        conversation_id,
        format
    );

    // Snapshot DB rows under the lock, then release it before doing the (potentially
    // large) serialization work — exports of long conversations used to block every
    // other librarian-bound command for the duration of the JSON/MD build.
    let (title, created_at, raw_msgs) = {
        let lib = state.librarian.lock().await;
        let convs = lib.list_conversations().map_err(|e| e.to_string())?;
        let (_, title, _, created_at) = convs
            .into_iter()
            .find(|(id, _, _, _)| id == &conversation_id)
            .ok_or("Conversation not found")?;
        let raw_msgs = lib
            .get_complete_history(&conversation_id)
            .map_err(|e| e.to_string())?;
        (title, created_at, raw_msgs)
    };

    let mut messages = Vec::new();
    for (
        id,
        role,
        content,
        tool_calls_txt,
        tool_call_id,
        reasoning_content,
        created_at_str,
        attachments_json,
    ) in raw_msgs
    {
        let tool_calls = if let Some(json) = tool_calls_txt {
            if !json.is_empty() {
                serde_json::from_str(&json).ok()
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
        let created_at = if let Ok(dt) =
            chrono::NaiveDateTime::parse_from_str(&created_at_str, "%Y-%m-%d %H:%M:%S")
        {
            Some(dt.and_utc().timestamp())
        } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&created_at_str) {
            Some(dt.timestamp())
        } else {
            None
        };

        messages.push(Message {
            id: Some(id),
            role,
            content,
            reasoning_content,
            tool_calls,
            tool_call_id,
            attachments,
            created_at,
        });
    }

    match format.as_str() {
        "json" => {
            let export = ExportData {
                conversation_id,
                title,
                created_at,
                messages,
            };
            serde_json::to_string_pretty(&export).map_err(|e| e.to_string())
        }
        "md" => {
            let mut md = String::new();
            md.push_str(&format!("# {}\n\n", title));
            for msg in messages {
                let role_title = match msg.role.as_str() {
                    "user" => "User",
                    "assistant" => "Assistant",
                    "system" => "System",
                    "tool" => "Tool Output",
                    _ => &msg.role,
                };
                md.push_str(&format!("## {}\n", role_title));

                if let Some(content) = msg.content {
                    md.push_str(&content);
                    md.push_str("\n\n");
                }

                if let Some(tool_calls) = msg.tool_calls {
                    md.push_str("```json\n");
                    md.push_str(&serde_json::to_string_pretty(&tool_calls).unwrap_or_default());
                    md.push_str("\n```\n\n");
                }
            }
            Ok(md)
        }
        _ => Err("Unsupported format".to_string()),
    }
}

#[tauri::command]
pub async fn import_conversation(
    state: State<'_, AppState>,
    json_content: String,
) -> Result<String, String> {
    let data: ExportData = serde_json::from_str(&json_content).map_err(|e| e.to_string())?;

    // We create a NEW conversation to allow re-importing without ID collision logic for now
    // Or we could try to preserve ID if checking existing. Let's create new to be safe.
    let lib = state.librarian.lock().await;
    let new_id = lib
        .create_conversation(&data.title)
        .map_err(|e| e.to_string())?;

    for msg in data.messages {
        // Save using current logic which generates new message IDs
        // Ignoring msg.id from JSON to ensure unique IDs in our DB
        let valid_tool_calls = msg
            .tool_calls
            .map(|tc| serde_json::to_string(&tc).unwrap_or_default());
        let tool_calls_str = valid_tool_calls.as_deref();

        lib.save_full_message(
            &new_id,
            &msg.role,
            msg.content.as_deref(),
            tool_calls_str,
            msg.tool_call_id.as_deref(),
            msg.reasoning_content.as_deref(),
            None,
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(new_id)
}

#[tauri::command]
pub async fn cleanup_invalid_tool_messages(state: State<'_, AppState>) -> Result<usize, String> {
    let lib = state.librarian.lock().await;
    
    // Get all conversations
    let conversations = lib.list_conversations().map_err(|e| e.to_string())?;
    
    let mut total_deleted = 0;
    
    for (conv_id, _title, _icon, _created_at) in conversations {
        // Get all messages for this conversation
        let messages_raw = lib
            .get_complete_history(&conv_id)
            .map_err(|e| e.to_string())?;
        
        let mut seen_tool_call_ids = std::collections::HashSet::new();
        let mut assistant_tool_call_ids = std::collections::HashSet::new();
        let mut ids_to_delete = Vec::new();
        
        // First pass: collect all tool_call IDs from assistant messages and detect duplicates
        for (id, role, _content, tool_calls_json, _tool_call_id, _reasoning, _created_at, _attachments) in &messages_raw {
            if role == "assistant" {
                if let Some(json_str) = tool_calls_json {
                    if !json_str.is_empty() {
                        if let Ok(calls) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) {
                            for call in calls {
                                if let Some(call_id) = call.get("id").and_then(|v| v.as_str()) {
                                    // Check for duplicate tool_call_id in assistant messages
                                    if !assistant_tool_call_ids.insert(call_id.to_string()) {
                                        tracing::warn!("Found duplicate assistant tool_call_id: {}, marking message for deletion", call_id);
                                        ids_to_delete.push(id.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        
        // Second pass: check tool messages
        for (id, role, _content, _tool_calls_json, tool_call_id, _reasoning, _created_at, _attachments) in &messages_raw {
            if role == "tool" {
                let has_valid_id = match tool_call_id {
                    Some(ref id) => !id.trim().is_empty(),
                    None => false,
                };
                
                if !has_valid_id {
                    tracing::info!("Deleting invalid tool message (no ID): id={}", id);
                    ids_to_delete.push(id.clone());
                } else {
                    let tcid = tool_call_id.as_ref().unwrap();
                    
                    // Check for duplicate tool messages
                    if !seen_tool_call_ids.insert(tcid.clone()) {
                        tracing::info!("Deleting duplicate tool message: tool_call_id={}", tcid);
                        ids_to_delete.push(id.clone());
                    }
                    // Check for orphaned tool messages
                    else if !assistant_tool_call_ids.contains(tcid) {
                        tracing::info!("Deleting orphaned tool message: tool_call_id={}", tcid);
                        ids_to_delete.push(id.clone());
                    }
                }
            }
        }
        
        // Delete all marked messages
        if !ids_to_delete.is_empty() {
            lib.sqlite.delete_messages(&ids_to_delete).map_err(|e| e.to_string())?;
            total_deleted += ids_to_delete.len();
        }
    }
    
    tracing::info!("Cleanup complete: deleted {} invalid/duplicate messages", total_deleted);
    Ok(total_deleted)
}
