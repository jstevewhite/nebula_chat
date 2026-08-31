//! Memory surface: memory3 docs, knowledge-graph facts, fact extraction,
//! and the search index.

use crate::AppState;
use crate::mcp::config::Settings;
use crate::memory::Fact as MemoryFact;
use crate::memory::ObjectKind;
use crate::memory::extraction::FactExtractor;
use crate::memory::tantivy_index::SearchResult;
use serde::Serialize;
use tauri::State;
use anyhow::Result;
use tauri::Manager;

#[tauri::command]
pub async fn list_memory_docs(
    state: State<'_, AppState>,
) -> Result<Vec<crate::memory::docs::api::DocSummary>, String> {
    let store = {
        let slot = state.doc_store.lock().await;
        slot.clone()
    };
    let store = store.ok_or_else(|| "Memory subsystem is not ready yet.".to_string())?;
    store.list_docs().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn fetch_memory_doc(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<crate::memory::docs::api::DocRecord>, String> {
    let store = {
        let slot = state.doc_store.lock().await;
        slot.clone()
    };
    let store = store.ok_or_else(|| "Memory subsystem is not ready yet.".to_string())?;
    store.fetch(&id).await.map_err(|e| e.to_string())
}

/// Hybrid (cosine + BM25) search across memory docs. Exposed for the
/// `/recall` slash command so the user can search directly without an
/// LLM round-trip through the `memory_doc_recall` tool.
#[tauri::command]
pub async fn recall_memory_docs(
    state: State<'_, AppState>,
    query: String,
    k: Option<usize>,
) -> Result<crate::memory::docs::api::RecallOutput, String> {
    let store = {
        let slot = state.doc_store.lock().await;
        slot.clone()
    };
    let store = store.ok_or_else(|| "Memory subsystem is not ready yet.".to_string())?;
    let input = crate::memory::docs::api::RecallInput {
        query,
        k: k.unwrap_or(5),
        tags: Vec::new(),
    };
    store.recall(input).await.map_err(|e| e.to_string())
}

#[derive(Clone, Serialize)]
pub struct ExtractionResult {
    extracted: usize,
    message: String,
}

/// Drive a one-shot fact extraction over arbitrary text. Used by the
/// `/remember <text>` chat command.
#[tauri::command]
pub async fn extract_facts_from_text(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    text: String,
) -> Result<ExtractionResult, String> {
    if text.trim().is_empty() {
        return Err("empty text".into());
    }
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let context_model = settings
        .context_model
        .clone()
        .ok_or_else(|| "No context_model configured; set one in Settings".to_string())?;
    let parts: Vec<&str> = context_model.split("::").collect();
    if parts.len() != 2 {
        return Err(format!("Malformed context_model '{}'", context_model));
    }
    let provider = crate::llm::factory::create_provider(parts[0], parts[1], &settings)
        .map_err(|e| e.to_string())?;
    let msg = FactExtractor::extract_with_source(
        state.librarian.clone(),
        provider.as_ref(),
        "user",
        &text,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    let extracted = parse_extract_count(&msg);
    Ok(ExtractionResult {
        extracted,
        message: msg,
    })
}

/// Extract facts from an existing stored message, e.g. when the user clicks
/// "Save as fact" on an assistant turn.
#[tauri::command]
pub async fn extract_facts_for_message(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    message_id: String,
) -> Result<ExtractionResult, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let context_model = settings
        .context_model
        .clone()
        .ok_or_else(|| "No context_model configured; set one in Settings".to_string())?;
    let parts: Vec<&str> = context_model.split("::").collect();
    if parts.len() != 2 {
        return Err(format!("Malformed context_model '{}'", context_model));
    }
    let provider = crate::llm::factory::create_provider(parts[0], parts[1], &settings)
        .map_err(|e| e.to_string())?;

    let (role, content) = {
        let lib = state.librarian.lock().await;
        let rows = lib
            .sqlite
            .get_messages_by_ids(&[message_id.clone()])
            .map_err(|e| e.to_string())?;
        let (id, role, _tc, _tcid) = rows
            .into_iter()
            .next()
            .ok_or_else(|| format!("message {message_id} not found"))?;
        // get_messages_by_ids does not return content; re-read via the conversation lookup.
        let _ = id;
        let content = lib
            .sqlite
            .get_message_content(&message_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("message {message_id} has no content"))?;
        (role, content)
    };

    let msg = FactExtractor::extract_with_source(
        state.librarian.clone(),
        provider.as_ref(),
        &role,
        &content,
        Some(message_id.clone()),
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(ExtractionResult {
        extracted: parse_extract_count(&msg),
        message: msg,
    })
}

/// Run the session-end extraction pass for a conversation, when the
/// `fact_extraction_policy` setting is `"session_end"`. Walks messages added
/// since the per-conversation checkpoint (stored in `memory_meta`) and runs a
/// single extraction over their concatenation. Returns the number of facts
/// written.
#[tauri::command]
pub async fn extract_session_end(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<ExtractionResult, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);
    if settings.fact_extraction_policy != "session_end" {
        return Ok(ExtractionResult {
            extracted: 0,
            message: "policy is not session_end; skipping".into(),
        });
    }

    let context_model = settings
        .context_model
        .clone()
        .ok_or_else(|| "No context_model configured; set one in Settings".to_string())?;
    let parts: Vec<&str> = context_model.split("::").collect();
    if parts.len() != 2 {
        return Err(format!("Malformed context_model '{}'", context_model));
    }
    let provider = crate::llm::factory::create_provider(parts[0], parts[1], &settings)
        .map_err(|e| e.to_string())?;

    let checkpoint_key = format!("fact_extraction_last_msg:{conversation_id}");

    let (text, last_id) = {
        let lib = state.librarian.lock().await;
        let prev = lib
            .sqlite
            .meta_get(&checkpoint_key)
            .map_err(|e| e.to_string())?;
        let messages = lib
            .sqlite
            .get_conversation_messages(&conversation_id)
            .map_err(|e| e.to_string())?;
        let mut after: bool = prev.is_none();
        let mut buf = String::new();
        let mut last_id: Option<String> = None;
        for (id, role, content, _tc, _tcid, _r, _created, _att) in messages {
            if !after {
                if Some(&id) == prev.as_ref() {
                    after = true;
                }
                continue;
            }
            if let Some(c) = content {
                buf.push_str(&format!("{role}: {c}\n\n"));
            }
            last_id = Some(id);
        }
        (buf, last_id)
    };

    if text.trim().is_empty() {
        return Ok(ExtractionResult {
            extracted: 0,
            message: "no new messages since last checkpoint".into(),
        });
    }

    let msg = FactExtractor::extract_with_source(
        state.librarian.clone(),
        provider.as_ref(),
        "conversation",
        &text,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    if let Some(id) = last_id {
        let lib = state.librarian.lock().await;
        let _ = lib.sqlite.meta_set(&checkpoint_key, &id);
    }

    Ok(ExtractionResult {
        extracted: parse_extract_count(&msg),
        message: msg,
    })
}

pub fn parse_extract_count(msg: &str) -> usize {
    // FactExtractor returns "Extracted and saved N facts" or "No facts extracted".
    msg.split_whitespace()
        .find_map(|tok| tok.parse::<usize>().ok())
        .unwrap_or(0)
}

#[tauri::command]
pub async fn list_user_facts(state: State<'_, AppState>) -> Result<Vec<MemoryFact>, String> {
    let lib = state.librarian.lock().await;
    lib.get_user_profile_facts(200).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_fact_entities(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<String>, String> {
    let lib = state.librarian.lock().await;
    lib.list_fact_entities(limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_fact(
    state: State<'_, AppState>,
    id: String,
    subject: String,
    predicate: String,
    object: String,
    object_kind: String,
    confidence: f32,
) -> Result<(), String> {
    let kind = match object_kind.to_lowercase().as_str() {
        "entity" => ObjectKind::Entity,
        _ => ObjectKind::Literal,
    };

    let lib = state.librarian.lock().await;
    lib.update_fact(&id, &subject, &predicate, &object, kind, confidence)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_fact(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let lib = state.librarian.lock().await;
    lib.delete_fact(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_facts_for_entity(
    state: State<'_, AppState>,
    entity: String,
    limit: Option<usize>,
) -> Result<Vec<MemoryFact>, String> {
    let lib = state.librarian.lock().await;
    lib.get_facts_about_entity(&entity, limit.unwrap_or(50))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rebuild_memory_index(state: State<'_, AppState>) -> Result<(), String> {
    // Release the librarian mutex between conversations so other commands (sends,
    // searches, deletes) aren't blocked for the entire rebuild — this can otherwise
    // stall the UI for minutes on large histories.

    {
        let lib = state.librarian.lock().await;
        lib.clear_search_index().map_err(|e| e.to_string())?;
    }

    let conversations = {
        let lib = state.librarian.lock().await;
        lib.list_conversations().map_err(|e| e.to_string())?
    };

    for (conv_id, _, _, _) in conversations {
        let lib = state.librarian.lock().await;
        let messages = lib.get_complete_history(&conv_id).map_err(|e| e.to_string())?;
        for (msg_id, role, content, _, _, _, created_at, _) in messages {
            if let Some(text) = content {
                lib.index_existing_message(&conv_id, &role, &text, &msg_id, &created_at)
                    .map_err(|e| e.to_string())?;
            }
        }
        drop(lib);
    }

    Ok(())
}

#[tauri::command]
pub async fn search_messages(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<SearchResult>, String> {
    let lib = state.librarian.lock().await;
    lib.search(&query).map_err(|e| e.to_string())
}
