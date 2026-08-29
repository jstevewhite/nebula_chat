use crate::llm::provider::{
    GenerationOptions, LlmProvider, Message, StreamContent, ToolDefinition,
};
use crate::llm::think_tag::{TagScrubber, ThinkTagSplitter};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};

fn sanitize_base_url(input: Option<String>, default_: &str) -> String {
    let mut base = input.unwrap_or_else(|| default_.to_string());
    // Trim trailing slashes
    while base.ends_with('/') {
        base.pop();
    }
    // Strip trailing /v1 if present
    if base.ends_with("/v1") {
        base.truncate(base.len() - 3);
    }
    base
}

fn extract_text_from_content(msg_content: &Value) -> String {
    // Handles OpenAI message.content which can be a string or an array of parts
    if let Some(s) = msg_content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = msg_content.as_array() {
        // Any part carrying a `text` field counts, whatever its `type` tag says.
        // Keying off `type == "text"` alone silently drops the response when a
        // multimodal server labels its text parts something else (`output_text`).
        let mut out = String::new();
        for part in arr {
            if let Some(txt) = part.get("text").and_then(|v| v.as_str()) {
                out.push_str(txt);
            } else {
                tracing::warn!("Ignoring content part with no `text` field: {}", part);
            }
        }
        return out;
    }
    String::new()
}

/// Routes streamed deltas to the text and reasoning channels.
///
/// Providers split reasoning from content in one of two ways: a dedicated
/// `reasoning_content` field, or inline `<think>...</think>` tags in the content
/// stream. Nebula supports both, but they must not be applied at once. Once a
/// provider has used the dedicated field, the inline splitter is retired — a
/// stray unmatched `<think>` reaching the content channel (as happens when a
/// server-side reasoning parser consumes the closing tag but leaks the opening
/// one) would otherwise latch the splitter into reasoning mode with no closing
/// tag left to bring it back, routing the entire answer to the reasoning pane
/// and leaving the message body empty.
enum ContentMode {
    /// No dedicated reasoning field seen yet: split inline `<think>` blocks.
    Split(ThinkTagSplitter),
    /// Provider separates reasoning itself: content is all text, minus any
    /// leaked tag artifacts.
    Scrub(TagScrubber),
}

struct ReasoningRouter {
    content_mode: ContentMode,
    text: String,
    reasoning: String,
}

impl ReasoningRouter {
    fn new() -> Self {
        Self {
            content_mode: ContentMode::Split(ThinkTagSplitter::new()),
            text: String::new(),
            reasoning: String::new(),
        }
    }

    fn emit_text<F: Fn(StreamContent)>(&mut self, chunk: &str, emit: &F) {
        if chunk.is_empty() {
            return;
        }
        emit(StreamContent::Text(chunk.to_string()));
        self.text.push_str(chunk);
    }

    fn emit_reasoning<F: Fn(StreamContent)>(&mut self, chunk: &str, emit: &F) {
        if chunk.is_empty() {
            return;
        }
        emit(StreamContent::Reasoning(chunk.to_string()));
        self.reasoning.push_str(chunk);
    }

    /// Feed a chunk from a dedicated reasoning field. Retires the inline
    /// splitter, flushing anything it still holds.
    fn push_reasoning<F: Fn(StreamContent)>(&mut self, chunk: &str, emit: &F) {
        if chunk.is_empty() {
            // Some servers emit `reasoning_content: ""` on every delta whether
            // or not the model reasons. Retiring the splitter on that would
            // disable inline <think> splitting for the whole stream.
            return;
        }
        if let ContentMode::Split(splitter) = &mut self.content_mode {
            tracing::debug!(
                "Provider uses a dedicated reasoning field; retiring the <think> splitter"
            );
            let (text_tail, reasoning_tail) = splitter.flush();
            self.content_mode = ContentMode::Scrub(TagScrubber::new());
            self.emit_text(&text_tail, emit);
            self.emit_reasoning(&reasoning_tail, emit);
        }
        self.emit_reasoning(chunk, emit);
    }

    /// Feed a chunk from the content channel.
    fn push_content<F: Fn(StreamContent)>(&mut self, chunk: &str, emit: &F) {
        let (text_out, reasoning_out) = match &mut self.content_mode {
            ContentMode::Split(splitter) => splitter.push(chunk),
            ContentMode::Scrub(scrubber) => (scrubber.push(chunk), String::new()),
        };
        self.emit_text(&text_out, emit);
        self.emit_reasoning(&reasoning_out, emit);
    }

    /// Flush whatever the splitter was holding back for a possible tag match.
    fn finish<F: Fn(StreamContent)>(&mut self, emit: &F) {
        let (text_tail, reasoning_tail) = match &mut self.content_mode {
            ContentMode::Split(splitter) => splitter.flush(),
            ContentMode::Scrub(scrubber) => (scrubber.flush(), String::new()),
        };
        self.emit_text(&text_tail, emit);
        self.emit_reasoning(&reasoning_tail, emit);
    }
}

pub struct OpenAiProvider {
    client: Client,
    api_key: String,
    base_url: String,
    model: String,
}

impl OpenAiProvider {
    pub fn new(api_key: String, base_url: Option<String>, model: String) -> Self {
        let base = sanitize_base_url(base_url, "https://api.openai.com");
        Self {
            client: Client::new(),
            api_key,
            base_url: base,
            model,
        }
    }

    fn sanitize_messages(messages: Vec<Message>) -> Vec<Message> {
        let mut healed = messages;

        // Pass 1: Heal IDs (Block-based)
        // We iterate through the messages. When we find an Assistant message with tool_calls,
        // we look ahead to see how many Tool messages follow it.
        // We then try to assign missing IDs to those Tool messages sequentially.
        let len = healed.len();
        for i in 0..len {
            if healed[i].role == "assistant" {
                if let Some(calls) = &healed[i].tool_calls {
                    if !calls.is_empty() {
                        // Gather IDs from this assistant message
                        let valid_ids: Vec<Option<String>> = calls
                            .iter()
                            .map(|c| c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
                            .collect();

                        // Look ahead for sequential tool messages
                        let mut tool_idx = 0;
                        for j in (i + 1)..len {
                            if healed[j].role == "tool" {
                                // If this tool message has no ID (or empty), try to assign one
                                let needs_id = match &healed[j].tool_call_id {
                                    Some(id) => id.trim().is_empty(),
                                    None => true,
                                };

                                if needs_id {
                                    if let Some(Some(target_id)) = valid_ids.get(tool_idx) {
                                        tracing::warn!("Healed missing tool_call_id for message at index {} using assistant call index {}", j, tool_idx);
                                        healed[j].tool_call_id = Some(target_id.clone());
                                    }
                                }
                                tool_idx += 1;
                            } else {
                                // Stop if we hit a non-tool message (e.g. user or another assistant)
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Pass 2: Prune invalid
        let mut final_msgs: Vec<Message> = Vec::new();
        let len = healed.len();

        for i in 0..len {
            let mut msg = healed[i].clone();

            if msg.role == "tool" {
                // 1. Must have valid ID
                let has_valid_id = match &msg.tool_call_id {
                    Some(id) => !id.trim().is_empty(),
                    None => false,
                };

                if !has_valid_id {
                    tracing::warn!("Dropping invalid tool message without ID at index {}", i);
                    continue;
                }

                // 2. Must be preceded by Assistant or Tool (Sequential) in the FINAL stream
                // If it's the first message, it's definitely an orphan (unless system msg exists? No, system usually at 0)
                // Actually, if final_msgs is empty, it's an orphan.
                // If final_msgs.last() is Not Assistant AND Not Tool, it's an orphan.

                let is_orphan = if let Some(last) = final_msgs.last() {
                    let r = last.role.as_str();
                    r != "assistant" && r != "tool"
                } else {
                    true // Orphan at start of queue
                };

                if is_orphan {
                    tracing::warn!(
                        "Dropping orphaned tool message at index {} (preceded by {:?})",
                        i,
                        final_msgs.last().map(|m| &m.role)
                    );
                    continue;
                }

                // 3. Validate that tool_call_id references an actual tool call in a preceding assistant message
                // Search backwards through final_msgs to find the assistant message with this tool_call_id
                let tool_call_id = msg.tool_call_id.as_ref().unwrap(); // Safe: validated above
                let mut found_matching_call = false;
                
                for prev_msg in final_msgs.iter().rev() {
                    if prev_msg.role == "assistant" {
                        if let Some(calls) = &prev_msg.tool_calls {
                            // Check if any tool_call has this ID
                            found_matching_call = calls.iter().any(|call| {
                                call.get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|id| id == tool_call_id)
                                    .unwrap_or(false)
                            });
                            if found_matching_call {
                                break; // Found it, stop searching
                            }
                        }
                    }
                }

                if !found_matching_call {
                    tracing::error!(
                        "SANITIZE: Dropping tool message at index {} with invalid tool_call_id '{}' (not found in any preceding assistant message). Searched {} assistant messages.",
                        i,
                        tool_call_id,
                        final_msgs.iter().filter(|m| m.role == "assistant").count()
                    );
                    continue;
                }
            } else if msg.role == "assistant" {
                // 1. Validate internal integrity of tool_calls (must have IDs)
                if let Some(tc) = &mut msg.tool_calls {
                    tc.retain(|call| {
                         let has_id = call.get("id").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false);
                         if !has_id {
                             tracing::warn!("Pruning malformed tool_call without ID inside assistant message at index {}", i);
                         }
                         has_id
                     });
                    // If filtered to empty, set to None
                    if tc.is_empty() {
                        msg.tool_calls = None;
                    }
                }

                // 2. Check for orphaned tool calls
                let mut has_tool_calls = false;
                if let Some(tc) = &msg.tool_calls {
                    if !tc.is_empty() {
                        has_tool_calls = true;
                    }
                }

                if has_tool_calls {
                    // Check if next is tool.
                    let next_is_valid_tool = if i + 1 < len {
                        let next = &healed[i + 1];
                        match &next.tool_call_id {
                            Some(id) => next.role == "tool" && !id.trim().is_empty(),
                            None => false,
                        }
                    } else {
                        false
                    };

                    // If it's the last message, it's fine (pending execution).
                    let is_last = i == len - 1;

                    if !is_last && !next_is_valid_tool {
                        if let Some(calls) = &msg.tool_calls {
                            let ids: Vec<String> = calls.iter()
                                .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
                                .collect();
                            tracing::error!("SANITIZE: Removing orphaned tool_calls {:?} from assistant at index {} (no following tool messages)", ids, i);
                        }
                        msg.tool_calls = None;

                        // If content also empty, drop?
                        let has_content =
                            msg.content.as_ref().map(|s| !s.is_empty()).unwrap_or(false);
                        if !has_content {
                            tracing::error!("SANITIZE: Dropping empty assistant message at index {}", i);
                            continue;
                        }
                    }
                }
            }

            final_msgs.push(msg);
        }

        final_msgs
    }
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    async fn chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        options: Option<GenerationOptions>,
    ) -> Result<Message> {
        // Log message roles for debugging
        let role_seq: Vec<String> = messages.iter().map(|m| {
            if m.role == "tool" {
                format!("tool(id:{:?})", m.tool_call_id)
            } else {
                m.role.clone()
            }
        }).collect();
        tracing::debug!("OpenAI chat called with {} messages: {:?}", messages.len(), role_seq);
        
        let messages = Self::sanitize_messages(messages);

        // Log final message count and roles after sanitization
        let sanitized_roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        tracing::debug!("After sanitization: {} messages: {:?}", messages.len(), sanitized_roles);

        // Log detailed info about assistant messages with tool_calls
        for (idx, msg) in messages.iter().enumerate() {
            if msg.role == "assistant" && msg.tool_calls.is_some() {
                if let Some(calls) = &msg.tool_calls {
                    let ids: Vec<String> = calls.iter()
                        .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
                        .collect();
                    tracing::warn!("Assistant at index {} has tool_calls with IDs: {:?}", idx, ids);
                }
            }
        }
        
        // Log and validate tool messages have valid IDs
        for (idx, msg) in messages.iter().enumerate() {
            if msg.role == "tool" {
                tracing::warn!(
                    "Tool message at index {}: tool_call_id = {:?}, content preview = {:?}",
                    idx,
                    msg.tool_call_id,
                    msg.content.as_ref().map(|c| &c[..c.len().min(100)])
                );

                // Validate tool message has valid tool_call_id
                match &msg.tool_call_id {
                    Some(id) if !id.trim().is_empty() => {
                        // Valid
                    }
                    Some(_) => {
                        return Err(anyhow::anyhow!(
                            "CRITICAL: Tool message at index {} has empty tool_call_id. This violates API requirements.",
                            idx
                        ));
                    }
                    None => {
                        return Err(anyhow::anyhow!(
                            "CRITICAL: Tool message at index {} missing tool_call_id field. This violates API requirements.",
                            idx
                        ));
                    }
                }
            }
        }

        let openai_tools: Vec<Value> = tools
            .into_iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema
                    }
                })
            })
            .collect();

        let formatted_messages: Vec<Value> = messages
            .into_iter()
            .map(|msg| {
                if let Some(attachments) = &msg.attachments {
                    let mut content_parts = Vec::new();
                    let mut text_content = msg.content.clone().unwrap_or_default();

                    // Process Text Attachments
                    for att in attachments {
                        if !att.is_binary {
                            text_content.push_str(&format!(
                                "\n\nFile: {}\n```\n{}\n```",
                                att.name, att.data
                            ));
                        }
                    }

                    // Add Main Text Part (with appended text attachments)
                    if !text_content.is_empty() {
                        content_parts.push(json!({
                            "type": "text",
                            "text": text_content
                        }));
                    }

                    // Process Image Attachments
                    for att in attachments {
                        if att.is_binary {
                            content_parts.push(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": att.data
                                }
                            }));
                        }
                    }

                    if !content_parts.is_empty() {
                        // Preserve tool_call_id/tool_calls even when attachments are present
                        let mut obj = json!({
                            "role": msg.role,
                            "content": content_parts
                        });

                        if let Some(tool_call_id) = msg
                            .tool_call_id
                            .as_ref()
                            .filter(|id| !id.trim().is_empty())
                        {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("tool_call_id".to_string(), json!(tool_call_id));
                        }

                        if let Some(tool_calls) = &msg.tool_calls {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("tool_calls".to_string(), json!(tool_calls));
                        }

                        if let Some(reasoning) = &msg.reasoning_content {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("reasoning_content".to_string(), json!(reasoning));
                        }

                        return obj;
                    }
                }

                // Default handling - exclude 'id' field as OpenAI doesn't accept it
                let mut obj = json!({
                    "role": msg.role,
                });

                if let Some(content) = msg.content {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("content".to_string(), json!(content));
                }

                if let Some(tool_call_id) = msg.tool_call_id {
                    // Only insert if not empty/whitespace
                    if !tool_call_id.trim().is_empty() {
                        obj.as_object_mut()
                            .unwrap()
                            .insert("tool_call_id".to_string(), json!(tool_call_id));
                    }
                    // Note: Empty tool_call_id already validated above, won't reach here for tool messages
                }

                if let Some(tool_calls) = msg.tool_calls {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("tool_calls".to_string(), json!(tool_calls));
                }

                if let Some(reasoning) = &msg.reasoning_content {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("reasoning_content".to_string(), json!(reasoning));
                }

                obj
            })
            .collect();

        let mut body = json!({
            "model": self.model,
            "messages": formatted_messages,
        });

        if let Some(opts) = options {
            // Anthropic-backed models (e.g. `claude-*` served through a
            // LiteLLM/OpenAI-compatible proxy) reject `temperature` and `top_p`
            // when both are present. The UI defaults both to non-None, so pick
            // one — temperature wins, matching the Anthropic provider's
            // `apply_sampling_options`. Sending only one is also OpenAI's own
            // recommendation.
            match (opts.temperature, opts.top_p) {
                (Some(temp), _) => {
                    body.as_object_mut()
                        .unwrap()
                        .insert("temperature".to_string(), json!(temp));
                }
                (None, Some(top_p)) => {
                    body.as_object_mut()
                        .unwrap()
                        .insert("top_p".to_string(), json!(top_p));
                }
                (None, None) => {}
            }
            if let Some(max_tokens) = opts.max_tokens {
                body.as_object_mut()
                    .unwrap()
                    .insert("max_tokens".to_string(), json!(max_tokens));
            }
            if let Some(presence_penalty) = opts.presence_penalty {
                body.as_object_mut()
                    .unwrap()
                    .insert("presence_penalty".to_string(), json!(presence_penalty));
            }
            if let Some(frequency_penalty) = opts.frequency_penalty {
                body.as_object_mut()
                    .unwrap()
                    .insert("frequency_penalty".to_string(), json!(frequency_penalty));
            }
            if let Some(reasoning_effort) = opts.reasoning_effort {
                body.as_object_mut()
                    .unwrap()
                    .insert("reasoning_effort".to_string(), json!(reasoning_effort));
            }
        }

        if !openai_tools.is_empty() {
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), json!(openai_tools));
        }

        let url = format!(
            "{}/v1/chat/completions",
            self.base_url.trim_end_matches('/')
        );

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await
            .context("Failed to send request")?;

        if !resp.status().is_success() {
            let error_text = resp.text().await?;
            return Err(anyhow::anyhow!("OpenAI API Error: {}", error_text));
        }

        let json: Value = resp.json().await?;
        let choice = &json["choices"][0]["message"];

        let content_text = extract_text_from_content(&choice["content"]);
        let tool_calls = choice
            .get("tool_calls")
            .cloned()
            .and_then(|v| v.as_array().cloned());

        let reasoning_from_field = choice
            .get("reasoning_content")
            .and_then(|v| v.as_str())
            // An empty string proves nothing about the provider; treating it as
            // "the server already split reasoning out" would scrub a real inline
            // <think> block into the answer body.
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        // Split inline <think>...</think> out of the main content (MiniMax, etc.).
        // Skipped entirely when the server populated `reasoning_content`: it has
        // already done the split, and a stray unmatched `<think>` left in the
        // content would otherwise route the entire answer to the reasoning
        // channel and leave the message body empty.
        let (clean_content, inline_reasoning) = if reasoning_from_field.is_some() {
            // Server already split reasoning out; drop any leaked tag artifact
            // rather than rendering it, and never treat it as a mode switch.
            let mut scrubber = TagScrubber::new();
            let mut text = scrubber.push(&content_text);
            text.push_str(&scrubber.flush());
            (text, String::new())
        } else {
            let mut splitter = ThinkTagSplitter::new();
            let (mut text, mut reasoning) = splitter.push(&content_text);
            let (text_tail, reasoning_tail) = splitter.flush();
            text.push_str(&text_tail);
            reasoning.push_str(&reasoning_tail);
            (text, reasoning)
        };

        let reasoning_content = match (reasoning_from_field, inline_reasoning) {
            (Some(field), inline) if inline.is_empty() => Some(field),
            (Some(field), inline) => Some(format!("{}\n{}", field, inline)),
            (None, inline) if inline.is_empty() => None,
            (None, inline) => Some(inline),
        };

        let content_text = clean_content;

        if content_text.is_empty()
            && reasoning_content.is_none()
            && (tool_calls.is_none() || tool_calls.as_ref().unwrap().is_empty())
        {
            let raw = json.to_string();
            let truncated = if raw.len() > 2000 {
                format!("{}...", &raw[..2000])
            } else {
                raw
            };
            return Err(anyhow::anyhow!(
                "OpenAI returned empty message. Raw response: {}",
                truncated
            ));
        }

        let content = if content_text.is_empty() {
            None
        } else {
            Some(content_text)
        };

        Ok(Message {
            id: None,
            role: "assistant".to_string(),
            content,
            reasoning_content,
            tool_calls,
            tool_call_id: None,
            attachments: None,
            created_at: None,
        })
    }

    async fn stream(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        options: Option<GenerationOptions>,
        on_token: Box<dyn Fn(StreamContent) + Send + Sync>,
    ) -> Result<Message> {
        let messages = Self::sanitize_messages(messages);
        
        // Log final message count and roles after sanitization
        let sanitized_roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        tracing::debug!("Stream after sanitization: {} messages: {:?}", messages.len(), sanitized_roles);
        
        // Log and validate tool messages have valid IDs
        for (idx, msg) in messages.iter().enumerate() {
            if msg.role == "tool" {
                tracing::debug!(
                    "Stream tool message at index {}: tool_call_id = {:?}",
                    idx,
                    msg.tool_call_id
                );

                // Validate tool message has valid tool_call_id
                match &msg.tool_call_id {
                    Some(id) if !id.trim().is_empty() => {
                        // Valid
                    }
                    Some(_) => {
                        return Err(anyhow::anyhow!(
                            "CRITICAL: Tool message at index {} has empty tool_call_id. This violates API requirements.",
                            idx
                        ));
                    }
                    None => {
                        return Err(anyhow::anyhow!(
                            "CRITICAL: Tool message at index {} missing tool_call_id field. This violates API requirements.",
                            idx
                        ));
                    }
                }
            }
        }

        let openai_tools: Vec<Value> = tools
            .into_iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema
                    }
                })
            })
            .collect();

        let formatted_messages: Vec<Value> = messages
            .into_iter()
            .map(|msg| {
                if let Some(attachments) = &msg.attachments {
                    let mut content_parts = Vec::new();
                    let mut text_content = msg.content.clone().unwrap_or_default();

                    for att in attachments {
                        if !att.is_binary {
                            text_content.push_str(&format!(
                                "\n\nFile: {}\n```\n{}\n```",
                                att.name, att.data
                            ));
                        }
                    }

                    if !text_content.is_empty() {
                        content_parts.push(json!({
                            "type": "text",
                            "text": text_content
                        }));
                    }

                    for att in attachments {
                        if att.is_binary {
                            content_parts.push(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": att.data
                                }
                            }));
                        }
                    }

                    if !content_parts.is_empty() {
                        let mut obj = json!({
                            "role": msg.role,
                            "content": content_parts
                        });

                        if let Some(tool_call_id) = msg
                            .tool_call_id
                            .as_ref()
                            .filter(|id| !id.trim().is_empty())
                        {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("tool_call_id".to_string(), json!(tool_call_id));
                        }

                        if let Some(tool_calls) = &msg.tool_calls {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("tool_calls".to_string(), json!(tool_calls));
                        }

                        if let Some(reasoning) = &msg.reasoning_content {
                            obj.as_object_mut()
                                .unwrap()
                                .insert("reasoning_content".to_string(), json!(reasoning));
                        }

                        return obj;
                    }
                }

                // Default handling - exclude 'id' field as OpenAI doesn't accept it
                let mut obj = json!({
                    "role": msg.role,
                });

                if let Some(content) = msg.content {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("content".to_string(), json!(content));
                }

                if let Some(tool_call_id) = msg.tool_call_id {
                    // Only insert if not empty/whitespace
                    if !tool_call_id.trim().is_empty() {
                        obj.as_object_mut()
                            .unwrap()
                            .insert("tool_call_id".to_string(), json!(tool_call_id));
                    }
                    // Note: Empty tool_call_id already validated above, won't reach here for tool messages
                }

                if let Some(tool_calls) = msg.tool_calls {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("tool_calls".to_string(), json!(tool_calls));
                }

                if let Some(reasoning) = &msg.reasoning_content {
                    obj.as_object_mut()
                        .unwrap()
                        .insert("reasoning_content".to_string(), json!(reasoning));
                }

                obj
            })
            .collect();

        let mut body = json!({
            "model": self.model,
            "messages": formatted_messages,
            "stream": true,
            // Attempt to request reasoning for compatible models (like DeepSeek via specialized providers)
            // Most standard providers ignore unknown fields, but strict ones might fail.
            // We'll add it if the model name suggests DeepSeek or similar, or just try it.
            // For now, let's only add it if it's NOT a standard OpenAI model to avoid validation errors.
            // "include_reasoning": true
        });

        if let Some(opts) = options {
            // Anthropic-backed models (e.g. `claude-*` served through a
            // LiteLLM/OpenAI-compatible proxy) reject `temperature` and `top_p`
            // when both are present. The UI defaults both to non-None, so pick
            // one — temperature wins, matching the Anthropic provider's
            // `apply_sampling_options`. Sending only one is also OpenAI's own
            // recommendation.
            match (opts.temperature, opts.top_p) {
                (Some(temp), _) => {
                    body.as_object_mut()
                        .unwrap()
                        .insert("temperature".to_string(), json!(temp));
                }
                (None, Some(top_p)) => {
                    body.as_object_mut()
                        .unwrap()
                        .insert("top_p".to_string(), json!(top_p));
                }
                (None, None) => {}
            }
            if let Some(max_tokens) = opts.max_tokens {
                body.as_object_mut()
                    .unwrap()
                    .insert("max_tokens".to_string(), json!(max_tokens));
            }
            if let Some(presence_penalty) = opts.presence_penalty {
                body.as_object_mut()
                    .unwrap()
                    .insert("presence_penalty".to_string(), json!(presence_penalty));
            }
            if let Some(frequency_penalty) = opts.frequency_penalty {
                body.as_object_mut()
                    .unwrap()
                    .insert("frequency_penalty".to_string(), json!(frequency_penalty));
            }
            if let Some(reasoning_effort) = opts.reasoning_effort {
                body.as_object_mut()
                    .unwrap()
                    .insert("reasoning_effort".to_string(), json!(reasoning_effort));
            }
        }

        if !openai_tools.is_empty() {
            body.as_object_mut()
                .unwrap()
                .insert("tools".to_string(), json!(openai_tools));
        }

        let url = format!(
            "{}/v1/chat/completions",
            self.base_url.trim_end_matches('/')
        );

        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "text/event-stream")
            .json(&body)
            .send()
            .await
            .context("Failed to send stream request")?;

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!(
                "OpenAI stream error: {} — {}",
                status,
                body_text
            ));
        }

        let mut stream = response.bytes_stream();

        let mut router = ReasoningRouter::new();
        let mut tool_calls_acc: Vec<Value> = Vec::new();

        let mut sse_buffer = String::new();
        let mut saw_any_delta = false;

        let mut current_tool_index: Option<usize> = None;
        let mut current_tool_id = String::new();
        let mut current_tool_name = String::new();
        let mut current_tool_args = String::new();

        'outer: while let Some(item) = stream.next().await {
            let chunk = item?;
            let chunk_norm = String::from_utf8_lossy(&chunk).replace("\r\n", "\n");
            sse_buffer.push_str(&chunk_norm);

            loop {
                if let Some(idx) = sse_buffer.find("\n\n") {
                    let event = sse_buffer[..idx].to_string();
                    sse_buffer.drain(..idx + 2);

                    for line in event.lines() {
                        if !line.starts_with("data: ") {
                            continue;
                        }
                        let data = line[6..].trim();
                        if data == "[DONE]" {
                            sse_buffer.clear();
                            break 'outer;
                        }

                        if let Ok(json) = serde_json::from_str::<Value>(data) {
                            if let Some(choices) = json["choices"].as_array() {
                                if let Some(choice) = choices.first() {
                                    if let Some(delta) = choice.get("delta") {
                                        tracing::debug!("Raw delta: {:?}", delta);

                                        // Reasoning (DeepSeek/Qwen/vLLM) — check common
                                        // fields. Handled BEFORE content so a delta
                                        // carrying both retires the inline splitter before
                                        // any of its content is routed.
                                        let reasoning_chunk = delta
                                            .get("reasoning_content")
                                            .or_else(|| delta.get("reasoning"))
                                            .or_else(|| delta.get("thinking"))
                                            .and_then(|v| v.as_str())
                                            .filter(|s| !s.is_empty());

                                        if let Some(reasoning_str) = reasoning_chunk {
                                            tracing::debug!(
                                                "🧩 Reasoning chunk: {}",
                                                reasoning_str
                                            );
                                            router.push_reasoning(reasoning_str, &on_token);
                                            saw_any_delta = true;
                                        }

                                        if let Some(content_str) = delta["content"].as_str() {
                                            router.push_content(content_str, &on_token);
                                            saw_any_delta = true;
                                        } else if let Some(parts) = delta["content"].as_array() {
                                            // Accept any part carrying a `text` field rather
                                            // than only `type == "text"` — multimodal servers
                                            // use other tags (e.g. `output_text`), and
                                            // dropping those silently loses the response.
                                            for part in parts {
                                                if let Some(txt) =
                                                    part.get("text").and_then(|v| v.as_str())
                                                {
                                                    router.push_content(txt, &on_token);
                                                    saw_any_delta = true;
                                                } else {
                                                    tracing::warn!(
                                                        "Ignoring content part with no `text` field: {}",
                                                        part
                                                    );
                                                }
                                            }
                                        }

                                        // Tool Calls
                                        if let Some(delta_tool_calls) =
                                            delta["tool_calls"].as_array()
                                        {
                                            for tc in delta_tool_calls {
                                                let index =
                                                    tc["index"].as_u64().unwrap_or(0) as usize;

                                                if current_tool_index != Some(index) {
                                                    if !current_tool_id.is_empty() {
                                                        tool_calls_acc.push(json!({
                                                            "id": current_tool_id,
                                                            "type": "function",
                                                            "function": {
                                                                "name": current_tool_name,
                                                                "arguments": current_tool_args
                                                            }
                                                        }));
                                                    }

                                                    current_tool_index = Some(index);
                                                    current_tool_id =
                                                        tc["id"].as_str().unwrap_or("").to_string();
                                                    current_tool_name = tc["function"]["name"]
                                                        .as_str()
                                                        .unwrap_or("")
                                                        .to_string();
                                                    current_tool_args = tc["function"]["arguments"]
                                                        .as_str()
                                                        .unwrap_or("")
                                                        .to_string();
                                                } else {
                                                    if let Some(args) =
                                                        tc["function"]["arguments"].as_str()
                                                    {
                                                        current_tool_args.push_str(args);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    break;
                }
            }
        }

        if !current_tool_id.is_empty() {
            tool_calls_acc.push(json!({
                "id": current_tool_id,
                "type": "function",
                "function": {
                    "name": current_tool_name,
                    "arguments": current_tool_args
                }
            }));
        }

        // Flush anything the splitter was holding for a possible tag match.
        router.finish(&on_token);
        let full_content = router.text;
        let full_reasoning = router.reasoning;

        if full_content.is_empty()
            && full_reasoning.is_empty()
            && tool_calls_acc.is_empty()
            && !saw_any_delta
        {
            return Err(anyhow::anyhow!("OpenAI streaming returned no content"));
        }

        Ok(Message {
            id: None,
            role: "assistant".to_string(),
            content: if full_content.is_empty() {
                None
            } else {
                Some(full_content)
            },
            reasoning_content: if full_reasoning.is_empty() {
                None
            } else {
                Some(full_reasoning)
            },
            tool_calls: if tool_calls_acc.is_empty() {
                None
            } else {
                Some(tool_calls_acc)
            },
            tool_call_id: None,
            attachments: None,
            created_at: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_base_url_uses_default_when_none() {
        assert_eq!(
            sanitize_base_url(None, "https://api.openai.com"),
            "https://api.openai.com"
        );
    }

    #[test]
    fn sanitize_base_url_trims_trailing_slashes() {
        assert_eq!(
            sanitize_base_url(Some("https://api.openai.com/".to_string()), "default"),
            "https://api.openai.com"
        );
        assert_eq!(
            sanitize_base_url(Some("https://api.openai.com///".to_string()), "default"),
            "https://api.openai.com"
        );
    }

    #[test]
    fn sanitize_base_url_strips_trailing_v1() {
        assert_eq!(
            sanitize_base_url(Some("https://api.openai.com/v1".to_string()), "default"),
            "https://api.openai.com"
        );
    }

    #[test]
    fn sanitize_base_url_strips_v1_after_trimming_slashes() {
        assert_eq!(
            sanitize_base_url(Some("https://api.openai.com/v1/".to_string()), "default"),
            "https://api.openai.com"
        );
    }

    #[test]
    fn sanitize_base_url_leaves_v1_in_middle_alone() {
        // Only trailing /v1 is stripped; an embedded /v1/ path should survive.
        assert_eq!(
            sanitize_base_url(Some("https://proxy.example/v1/openai".to_string()), "default"),
            "https://proxy.example/v1/openai"
        );
    }

    #[test]
    fn sanitize_base_url_empty_string_input() {
        // An explicit empty string is preserved (not replaced with default).
        assert_eq!(sanitize_base_url(Some(String::new()), "default"), "");
    }

    #[test]
    fn extract_text_from_string_content() {
        assert_eq!(extract_text_from_content(&json!("hello world")), "hello world");
        assert_eq!(extract_text_from_content(&json!("")), "");
    }

    #[test]
    fn extract_text_from_array_concatenates_text_parts() {
        let content = json!([
            {"type": "text", "text": "Hello, "},
            {"type": "text", "text": "world!"}
        ]);
        assert_eq!(extract_text_from_content(&content), "Hello, world!");
    }

    #[test]
    fn extract_text_from_array_skips_non_text_parts() {
        let content = json!([
            {"type": "text", "text": "see "},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,..."}},
            {"type": "text", "text": "this"}
        ]);
        assert_eq!(extract_text_from_content(&content), "see this");
    }

    #[test]
    fn extract_text_from_empty_array_is_empty() {
        assert_eq!(extract_text_from_content(&json!([])), "");
    }

    #[test]
    fn extract_text_from_other_value_kinds_is_empty() {
        assert_eq!(extract_text_from_content(&json!(null)), "");
        assert_eq!(extract_text_from_content(&json!(42)), "");
        // Object form (not string, not array) returns empty.
        assert_eq!(extract_text_from_content(&json!({"type": "text", "text": "no"})), "");
    }

    #[test]
    fn extract_text_handles_part_with_missing_text_field() {
        // type:text but no text key — should contribute nothing, not panic.
        let content = json!([
            {"type": "text"},
            {"type": "text", "text": "ok"}
        ]);
        assert_eq!(extract_text_from_content(&content), "ok");
    }

    // --- ReasoningRouter -----------------------------------------------------

    fn drain(chunks: Vec<(&str, &str)>) -> (String, String) {
        // Each item is (kind, chunk) where kind is "reasoning" or "content",
        // fed in order to mimic the delta sequence of a stream.
        let seen = std::sync::Mutex::new(Vec::<String>::new());
        let emit = |c: StreamContent| {
            let tag = match c {
                StreamContent::Text(s) => format!("T:{}", s),
                StreamContent::Reasoning(s) => format!("R:{}", s),
            };
            seen.lock().unwrap().push(tag);
        };
        let mut router = ReasoningRouter::new();
        for (kind, chunk) in chunks {
            match kind {
                "reasoning" => router.push_reasoning(chunk, &emit),
                "content" => router.push_content(chunk, &emit),
                other => panic!("bad kind {other}"),
            }
        }
        router.finish(&emit);
        // Accumulators and the emitted stream must agree.
        let emitted_text: String = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.strip_prefix("T:").map(str::to_string))
            .collect();
        let emitted_reasoning: String = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.strip_prefix("R:").map(str::to_string))
            .collect();
        assert_eq!(emitted_text, router.text, "emitted text vs accumulator");
        assert_eq!(
            emitted_reasoning, router.reasoning,
            "emitted reasoning vs accumulator"
        );
        (router.text, router.reasoning)
    }

    // Baseline: no dedicated reasoning field, so inline tags are split.
    #[test]
    fn router_splits_inline_think_tags_when_no_reasoning_field() {
        let (t, r) = drain(vec![
            ("content", "<think>pondering"),
            ("content", "</think>the answer"),
        ]);
        assert_eq!(t, "the answer");
        assert_eq!(r, "pondering");
    }

    // The regression this exists for: vLLM-style servers put the think body in
    // `reasoning_content` but can leak a bare opening `<think>` into content.
    // The splitter must already be retired, or it latches and eats the answer.
    #[test]
    fn router_keeps_answer_when_reasoning_field_precedes_orphan_open_tag() {
        let (t, r) = drain(vec![
            ("reasoning", "pondering deeply"),
            ("content", "<think>"),
            ("content", "the answer"),
        ]);
        assert_eq!(t, "the answer", "answer must reach the text channel");
        assert_eq!(r, "pondering deeply");
    }

    // Same, but the reasoning field and the stray tag ride in one delta. The
    // stream loop feeds reasoning first precisely so this ordering holds.
    #[test]
    fn router_retires_splitter_before_content_of_the_same_delta() {
        let (t, r) = drain(vec![
            ("reasoning", "think think"),
            ("content", "<think>answer text"),
        ]);
        assert_eq!(t, "answer text");
        assert_eq!(r, "think think");
    }

    // A reasoning field arriving after the splitter already buffered content
    // must not lose that content.
    #[test]
    fn router_flushes_buffered_content_when_retiring_splitter() {
        let (t, r) = drain(vec![
            ("content", "hello <thi"),
            ("reasoning", "late reasoning"),
            ("content", " world"),
        ]);
        assert_eq!(t, "hello <thi world");
        assert_eq!(r, "late reasoning");
    }

    // An empty reasoning field is not evidence that the server splits reasoning
    // itself, so it must leave the inline splitter in place.
    #[test]
    fn router_ignores_empty_reasoning_chunks() {
        let (t, r) = drain(vec![
            ("reasoning", ""),
            ("content", "<think>pondering</think>the answer"),
        ]);
        assert_eq!(t, "the answer");
        assert_eq!(r, "pondering");
    }

    #[test]
    fn router_passes_plain_content_through() {
        let (t, r) = drain(vec![("content", "just an answer")]);
        assert_eq!(t, "just an answer");
        assert_eq!(r, "");
    }

    #[test]
    fn extract_text_from_array_accepts_unknown_part_type_with_text_field() {
        let content = json!([
            {"type": "output_text", "text": "multimodal "},
            {"type": "text", "text": "answer"}
        ]);
        assert_eq!(extract_text_from_content(&content), "multimodal answer");
    }
}
