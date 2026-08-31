//! Settings, theme, model discovery, and system-prompt management.

use crate::AppState;
use crate::mcp::config::ModelConfig;
use crate::mcp::config::ProviderType;
use crate::mcp::config::Settings;
use tauri::State;
use crate::commands::skills::build_claude_import_config;
use anyhow::Result;
use tauri::Manager;

#[tauri::command]
pub async fn get_settings(app: tauri::AppHandle) -> Result<Settings, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    Ok(Settings::load_migrated(&settings_path))
}

#[tauri::command]
pub async fn save_settings(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    settings.save(&settings_path).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    app.emit("settings-updated", ()).map_err(|e| e.to_string())?;

    // Reflect any change to the Claude-skills import toggle/overrides, then
    // refresh the skills UI. set_claude_import is a no-op when unchanged.
    if let Some(cfg) = build_claude_import_config(&app, &settings) {
        state
            .skills
            .set_claude_import(cfg)
            .await
            .map_err(|e| e.to_string())?;
        app.emit("skills-updated", ()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_theme(app: tauri::AppHandle) -> Result<String, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);
    Ok(settings.theme)
}

#[tauri::command]
pub async fn set_theme(app: tauri::AppHandle, theme: String) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);
    settings.theme = theme;
    settings.save(&settings_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn fetch_models(
    provider_type: ProviderType,
    base_url: Option<String>,
    api_key: Option<String>,
) -> Result<Vec<ModelConfig>, String> {
    let client = reqwest::Client::new();
    let mut models = Vec::new();

    match provider_type {
        ProviderType::OpenAI | ProviderType::OpenAICompatible => {
            // For OpenAI, always use the official base URL; ignore any provided base_url.
            // For OpenAICompatible, use provided base_url if present (caller should supply it).
            let mut base = match provider_type {
                ProviderType::OpenAI => "https://api.openai.com".to_string(),
                _ => base_url.unwrap_or_else(|| "https://api.openai.com".to_string()),
            };
            // Sanitize: remove trailing slashes and a trailing /v1 if present
            while base.ends_with('/') {
                base.pop();
            }
            if base.ends_with("/v1") {
                base.truncate(base.len() - 3);
            }

            let url = format!("{}/v1/models", base);
            let key = api_key.unwrap_or_default();

            let resp = client
                .get(&url)
                .header("Authorization", format!("Bearer {}", key))
                .send()
                .await
                .map_err(|e| e.to_string())?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(format!("Failed to fetch models: {} — {}", status, body));
            }

            let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
            if let Some(arr) = json["data"].as_array() {
                for m in arr {
                    if let Some(id) = m["id"].as_str() {
                        // Check if this is OpenRouter (has rich metadata) or standard OpenAI
                        let is_openrouter = base.contains("openrouter");
                        
                        let (context_window, prompt_cost, completion_cost, parameters, description, 
                             supports_reasoning_effort, supports_thinking_mode, supports_extended_thinking) = if is_openrouter {
                            // Extract OpenRouter metadata
                            let ctx_window = m["context_length"].as_u64().map(|v| v as usize);
                            let prompt_cost = m["pricing"]["prompt"].as_str().map(|s| s.to_string());
                            let completion_cost = m["pricing"]["completion"].as_str().map(|s| s.to_string());
                            let parameters = m["architecture"]["parameters"].as_u64();
                            let description = m["description"].as_str().map(|s| s.to_string());
                            
                            // Detect reasoning capabilities from supported_parameters
                            let supported_params = m["supported_parameters"].as_array();
                            let reasoning_effort = supported_params.map(|arr| {
                                arr.iter().any(|p| p.as_str() == Some("reasoning_effort"))
                            });
                            let thinking = supported_params.map(|arr| {
                                arr.iter().any(|p| {
                                    let s = p.as_str();
                                    s == Some("reasoning") || s == Some("thinking") || s == Some("include_reasoning")
                                })
                            });
                            
                            // Check architecture.instruct_type for model family hints
                            let instruct_type = m["architecture"]["instruct_type"].as_str();
                            let extended_thinking = instruct_type.map(|t| {
                                t.contains("claude") || id.contains("claude-4") || id.contains("claude-opus-4") || id.contains("claude-sonnet-4")
                            }).or(Some(false));
                            
                            (ctx_window, prompt_cost, completion_cost, parameters, description, 
                             reasoning_effort, thinking, extended_thinking)
                        } else {
                            // Fallback to capabilities lookup and pattern detection
                            let ctx = crate::llm::capabilities::get_model_context_window(id);
                            let reasoning_effort = crate::llm::capabilities::supports_reasoning_effort(id);
                            let thinking = crate::llm::capabilities::supports_thinking_mode(id);
                            let extended_thinking = crate::llm::capabilities::supports_extended_thinking(id);
                            (ctx, None, None, None, None, Some(reasoning_effort), Some(thinking), Some(extended_thinking))
                        };
                        
                        models.push(ModelConfig {
                            id: id.to_string(),
                            name: m["name"].as_str().unwrap_or(id).to_string(),
                            visible: true,
                            context_window,
                            max_tokens: None,
                            prompt_cost,
                            completion_cost,
                            parameters,
                            description,
                            supports_reasoning_effort,
                            supports_thinking_mode,
                            supports_extended_thinking,
                        });
                    }
                }
            }
        }
        ProviderType::Anthropic => {
            // Allow custom Anthropic-compatible endpoints. Strip trailing slashes and
            // a trailing `/v1` (we append `/v1/models` ourselves), mirroring the OpenAI
            // sanitizer so users can paste either form.
            let mut base = base_url
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://api.anthropic.com".to_string());
            while base.ends_with('/') {
                base.pop();
            }
            if base.ends_with("/v1") {
                base.truncate(base.len() - 3);
            }
            let url = format!("{}/v1/models", base);
            let key = api_key.unwrap_or_default();

            let resp = client
                .get(&url)
                .header("x-api-key", &key)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .send()
                .await
                .map_err(|e| e.to_string())?;

            if resp.status().is_success() {
                let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(arr) = json["data"].as_array() {
                    for m in arr {
                        if let Some(id) = m["id"].as_str() {
                            let name = m["display_name"].as_str().unwrap_or(id).to_string();
                            models.push(ModelConfig {
                                id: id.to_string(),
                                name,
                                visible: true,
                                context_window: crate::llm::capabilities::get_model_context_window(
                                    &id,
                                ),
                                max_tokens: None,
                                prompt_cost: None,
                                completion_cost: None,
                                parameters: None,
                                description: None,
                                supports_reasoning_effort: Some(crate::llm::capabilities::supports_reasoning_effort(&id)),
                                supports_thinking_mode: Some(crate::llm::capabilities::supports_thinking_mode(&id)),
                                supports_extended_thinking: Some(crate::llm::capabilities::supports_extended_thinking(&id)),
                            });
                        }
                    }
                }
            } else {
                // Fallback if fetch fails (e.g. key invalid or network issue), but updated with latest models
                // This ensures the dropdown isn't empty even if the API call fails.
                let fallback_models = vec![
                    "claude-3-5-sonnet-20241022",
                    "claude-3-5-sonnet-20240620",
                    "claude-3-5-haiku-20241022",
                    "claude-3-opus-20240229",
                    "claude-3-sonnet-20240229",
                    "claude-3-haiku-20240307",
                    "gpt-4o",
                    "gpt-4o-mini",
                    "o1-preview",
                    "o1-mini",
                    "gemini-1.5-pro",
                    "gemini-1.5-flash",
                ];
                for id in fallback_models {
                    models.push(ModelConfig {
                        id: id.to_string(),
                        name: id.to_string(),
                        visible: true,
                        context_window: crate::llm::capabilities::get_model_context_window(id),
                        max_tokens: None,
                        prompt_cost: None,
                        completion_cost: None,
                        parameters: None,
                        description: None,
                        supports_reasoning_effort: Some(crate::llm::capabilities::supports_reasoning_effort(id)),
                        supports_thinking_mode: Some(crate::llm::capabilities::supports_thinking_mode(id)),
                        supports_extended_thinking: Some(crate::llm::capabilities::supports_extended_thinking(id)),
                    });
                }
            }
        }
        ProviderType::Ollama => {
            let url = format!(
                "{}/api/tags",
                base_url
                    .unwrap_or_else(|| "http://localhost:11434".to_string())
                    .trim_end_matches('/')
            );
            let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;

            if !resp.status().is_success() {
                return Err(format!("Failed to fetch models: {}", resp.status()));
            }

            let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
            if let Some(arr) = json["models"].as_array() {
                for m in arr {
                    if let Some(name) = m["name"].as_str() {
                        models.push(ModelConfig {
                            id: name.to_string(),
                            name: name.to_string(),
                            visible: true,
                            context_window: crate::llm::capabilities::get_model_context_window(
                                name,
                            ),
                            max_tokens: None,
                            prompt_cost: None,
                            completion_cost: None,
                            parameters: None,
                            description: None,
                            supports_reasoning_effort: Some(crate::llm::capabilities::supports_reasoning_effort(name)),
                            supports_thinking_mode: Some(crate::llm::capabilities::supports_thinking_mode(name)),
                            supports_extended_thinking: Some(crate::llm::capabilities::supports_extended_thinking(name)),
                        });
                    }
                }
            }
        }
    }

    Ok(models)
}

#[tauri::command]
pub async fn set_default_model(app: tauri::AppHandle, model_target: String) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    settings.default_model = Some(model_target);
    settings.save(&settings_path).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    app.emit("settings-updated", ())
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn get_system_prompts(
    app: tauri::AppHandle,
) -> Result<Vec<crate::mcp::config::SystemPrompt>, String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let settings = Settings::load_migrated(&settings_path);
    Ok(settings.system_prompts)
}

#[tauri::command]
pub async fn save_system_prompt(
    app: tauri::AppHandle,
    id: Option<String>,
    name: String,
    content: String,
) -> Result<(), String> {
    tracing::info!("save_system_prompt called: id={:?}, name={}", id, name);
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    let new_id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Refuse to overwrite built-ins via this command — they'd be
    // regenerated from the binary on next launch anyway, so the edit
    // would silently disappear. UI should hide Save for built-ins;
    // this is defense in depth.
    if let Some(existing) = settings.system_prompts.iter().find(|p| p.id == new_id) {
        if existing.built_in {
            return Err(format!(
                "'{}' is a built-in prompt and cannot be edited. Clone it to a new prompt instead.",
                existing.name
            ));
        }
    }

    let new_prompt = crate::mcp::config::SystemPrompt {
        id: new_id.clone(),
        name: name.clone(),
        content: content.clone(),
        built_in: false,
    };

    if let Some(idx) = settings.system_prompts.iter().position(|p| p.id == new_id) {
        tracing::info!("Updating existing prompt at index {}", idx);
        settings.system_prompts[idx] = new_prompt;
    } else {
        tracing::info!("Adding new prompt with id {}", new_id);
        settings.system_prompts.push(new_prompt);
    }

    tracing::info!("Total prompts: {}", settings.system_prompts.len());
    let result = settings.save(&settings_path).map_err(|e| e.to_string());
    if result.is_ok() {
        tracing::info!("Successfully saved settings to {:?}", settings_path);
    } else {
        tracing::error!("Failed to save settings: {:?}", result);
    }
    result
}

#[tauri::command]
pub async fn delete_system_prompt(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    // Refuse to delete built-ins — they'd be regenerated from the binary
    // on next launch anyway. UI should hide the delete button for built-
    // ins; this is defense in depth.
    if let Some(existing) = settings.system_prompts.iter().find(|p| p.id == id) {
        if existing.built_in {
            return Err(format!(
                "'{}' is a built-in prompt and cannot be deleted.",
                existing.name
            ));
        }
    }

    settings.system_prompts.retain(|p| p.id != id);
    if settings.active_system_prompt_id.as_deref() == Some(&id) {
        settings.active_system_prompt_id = None;
    }

    settings.save(&settings_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_active_system_prompt(app: tauri::AppHandle, id: Option<String>) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    let settings_path = config_dir.join("settings.json");
    let mut settings = Settings::load_migrated(&settings_path);

    settings.active_system_prompt_id = id;

    settings.save(&settings_path).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    app.emit("settings-updated", ())
        .map_err(|e| e.to_string())?;
    Ok(())
}
