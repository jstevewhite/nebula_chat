//! Chat generation: the streaming send loop, its pruning helper, title
//! generation, and the stream lifecycle commands.

use crate::AppState;
use crate::llm::anthropic::AnthropicProvider;
use crate::llm::context::ContextManager;
use crate::llm::ollama::OllamaProvider;
use crate::llm::openai::OpenAiProvider;
use crate::llm::provider::Attachment;
use crate::llm::provider::GenerationOptions;
use crate::llm::provider::Message;
use crate::mcp::config::ProviderType;
use crate::mcp::config::Settings;
use serde::Serialize;
use std::sync::Arc;
use tauri::Manager;
use tauri::State;
use tokio::sync::Mutex;
use anyhow::Result;
use crate::llm::provider::LlmProvider;

#[tauri::command]
pub async fn stop_generation(state: State<'_, AppState>) -> Result<(), String> {
    let mut handle_guard = state.active_task.lock().await;
    if let Some(handle) = handle_guard.take() {
        tracing::info!("[Backend] Stopping generation...");
        handle.abort();
    }
    Ok(())
}

#[tauri::command]
pub async fn respond_to_context_inspection(
    state: State<'_, AppState>,
    request_id: String,
    approved: bool,
) -> Result<(), String> {
    let mut approvals = state.context_approvals.lock().await;
    if let Some(sender) = approvals.remove(&request_id) {
        let _ = sender.send(approved);
    }
    Ok(())
}

#[derive(Clone, Serialize)]
pub struct StreamChunkEvent {
    request_id: Option<String>,
    conversation_id: Option<String>,
    chunk: String,
    chunk_type: String, // "text" or "reasoning"
}

#[derive(Clone, Serialize)]
pub struct StreamStatsEvent {
    request_id: Option<String>,
    conversation_id: Option<String>,
    tokens_per_second: f64,
    total_tokens: usize,
    duration_ms: u64,
    model: String,
    provider: String,
}

#[tauri::command]
pub async fn generate_title(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    conversation_id: String,
    provider_id: String,
    model: String,
) -> Result<String, String> {
    let lib_guard = state.librarian.lock().await;

    // Get first few messages
    let history = lib_guard
        .get_complete_history(&conversation_id)
        .map_err(|e| e.to_string())?;

    // Drop guard to allow async IO (request to LLM)
    drop(lib_guard);

    if history.is_empty() {
        return Ok("New Chat".to_string());
    }

    let mut prompt = String::new();
    for (_, (_, role, content, _, _, _, _, _)) in history.iter().enumerate().take(6) {
        if let Some(c) = content {
            prompt.push_str(&format!("{}: {}\n", role, c));
        }
    }

    prompt.push_str("\n\nInstructions: Generate a very brief (max 5 words) title and a single appropriate emoji for this conversation based on its content and main topic.\n\nFormat your response as:\nTitle: [title here]\nEmoji: [single emoji here]\n\nChoose an emoji that best represents the conversation's theme, topic, or purpose. Use only one emoji character.");

    // Select Provider
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);

    let provider_config = settings
        .providers
        .get(&provider_id)
        .ok_or_else(|| format!("Provider '{}' not found in settings", provider_id))?;

    if !provider_config.enabled {
        return Err(format!("Provider '{}' is disabled", provider_id));
    }

    let tools = vec![];
    let messages = vec![Message {
        id: None,
        role: "user".to_string(),
        content: Some(prompt),
        reasoning_content: None,
        tool_calls: None,
        tool_call_id: None,
        attachments: None,
        created_at: None,
    }];

    let response = match provider_config.provider_type {
        ProviderType::OpenAI | ProviderType::OpenAICompatible => {
            let api_key = provider_config.api_key.clone().unwrap_or_default();
            let base_url = match provider_config.provider_type {
                ProviderType::OpenAI => None,
                _ => provider_config.base_url.clone(),
            };
            let provider = OpenAiProvider::new(api_key, base_url, model.clone());
            provider
                .chat(messages, tools, None)
                .await
                .map_err(|e| e.to_string())
        }
        ProviderType::Anthropic => {
            let api_key = provider_config.api_key.clone().unwrap_or_default();
            let base_url = provider_config.base_url.clone();
            let provider = AnthropicProvider::new(api_key, base_url, model.clone());
            provider
                .chat(messages, tools, None)
                .await
                .map_err(|e| e.to_string())
        }
        ProviderType::Ollama => {
            let base_url = provider_config
                .base_url
                .clone()
                .unwrap_or("http://localhost:11434".to_string());
            let provider = OllamaProvider::new(base_url, model.clone());
            provider
                .chat(messages, tools, None)
                .await
                .map_err(|e| e.to_string())
        }
    }?;

    let response_text = response
        .content
        .unwrap_or("Title: New Chat\nEmoji: 💬".to_string());

    // Parse title and emoji from response
    let mut new_title = "New Chat".to_string();
    let mut new_icon: Option<String> = None;

    for line in response_text.lines() {
        let line = line.trim();
        if line.starts_with("Title:") {
            new_title = line
                .strip_prefix("Title:")
                .unwrap_or("New Chat")
                .trim()
                .trim_matches('"')
                .to_string();
        } else if line.starts_with("Emoji:") {
            let emoji = line.strip_prefix("Emoji:").unwrap_or("").trim().to_string();
            if !emoji.is_empty() {
                new_icon = Some(emoji);
            }
        }
    }

    // Fallback: if parsing failed and response doesn't contain expected format, use the whole response as title
    if new_title == "New Chat" && !response_text.contains("Title:") {
        new_title = response_text.trim().trim_matches('"').to_string();
    }

    // Re-acquire lock to save
    let lib = state.librarian.lock().await;
    lib.update_conversation_title_and_icon(&conversation_id, &new_title, new_icon.as_deref())
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app.emit("conversations-updated", ());

    Ok(new_title)
}

#[tauri::command]
pub async fn send_message(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
    messages: Vec<Message>,
    provider_id: String,
    model: String,
    conversation_id: Option<String>,
    attachments: Option<Vec<Attachment>>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    stream: bool,
    max_tokens: Option<u32>,
    presence_penalty: Option<f32>,
    frequency_penalty: Option<f32>,
    reasoning_effort: Option<String>,
    request_id: Option<String>,
) -> Result<Message, String> {
    // Clone necessary data for the async task
    let state_owned = state.inner().clone();
    let app_handle_clone = app_handle.clone();
    let provider_id_clone = provider_id.clone();
    let model_clone = model.clone();
    let conversation_id_clone = conversation_id.clone();
    let request_id_clone = request_id.clone();
    let messages_clone = messages.clone();
    let attachments_clone = attachments.clone();

    // Spawn the generation task
    let task = tokio::spawn(async move {
        // --- ORIGINAL LOGIC START ---

        // We're working on clones now
        let mut messages = messages_clone;
        
        // Filter out invalid tool messages and detect duplicates
        let mut seen_tool_call_ids = std::collections::HashSet::new();
        let mut seen_assistant_tool_call_ids = std::collections::HashSet::new();
        
        // First pass: collect all tool_call IDs from assistant messages
        for msg in messages.iter() {
            if msg.role == "assistant" {
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
                            seen_assistant_tool_call_ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
        
        messages.retain(|msg| {
            if msg.role == "tool" {
                let has_valid_id = match &msg.tool_call_id {
                    Some(id) => !id.trim().is_empty(),
                    None => false,
                };
                
                if !has_valid_id {
                    tracing::warn!(
                        "send_message: Filtering out tool message without valid tool_call_id (id: {:?})",
                        msg.id
                    );
                    return false;
                }
                
                let tool_call_id = msg.tool_call_id.as_ref().unwrap();
                
                // Check if this tool_call_id has been seen before (duplicate)
                if !seen_tool_call_ids.insert(tool_call_id.clone()) {
                    tracing::warn!(
                        "send_message: Filtering out duplicate tool message with tool_call_id: {}",
                        tool_call_id
                    );
                    return false;
                }
                
                // Check if this tool_call_id has a matching assistant message
                if !seen_assistant_tool_call_ids.contains(tool_call_id) {
                    tracing::warn!(
                        "send_message: Filtering out orphaned tool message with tool_call_id: {} (no matching assistant)",
                        tool_call_id
                    );
                    return false;
                }
            }
            true
        });
        let provider_id = provider_id_clone;
        let model = model_clone;
        let conversation_id = conversation_id_clone;
        let request_id = request_id_clone;
        let attachments = attachments_clone;
        let state = state_owned;
        let app_handle = app_handle_clone;

        if let Some(atts) = attachments {
            if let Some(last_msg) = messages.last_mut() {
                if last_msg.role == "user" {
                    last_msg.attachments = Some(atts);
                }
            }
        }
        let librarian_arc = state.librarian.clone();
        let provider_id_bg = provider_id.clone();
        let model_bg = model.clone();
        let conv_id_bg = conversation_id.clone();

        // Save User or Tool Message & Capture Query
        let mut query = String::new();
        if let Some(last) = messages.last() {
            if last.role == "user" || last.role == "tool" {
                if last.role == "user" {
                    query = last.content.clone().unwrap_or_default();
                }

                if let Some(conv_id) = &conversation_id {
                    let lib = state.librarian.lock().await;
                    let tool_calls_json = if let Some(tc) = &last.tool_calls {
                        serde_json::to_string(tc).ok()
                    } else {
                        None
                    };

                    // Phase 1.3: Tool-call integrity check
                    if last.role == "tool" {
                        if let Some(tid) = &last.tool_call_id {
                            // Reject empty tool_call_ids
                            if tid.trim().is_empty() {
                                tracing::error!(
                                    "Security: Tool message submitted with empty tool_call_id"
                                );
                                return Err("Tool message has empty tool_call_id".to_string());
                            }

                            // Verify this ID exists in the conversation history using database-backed validation
                            let tool_call_exists = match lib.tool_call_id_exists(conv_id, tid) {
                                Ok(exists) => exists,
                                Err(e) => {
                                    tracing::error!("Error checking tool_call_id: {}", e);
                                    return Err(format!("Error validating tool_call_id: {}", e));
                                }
                            };
                            if !tool_call_exists {
                                tracing::error!("Security: Attempted to submit tool result with invalid tool_call_id: {}", tid);
                                return Err(format!("Invalid tool_call_id: {}", tid));
                            }
                        } else {
                            tracing::error!(
                                "Security: Tool message submitted without tool_call_id"
                            );
                            return Err("Tool message must have tool_call_id".to_string());
                        }
                    }

                    // Save full message (only if not already saved - check for existing ID)
                    // When regenerating, messages already have IDs and shouldn't be saved again
                    if last.id.is_none() {
                        if last.role == "user" {
                            match lib.save_full_message_returning_id(
                                conv_id,
                                &last.role,
                                last.content.as_deref(),
                                tool_calls_json.as_deref(),
                                last.tool_call_id.as_deref(),
                                None, // reasoning_content (users don't have reasoning)
                                last.attachments.as_deref(),
                            ) {
                                Err(e) => {
                                    tracing::error!("Failed to save user message: {}", e);
                                }
                                Ok(msg_id) => {
                                    // Tell the frontend the persisted id of the
                                    // user message it just sent. Without this the
                                    // message stays id=None in the UI, so a later
                                    // Regenerate replays it id-less — defeating the
                                    // `last.id.is_none()` guard above and inserting
                                    // a duplicate user row on every regenerate.
                                    use tauri::Emitter;
                                    let _ = app_handle.emit(
                                        "user-message-saved",
                                        serde_json::json!({
                                            "request_id": request_id,
                                            "conversation_id": conv_id,
                                            "message_id": msg_id,
                                        }),
                                    );
                                    // memory3 Phase 3: per-turn fact extraction
                                    // has been removed. Facts are now written
                                    // only via /remember, "Save as fact", the
                                    // session-end pass, or the LLM tool
                                    // `memory_remember_fact`.
                                }
                            }
                        } else {
                            let _ = lib.save_full_message(
                                conv_id,
                                &last.role,
                                last.content.as_deref(),
                                tool_calls_json.as_deref(),
                                last.tool_call_id.as_deref(),
                                None, // reasoning_content (tool messages don't have reasoning)
                                last.attachments.as_deref(),
                            );
                        }
                    }
                }
            }
        }

        // Load settings once for this request
        let config_dir = app_handle
            .path()
            .app_config_dir()
            .map_err(|e| e.to_string())?;
        let settings_path = config_dir.join("settings.json");
        let settings = Settings::load_migrated(&settings_path);
        let memory_enabled = settings.memory_enabled;

        // --- CONTEXT COMPACTION ---
        // Compact messages before generating context.
        // We do this if compaction is enabled (count > 0).
        let (_compacted_summary, effective_messages) = if settings.context_uncompressed_msg_count > 0
        {
            match crate::llm::compactor::Compactor::compact(
                messages.clone(),
                &settings,
                conversation_id.as_deref(),
                state.librarian.clone(),
            )
            .await
            {
                Ok((summary, compacted_msgs)) => {
                    if let Some(s) = &summary {
                        tracing::debug!("Context compaction applied. Summary length: {}", s.len());
                    }
                    (summary, compacted_msgs)
                }
                Err(e) => {
                    tracing::error!("Context compaction failed: {}. Using original messages.", e);
                    (None, messages.clone())
                }
            }
        } else {
            (None, messages.clone())
        };

        // Use effective_messages for context retrieval and final generation
        let messages_for_context = effective_messages.clone();

        // Retrieve Context (Long-term memory) via the DocStore auto-injection
        // layer (memory3 Phase 2). Replaces the verbose strategist
        // planner/synthesizer with a deterministic recall + KG-prose block.
        let mut context_text = String::new();
        if memory_enabled
            && settings.memory_auto_inject_docs
            && !query.is_empty()
        {
            let store = {
                let slot = state.doc_store.lock().await;
                slot.clone()
            };
            if let Some(store) = store {
                match store
                    .auto_inject(
                        &query,
                        state.librarian.clone(),
                        settings.memory_auto_inject_token_budget,
                        settings.memory_recall_score_floor,
                    )
                    .await
                {
                    Ok(result) if !result.is_empty() => {
                        context_text = result.text.clone();

                        use tauri::Emitter;
                        if let Err(e) = app_handle.emit("memory-context", &vec![context_text.clone()])
                        {
                            tracing::error!("Failed to emit memory-context: {}", e);
                        }
                        if let Err(e) =
                            app_handle.emit("memory-selected-doc", &result.doc_id)
                        {
                            tracing::error!("Failed to emit memory-selected-doc: {}", e);
                        }
                        if let Err(e) =
                            app_handle.emit("memory-selected-fact-ids", &result.fact_ids)
                        {
                            tracing::error!("Failed to emit memory-selected-fact-ids: {}", e);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("DocStore auto-inject failed: {}", e);
                    }
                }
            }
        }

        // Inject Context
        let mut final_messages = messages_for_context; // Use compacted messages

        // === Stable system prefix (cacheable) — prompt-caching Phase 0b ===
        // Stable system content (active system prompt + skills block) forms one
        // contiguous block at the FRONT so the [tools + system + history] prefix is
        // byte-stable across turns. Per-turn volatile content (datetime, task
        // checklist, long-term memory) is appended AFTER the history as a trailing
        // <system-reminder> instead (see below), so it never invalidates the cached
        // prefix.

        // Skills block (stable: changes only when a skill is added/removed). Only
        // injected when skills exist (slug + description per skill — bodies are
        // pulled on demand by the tool). Inserted before the system prompt so the
        // final front order is [system-prompt, skills, ...history].
        if let Some(skills_block) = state.skills.render_for_system_prompt().await {
            final_messages.insert(
                0,
                Message {
                    id: None,
                    role: "system".to_string(),
                    content: Some(skills_block),
                    reasoning_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                    attachments: None,
                    created_at: None,
                },
            );
        }

        // Active system prompt (stable). Inserted at 0 so it precedes the skills block.
        tracing::debug!("[DEBUG] Loading settings for system prompt...");
        if let Some(active_id) = &settings.active_system_prompt_id {
            if let Some(prompt) = settings.system_prompts.iter().find(|p| &p.id == active_id) {
                tracing::debug!("[DEBUG] Injecting system prompt: {}", prompt.name);
                final_messages.insert(
                    0,
                    Message {
                        id: Some(uuid::Uuid::new_v4().to_string()),
                        role: "system".to_string(),
                        content: Some(prompt.content.clone()),
                        reasoning_content: None,
                        tool_call_id: None,
                        tool_calls: None,
                        attachments: None,
                        created_at: None,
                    },
                );
            }
        }

        // === Volatile trailing reminder (uncached) — prompt-caching Phase 0b ===
        // Collect per-turn content and append it AFTER the history as a single
        // role:"user" <system-reminder>. It MUST be role:"user": convert_messages
        // (anthropic.rs) folds every role:"system" message into the flat system
        // prefix regardless of position, which would pull this volatile content back
        // into the cached prefix and defeat the split. Placing it after the history
        // also reads more correctly — "now" is relative to the latest turn.
        let mut volatile_sections: Vec<String> = Vec::new();

        // Current date/time (always present). Replaces the per-message
        // <timestamp: ...> prefix that was previously attached to each user message.
        let now = chrono::Local::now();
        let tz = now.format("%Z").to_string();
        volatile_sections.push(format!(
            "The current local date and time is {} ({}). \
             Treat this as the authoritative reference for \"now\" when the user \
             asks about today, yesterday, recent events, deadlines, or any other \
             time-relative question. Prior messages in this conversation may have \
             been sent at earlier times; if the exact timing of a previous message \
             matters, ask the user to confirm rather than assuming it is current.",
            now.format("%A, %B %d, %Y %H:%M:%S"),
            tz,
        ));

        // Current task checklist (if any) so the model knows what's pending vs. done.
        if let Some(conv_id) = &conversation_id {
            let task_context = {
                let lib = state.librarian.lock().await;
                lib.format_tasks_for_context(conv_id).unwrap_or(None)
            };
            if let Some(text) = task_context {
                volatile_sections.push(text);
            }
        }

        // Long-term memory recall for this turn (if any).
        if !context_text.is_empty() {
            volatile_sections.push(format!("Long-term memory for this turn:\n\n{}", context_text));
        }

        final_messages.push(Message {
            id: None,
            role: "user".to_string(),
            content: Some(format!(
                "<system-reminder>\n{}\n</system-reminder>",
                volatile_sections.join("\n\n")
            )),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            attachments: None,
            created_at: None,
        });

        tracing::debug!("[DEBUG] Getting tools from MCP Manager...");
        let all_tools = state.mcp_manager.get_all_tools().await;

        let mut tools: Vec<_> = all_tools
            .into_iter()
            .filter(|t| !settings.disabled_tools.contains(&t.name))
            .collect();

        // Inject the built-in update_tasks tool unless the user has disabled it.
        if !settings.disable_builtin_task_tool {
            tools.push(crate::tasks::build_update_tasks_tool());
        }

        // Inject the memory_* built-in tools (memory3 Phase 1). They are
        // exposed only when the DocStore has finished initialising.
        let doc_store_ready = {
            let slot = state.doc_store.lock().await;
            slot.is_some()
        };
        if doc_store_ready {
            for t in crate::memory::docs::tools::build_all() {
                if !settings.disabled_tools.contains(&t.name) {
                    tools.push(t);
                }
            }
        }

        // Inject the `use_skill` built-in tool. Only exposed when at least one
        // skill exists on disk — otherwise it would just be a noisy entry.
        let skill_summaries = state.skills.list().await;
        if !skill_summaries.is_empty() {
            for t in crate::skills::tools::build_all() {
                if !settings.disabled_tools.contains(&t.name) {
                    tools.push(t);
                }
            }
        }

        // Deterministic tool order (prompt-caching Phase 0a). Sort AFTER the
        // builtins are appended so the whole array is canonical. get_all_tools
        // iterates a HashMap (unordered), so without this the tools block — which
        // renders first in the prefix — never caches, and a later cache_control
        // breakpoint on the last tool would land on a nondeterministic entry.
        tools.sort_by(|a, b| a.name.cmp(&b.name));

        tracing::debug!("[DEBUG] Final tool count: {}", tools.len());

        // Phase 1.4: Streaming parity safety
        // Check capabilities
        let provider_type = match provider_id.as_str() {
            "openai" => ProviderType::OpenAI,
            "anthropic" => ProviderType::Anthropic,
            "ollama" => ProviderType::Ollama,
            _ => ProviderType::OpenAICompatible,
        };

        let caps = crate::llm::capabilities::get_capabilities(&provider_type, &model);

        // If streaming is requested but not supported for tools, and we have tools, force stream=false
        let mut effective_stream = stream;
        if stream && !caps.supports_streaming_tools && !tools.is_empty() {
            tracing::warn!(
                "Provider {:?} does not support streaming with tools. Forcing non-streaming.",
                provider_type
            );
            effective_stream = false;
        }
        tracing::info!(
            "🎬 Streaming requested: {}, effective: {}, tools count: {}",
            stream,
            effective_stream,
            tools.len()
        );

        // 5. Instantiate Provider
        let provider_config = settings.providers.get(&provider_id).ok_or_else(|| {
            tracing::error!("Provider not found in settings: {}", provider_id);
            format!("Provider {} not found in settings", provider_id)
        })?;
        if !provider_config.enabled {
            return Err(format!("Provider '{}' is disabled", provider_id));
        }

        // Determine context limit
        let model_config = provider_config.models.iter().find(|m| m.id == model);
        let context_limit = model_config
            .and_then(|m| m.context_window)
            .unwrap_or(128000); // Default to 128k (standard for modern models), fallback was 64k

        // Prune context
        let mut pruned_messages = ContextManager::prune_messages(final_messages, context_limit)
            .map_err(|e| e.to_string())?;
        tracing::debug!("[DEBUG] Messages pruned. Calling provider...");

        // Optional per-provider quirk: collapse every system message into one
        // leading block for servers whose chat template assumes a single system
        // turn (vLLM). Applied after pruning so what the context inspector shows
        // is exactly what goes over the wire.
        if provider_config.squash_system_messages {
            pruned_messages = ContextManager::squash_system_messages(pruned_messages);
            tracing::debug!(
                "[DEBUG] Squashed system messages for provider '{}': {} messages remain",
                provider_id,
                pruned_messages.len()
            );
        }

        // Context Inspection: If enabled, emit context and wait for user approval
        if settings.context_inspection_enabled {
            let request_id = uuid::Uuid::new_v4().to_string();
            let (tx, rx) = tokio::sync::oneshot::channel::<bool>();

            // Store the approval sender
            {
                let mut approvals = state.context_approvals.lock().await;
                approvals.insert(request_id.clone(), tx);
            }

            // Format the context for display
            let context_preview: Vec<serde_json::Value> = pruned_messages
                .iter()
                .map(|msg| {
                    serde_json::json!({
                        "role": msg.role,
                        "content": msg.content.clone().unwrap_or_default(),
                        "reasoning_content": msg.reasoning_content.clone().unwrap_or_default(),
                        "tool_calls": msg.tool_calls.as_ref().map(|tc| serde_json::to_string(tc).unwrap_or_default()),
                        "tool_call_id": msg.tool_call_id.clone(),
                    })
                })
                .collect();

            // Emit context inspection event
            use tauri::Emitter;
            if let Err(e) = app_handle.emit(
                "context-inspection-request",
                serde_json::json!({
                    "request_id": request_id,
                    "messages": context_preview,
                    "tools_count": tools.len(),
                    "provider": provider_id,
                    "model": model,
                }),
            ) {
                tracing::error!("Failed to emit context-inspection-request: {}", e);
                return Err("Failed to emit context inspection request".to_string());
            }

            // Wait for user approval (with timeout)
            match tokio::time::timeout(std::time::Duration::from_secs(300), rx).await {
                Ok(Ok(true)) => {
                    tracing::info!("Context inspection approved");
                }
                Ok(Ok(false)) => {
                    tracing::info!("Context inspection rejected");
                    return Err("Context inspection rejected by user".to_string());
                }
                Ok(Err(_)) => {
                    tracing::error!("Context inspection channel closed unexpectedly");
                    return Err("Context inspection failed".to_string());
                }
                Err(_) => {
                    // Timeout - clean up
                    let mut approvals = state.context_approvals.lock().await;
                    approvals.remove(&request_id);
                    tracing::error!("Context inspection timed out");
                    return Err("Context inspection timed out".to_string());
                }
            }
        }

        let options = Some(GenerationOptions {
            temperature,
            top_p,
            stream,
            max_tokens,
            presence_penalty,
            frequency_penalty,
            reasoning_effort,
        });

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app_handle_for_stream = app_handle.clone();
        let stream_conversation_id = conversation_id.clone();
        let stream_request_id = request_id.clone();

        // Aggregator task: Buffers tokens and emits events every 20ms to avoid flooding the IPC/event loop
        let aggregator_handle = tauri::async_runtime::spawn(async move {
            use tauri::Emitter;
            let mut text_buf = String::new();
            let mut reason_buf = String::new();
            let mut last_emit = std::time::Instant::now();
            let throttle = std::time::Duration::from_millis(20);

            while let Some(content) = rx.recv().await {
                match content {
                    crate::llm::provider::StreamContent::Text(s) => text_buf.push_str(&s),
                    crate::llm::provider::StreamContent::Reasoning(s) => reason_buf.push_str(&s),
                }

                if last_emit.elapsed() >= throttle {
                    if !text_buf.is_empty() {
                        let _ = app_handle_for_stream.emit(
                            "stream-chunk",
                            StreamChunkEvent {
                                request_id: stream_request_id.clone(),
                                conversation_id: stream_conversation_id.clone(),
                                chunk: text_buf.clone(),
                                chunk_type: "text".to_string(),
                            },
                        );
                        text_buf.clear();
                    }
                    if !reason_buf.is_empty() {
                        let _ = app_handle_for_stream.emit(
                            "stream-chunk",
                            StreamChunkEvent {
                                request_id: stream_request_id.clone(),
                                conversation_id: stream_conversation_id.clone(),
                                chunk: reason_buf.clone(),
                                chunk_type: "reasoning".to_string(),
                            },
                        );
                        reason_buf.clear();
                    }
                    last_emit = std::time::Instant::now();
                }
            }

            // Final flush
            if !text_buf.is_empty() {
                let _ = app_handle_for_stream.emit(
                    "stream-chunk",
                    StreamChunkEvent {
                        request_id: stream_request_id.clone(),
                        conversation_id: stream_conversation_id.clone(),
                        chunk: text_buf,
                        chunk_type: "text".to_string(),
                    },
                );
            }
            if !reason_buf.is_empty() {
                let _ = app_handle_for_stream.emit(
                    "stream-chunk",
                    StreamChunkEvent {
                        request_id: stream_request_id.clone(),
                        conversation_id: stream_conversation_id.clone(),
                        chunk: reason_buf,
                        chunk_type: "reasoning".to_string(),
                    },
                );
            }
        });

        let on_token = Box::new(move |content: crate::llm::provider::StreamContent| {
            let _ = tx.send(content);
        });

        let mut on_token_opt = Some(on_token);

        let gen_start = std::time::Instant::now();

        let response_result = match provider_config.provider_type {
            ProviderType::OpenAI | ProviderType::OpenAICompatible => {
                let api_key = provider_config.api_key.clone().unwrap_or_default();
                let base_url = match provider_config.provider_type {
                    ProviderType::OpenAI => None, // always use official base
                    _ => provider_config.base_url.clone(),
                };
                let provider = OpenAiProvider::new(api_key, base_url, model.clone());

                if effective_stream {
                    provider
                        .stream(
                            pruned_messages,
                            tools,
                            options,
                            on_token_opt.take().unwrap(),
                        )
                        .await
                } else {
                    provider.chat(pruned_messages, tools, options).await
                }
            }
            ProviderType::Anthropic => {
                let api_key = provider_config.api_key.clone().unwrap_or_default();
                let base_url = provider_config.base_url.clone();
                let provider = AnthropicProvider::new(api_key, base_url, model.clone())
                    .with_cache_ttl_1h(settings.anthropic_cache_ttl_1h);

                if effective_stream {
                    provider
                        .stream(
                            pruned_messages,
                            tools,
                            options,
                            on_token_opt.take().unwrap(),
                        )
                        .await
                } else {
                    provider.chat(pruned_messages, tools, options).await
                }
            }
            ProviderType::Ollama => {
                let base_url = provider_config
                    .base_url
                    .clone()
                    .unwrap_or("http://localhost:11434".to_string());
                let provider = OllamaProvider::new(base_url, model.clone());

                if effective_stream {
                    provider
                        .stream(
                            pruned_messages,
                            tools,
                            options,
                            on_token_opt.take().unwrap(),
                        )
                        .await
                } else {
                    provider.chat(pruned_messages, tools, options).await
                }
            }
        };

        // Ensure all tokens are emitted by the aggregator before continuing
        drop(on_token_opt); // Explicitly drop sender if it wasn't used to close the channel
        let _ = aggregator_handle.await;

        if effective_stream {
            if let Ok(ref resp) = response_result {
                let duration_ms = gen_start.elapsed().as_millis() as u64;
                let content = resp.content.as_deref().unwrap_or("");
                let token_count = crate::llm::tokenizer::Tokenizer::count_tokens(content)
                    .unwrap_or_else(|_| content.len() / 4);
                let tokens_per_second = if duration_ms > 0 {
                    token_count as f64 * 1000.0 / duration_ms as f64
                } else {
                    0.0
                };
                use tauri::Emitter;
                let _ = app_handle.emit(
                    "stream-stats",
                    StreamStatsEvent {
                        request_id: request_id.clone(),
                        conversation_id: conversation_id.clone(),
                        tokens_per_second,
                        total_tokens: token_count,
                        duration_ms,
                        model: model.clone(),
                        provider: provider_id.clone(),
                    },
                );
            }
        }

        let mut response = response_result.map_err(|e| e.to_string())?;

        // Handle Response (Save & Prune triggers)
        if let Some(conv_id) = conversation_id.clone() {
            let lib = state.librarian.lock().await;
            let tool_calls_json = if let Some(tc) = &response.tool_calls {
                serde_json::to_string(tc).ok()
            } else {
                None
            };

            // Note: If streaming, 'response' contains the FULL aggregated content at the end, so saving works fine.

            let assistant_message_id_for_save = match lib.save_full_message_returning_id(
                &conv_id,
                "assistant",
                response.content.as_deref(),
                tool_calls_json.as_deref(),
                response.tool_call_id.as_deref(),
                response.reasoning_content.as_deref(),
                None,
            ) {
                Ok(id) => Some(id),
                Err(e) => {
                    tracing::error!("Failed to save assistant message for facts: {}", e);
                    None
                }
            };

            if let Some(saved_id) = &assistant_message_id_for_save {
                response.id = Some(saved_id.clone());
            }

            // Trigger Background Pruning (Fire & Forget)
            let app_handle_for_pruning = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = attempt_pruning(
                    app_handle_for_pruning,
                    librarian_arc.clone(),
                    provider_id_bg.clone(),
                    model_bg.clone(),
                    conv_id_bg.clone().unwrap_or_default(),
                )
                .await
                {
                    tracing::error!("Pruning Error: {}", e);
                }
            });

            // memory3 Phase 3: per-turn assistant fact extraction has been
            // removed. Facts are only written via the explicit / session_end
            // policies or the `memory_remember_fact` LLM tool. The captured
            // `assistant_message_id_for_save` is still used above to set
            // `response.id`; nothing else is needed here.
            let _ = &assistant_message_id_for_save;
        }

        Ok(response)
    });

    // Store abort handle
    let abort_handle = task.abort_handle();
    {
        let mut handle_guard = state.active_task.lock().await;
        *handle_guard = Some(abort_handle);
    }

    // Await task
    match task.await {
        Ok(res) => {
            // Clear handle
            let mut handle_guard = state.active_task.lock().await;
            *handle_guard = None;
            res
        }
        Err(e) => {
            // Task fail (cancelled or panic)
            let mut handle_guard = state.active_task.lock().await;
            *handle_guard = None;
            if e.is_cancelled() {
                Err("Generation cancelled by user.".to_string())
            } else {
                Err(format!("Task execution failed: {}", e))
            }
        }
    }
}

#[tauri::command]
pub async fn count_conversation_tokens(messages: Vec<Message>) -> Result<usize, String> {
    let mut total = 0;
    for msg in messages {
        total += crate::llm::tokenizer::Tokenizer::count_message_tokens(&msg)
            .map_err(|e| e.to_string())?;
    }
    Ok(total)
}

pub async fn attempt_pruning(
    app: tauri::AppHandle,
    librarian: Arc<Mutex<crate::memory::librarian::Librarian>>,
    provider_id: String,
    model: String,
    conversation_id: String,
) -> Result<(), String> {
    let limit = 50;
    let prune_count = 20;

    // Check count
    let count = {
        let lib = librarian.lock().await;
        lib.get_message_count(&conversation_id)
            .map_err(|e| e.to_string())?
    };

    if count > limit {
        println!("Pruning memory: {} messages found (limit {})", count, limit);

        // Get oldest messages
        let oldest = {
            let lib = librarian.lock().await;
            lib.get_oldest_messages(&conversation_id, prune_count)
                .map_err(|e| e.to_string())?
        };

        if oldest.is_empty() {
            return Ok(());
        }

        // Format for summarization
        let mut text_to_summarize = String::new();
        let mut ids_to_delete = Vec::new();
        let mut last_timestamp = String::new();

        for (id, role, content, ts) in oldest {
            text_to_summarize.push_str(&format!("{}: {}\n", role, content));
            ids_to_delete.push(id);
            last_timestamp = ts;
        }

        // Retrieve Provider Config
        let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
        let settings_path = config_dir.join("settings.json");
        let settings = Settings::load_migrated(&settings_path);

        let provider_config = settings
            .providers
            .get(&provider_id)
            .ok_or_else(|| format!("Provider '{}' not found", provider_id))?;

        if !provider_config.enabled {
            return Ok(());
        } // Skip pruning if provider disabled

        // Create Provider
        let provider_response = match provider_config.provider_type {
            ProviderType::OpenAI | ProviderType::OpenAICompatible => {
                let api_key = provider_config.api_key.clone().unwrap_or_default();
                let base_url = match provider_config.provider_type {
                    ProviderType::OpenAI => None,
                    _ => provider_config.base_url.clone(),
                };
                let provider = OpenAiProvider::new(api_key, base_url, model.clone());
                provider.chat(vec![Message {
                    id: None,
                    role: "user".to_string(),
                    content: Some(format!("Summarize the following conversation segment concisely, preserving key facts:\n\n{}", text_to_summarize)),
                    tool_calls: None,
                    tool_call_id: None,
                    attachments: None,
                    reasoning_content: None,
                    created_at: None,
                }], vec![], None).await
            }
            ProviderType::Anthropic => {
                let api_key = provider_config.api_key.clone().unwrap_or_default();
                let base_url = provider_config.base_url.clone();
                let provider = AnthropicProvider::new(api_key, base_url, model.clone());
                provider.chat(vec![Message {
                    id: None,
                    role: "user".to_string(),
                    content: Some(format!("Summarize the following conversation segment concisely, preserving key facts:\n\n{}", text_to_summarize)),
                    tool_calls: None,
                    tool_call_id: None,
                    attachments: None,
                    reasoning_content: None,
                    created_at: None,
                }], vec![], None).await
            }
            ProviderType::Ollama => {
                let base_url = provider_config
                    .base_url
                    .clone()
                    .unwrap_or("http://localhost:11434".to_string());
                let provider = OllamaProvider::new(base_url, model.clone());
                provider.chat(vec![Message {
                    id: None,
                    role: "user".to_string(),
                    content: Some(format!("Summarize the following conversation segment concisely, preserving key facts:\n\n{}", text_to_summarize)),
                    tool_calls: None,
                    tool_call_id: None,
                    attachments: None,
                    reasoning_content: None,
                    created_at: None,
                }], vec![], None).await
            }
        };

        match provider_response {
            Ok(msg) => {
                if let Some(summary) = msg.content {
                    let lib = librarian.lock().await;
                    // Save summary with timestamp of the LAST deleted message so it sits in the right place
                    let formatted_summary = format!("[Old Memory Summary]: {}", summary);
                    lib.save_summary(&conversation_id, &formatted_summary, &last_timestamp)
                        .map_err(|e| e.to_string())?;
                    lib.delete_messages(&ids_to_delete)
                        .map_err(|e| e.to_string())?;
                    tracing::debug!("Pruned {} messages.", prune_count);
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}
