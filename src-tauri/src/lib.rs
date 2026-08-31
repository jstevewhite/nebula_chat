use crate::mcp::config::Settings;
use crate::mcp::manager::McpManager;
use std::sync::Arc;
use tauri::Manager;
use tokio::sync::Mutex;

use std::collections::HashMap;
use crate::commands::skills::build_claude_import_config;

pub mod llm;
pub use llm::capabilities;
pub mod mcp;
pub mod memory;
pub mod security;
pub mod skills;
pub mod tasks;

pub mod commands;

#[derive(Clone)]
pub struct AppState {
    pub(crate) mcp_manager: Arc<McpManager>,
    pub(crate) librarian: Arc<Mutex<crate::memory::librarian::Librarian>>,
    pub(crate) skills: Arc<crate::skills::SkillStore>,
    /// memory3 Phase 1: botmem-style doc store. None when docs are disabled or
    /// initialization failed (the rest of the app should keep working).
    pub(crate) doc_store: Arc<Mutex<Option<Arc<crate::memory::docs::DocStore>>>>,
    pub(crate) active_task: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    // For context inspection: maps request_id -> oneshot sender for approval
    pub(crate) context_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
}

/// Instantiate the configured embedding provider. Returns `None` when the
/// selected provider is unavailable in this build (e.g. `fastembed` chosen but
/// the `local-embeddings` feature is off) or fails to initialise — recall then
/// falls back to BM25-only.
async fn init_embedder(
    settings: &Settings,
) -> Option<Arc<dyn crate::memory::docs::embedding::EmbeddingProvider>> {
    match settings.memory_embedding_provider.as_str() {
        "remote" => {
            let provider_id = match settings.memory_remote_embedding_provider_id.as_deref() {
                Some(id) if !id.is_empty() => id,
                _ => {
                    tracing::warn!(
                        "memory_embedding_provider=remote but no memory_remote_embedding_provider_id configured"
                    );
                    return None;
                }
            };
            let config = match settings.providers.get(provider_id) {
                Some(c) => c.clone(),
                None => {
                    tracing::warn!(
                        "memory_remote_embedding_provider_id '{provider_id}' is not in providers"
                    );
                    return None;
                }
            };
            match crate::memory::docs::embedding::RemoteEmbeddingProvider::try_new(
                provider_id.to_string(),
                settings.memory_remote_embedding_model.clone(),
                &config,
            )
            .await
            {
                Ok(p) => Some(
                    Arc::new(p)
                        as Arc<dyn crate::memory::docs::embedding::EmbeddingProvider>,
                ),
                Err(e) => {
                    tracing::warn!(
                        "Remote embedding init failed; docs recall will be BM25-only: {e}"
                    );
                    None
                }
            }
        }
        // "fastembed" or anything unknown falls through to the local provider.
        _ => {
            #[cfg(feature = "local-embeddings")]
            {
                match crate::memory::docs::embedding::FastembedProvider::try_default().await {
                    Ok(p) => return Some(Arc::new(p) as Arc<dyn crate::memory::docs::embedding::EmbeddingProvider>),
                    Err(e) => {
                        tracing::warn!("Fastembed init failed; docs recall will be BM25-only: {e}");
                    }
                }
            }
            None
        }
    }
}

// ---------- memory3 Phase 1: docs subsystem dispatch + UI commands ----------

// ---------- Skills commands ----------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Set environment variables for Linux compatibility
    // Fixes IBus input issues and NVIDIA rendering problems
    #[cfg(target_os = "linux")]
    {
        std::env::set_var("IBUS_ENABLE_SYNC_MODE", "1");
        // Commented out to prevent WebKitGTK input focus deadlocks/hangs on modern Linux systems.
        // std::env::set_var("GTK_IM_MODULE", "xim");
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");

        // Force software rendering when GPU acceleration isn't available
        // (e.g. xrdp sessions where EGL/DRI2 authentication fails — visible as
        // `libEGL warning: DRI2: failed to authenticate` on startup). Without
        // these, WebKit falls into a half-broken compositor state that hangs
        // the renderer when a freshly-mounted input gets focus.
        if std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
        }
        if std::env::var_os("WEBKIT_FORCE_GL_FALLBACK").is_none() {
            std::env::set_var("WEBKIT_FORCE_GL_FALLBACK", "1");
        }

        // Disable touch emulation to allow proper mouse/pointer events.
        // This fixes right-click and text selection on Linux.
        std::env::set_var("GDK_CORE_DEVICE_EVENTS", "1");
        // NOTE: WEBKIT_DISABLE_COMPOSITING_MODE=1 was previously set here, but it
        // turns off WebKit's accelerated compositor and causes the renderer to
        // hang when a freshly-mounted input gets focus (e.g. the model dropdown
        // search field). Opening the inspector forces compositing back on, which
        // is why the freeze "disappears" while DevTools is open. Leave it unset.
    }

    let mcp_manager = Arc::new(McpManager::new());

    tauri::Builder::default()
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let mcp_manager = mcp_manager.clone();

            // Initialize AppState with real dependencies
            tauri::async_runtime::block_on(async move {
                let config_dir = app_handle.path().app_config_dir().unwrap();
                std::fs::create_dir_all(&config_dir).unwrap();

                // 0. Materialise built-in system prompts. Binary is source
                //    of truth (same policy as skills::builtins) — edits to
                //    built-in prompts are overwritten on each launch.
                {
                    let settings_path = config_dir.join("settings.json");
                    let mut settings = Settings::load_migrated(&settings_path);
                    if settings.materialize_builtin_prompts() {
                        if let Err(e) = settings.save(&settings_path) {
                            tracing::warn!(
                                "failed to save built-in system prompts: {e}"
                            );
                        }
                    }
                }

                // 1. Librarian
                let librarian = crate::memory::librarian::Librarian::new(&config_dir).unwrap();
                let librarian_arc = Arc::new(Mutex::new(librarian));

                // 2. DocStore (memory3 Phase 1).
                let doc_store_slot: Arc<Mutex<Option<Arc<crate::memory::docs::DocStore>>>> =
                    Arc::new(Mutex::new(None));

                // 3. SkillStore — materialises built-ins on first run, then
                //    scans the skills dir into memory. Synchronous + cheap.
                let skills_dir = config_dir.join("skills");
                let skills_store = crate::skills::SkillStore::new(skills_dir)
                    .await
                    .expect("SkillStore init failed");

                // Arm the FS watcher so external edits (vim, git pull) live-
                // update without a manual reload. After each watcher-driven
                // reload we emit `skills-updated` so SettingsPage refreshes.
                {
                    let app_for_event = app_handle.clone();
                    if let Err(e) = skills_store.start_watcher(move || {
                        use tauri::Emitter;
                        let _ = app_for_event.emit("skills-updated", ());
                    }) {
                        tracing::warn!("skills watcher failed to start: {e}");
                    }
                }

                // Apply the Claude-skills import config from settings (if the
                // toggle is on). Must run AFTER start_watcher so the reload
                // callback is registered for the ~/.claude/skills watcher.
                {
                    let settings_path = config_dir.join("settings.json");
                    let settings = Settings::load_migrated(&settings_path);
                    if let Some(cfg) = build_claude_import_config(&app_handle, &settings) {
                        if let Err(e) = skills_store.set_claude_import(cfg).await {
                            tracing::warn!("claude skills import failed at startup: {e}");
                        }
                    }
                }

                // 4. AppState
                let state = AppState {
                    mcp_manager: mcp_manager.clone(),
                    librarian: librarian_arc.clone(),
                    doc_store: doc_store_slot.clone(),
                    skills: skills_store,
                    active_task: Arc::new(Mutex::new(None)),
                    context_approvals: Arc::new(Mutex::new(HashMap::new())),
                };
                app_handle.manage(state);

                // 4. Initialise DocStore in the background so app start is fast
                //    even on the first run that downloads the embedding model.
                {
                    let librarian_for_docs = librarian_arc.clone();
                    let config_dir = config_dir.clone();
                    let app_handle_for_docs = app_handle.clone();
                    let doc_store_slot = doc_store_slot.clone();
                    tauri::async_runtime::spawn(async move {
                        let docs_dir = config_dir.join("memory").join("docs");
                        let docs_index_dir = config_dir.join("memory").join("docs_index");
                        let settings_path_for_embed = config_dir.join("settings.json");
                        let settings_for_embed =
                            Settings::load_migrated(&settings_path_for_embed);
                        let embedder = init_embedder(&settings_for_embed).await;
                        match crate::memory::docs::DocStore::new(
                            docs_dir,
                            librarian_for_docs,
                            docs_index_dir,
                            embedder,
                        )
                        .await
                        {
                            Ok(store) => {
                                // Forward DocStore progress events to the
                                // frontend so the user sees re-embed activity.
                                let app_for_progress = app_handle_for_docs.clone();
                                store.set_progress_sink(Arc::new(move |phase, current, total| {
                                    use tauri::Emitter;
                                    let _ = app_for_progress.emit(
                                        "memory:reembed-progress",
                                        serde_json::json!({
                                            "phase": phase,
                                            "current": current,
                                            "total": total,
                                        }),
                                    );
                                }));
                                // Materialise built-in nebula docs before
                                // reconcile so they flow through normal
                                // ingest (SQLite + Tantivy + embeddings).
                                match store.materialize_builtins() {
                                    Ok(n) if n > 0 => tracing::info!(
                                        "DocStore: materialised {} built-in doc(s)",
                                        n
                                    ),
                                    Ok(_) => {}
                                    Err(e) => tracing::warn!(
                                        "DocStore: materialise built-ins failed: {e}"
                                    ),
                                }
                                match store.startup_reconcile().await {
                                    Ok(summary) => tracing::info!(
                                        "DocStore reconcile: scanned={} ingested={} updated={} deleted={}",
                                        summary.scanned,
                                        summary.ingested,
                                        summary.updated,
                                        summary.deleted,
                                    ),
                                    Err(e) => tracing::warn!("DocStore reconcile failed: {e}"),
                                }
                                if let Err(e) = store.start_watcher() {
                                    tracing::warn!("DocStore watcher failed to start: {e}");
                                }
                                {
                                    let mut slot = doc_store_slot.lock().await;
                                    *slot = Some(store);
                                }
                                use tauri::Emitter;
                                let _ = app_handle_for_docs.emit("docs-ready", ());
                            }
                            Err(e) => {
                                tracing::error!("DocStore init failed: {e}");
                            }
                        }
                    });
                }

                // 3. Initialize Context & MCP
                let settings_path = config_dir.join("settings.json");
                let settings = Settings::load_migrated(&settings_path);

                // Start MCP Servers (background)
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = mcp_manager.initialize(settings).await {
                        eprintln!("Failed to initialize MCP servers: {}", e);
                    }
                    // Emit event to notify UI that tools (and servers) are ready
                    use tauri::Emitter;
                    if let Err(e) = app_handle.emit("tools-updated", ()) {
                        eprintln!("Failed to emit tools-updated: {}", e);
                    }
                });
            });

            // Note: MCP server cleanup happens automatically on process exit via Drop
            // The SSE transport's stop() method is called by McpManager::shutdown()
            // which is available but not currently hooked into window close events

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // app
            commands::app::fetch_proxied_image,
            commands::app::get_storage_paths,
            // chat
            commands::chat::stop_generation,
            commands::chat::respond_to_context_inspection,
            commands::chat::generate_title,
            commands::chat::send_message,
            commands::chat::count_conversation_tokens,
            // conversations
            commands::conversations::list_conversations,
            commands::conversations::create_conversation,
            commands::conversations::delete_conversation,
            commands::conversations::rename_conversation,
            commands::conversations::update_conversation_icon,
            commands::conversations::delete_message,
            commands::conversations::delete_messages,
            commands::conversations::get_chat_history,
            // mcp_servers
            commands::mcp_servers::add_mcp_server,
            commands::mcp_servers::edit_mcp_server,
            commands::mcp_servers::delete_mcp_server,
            commands::mcp_servers::restart_mcp_server,
            commands::mcp_servers::get_mcp_servers,
            commands::mcp_servers::get_active_mcp_servers,
            // memory
            commands::memory::rebuild_memory_index,
            commands::memory::search_messages,
            commands::memory::list_user_facts,
            commands::memory::list_fact_entities,
            commands::memory::update_fact,
            commands::memory::delete_fact,
            commands::memory::list_facts_for_entity,
            commands::memory::list_memory_docs,
            commands::memory::fetch_memory_doc,
            commands::memory::recall_memory_docs,
            commands::memory::extract_facts_from_text,
            commands::memory::extract_facts_for_message,
            commands::memory::extract_session_end,
            // settings
            commands::settings::get_settings,
            commands::settings::save_settings,
            commands::settings::get_theme,
            commands::settings::set_theme,
            commands::settings::fetch_models,
            commands::settings::set_default_model,
            commands::settings::get_system_prompts,
            commands::settings::save_system_prompt,
            commands::settings::delete_system_prompt,
            commands::settings::set_active_system_prompt,
            // skills
            commands::skills::list_skills,
            commands::skills::get_skill,
            commands::skills::create_skill,
            commands::skills::update_skill,
            commands::skills::delete_skill,
            commands::skills::reload_skills,
            commands::skills::list_claude_skills,
            // tasks
            commands::tasks::get_conversation_tasks,
            // tools
            commands::tools::execute_tool,
            commands::tools::get_tool_execution,
            commands::tools::get_conversation_tool_executions,
            commands::tools::get_tools,
            commands::tools::toggle_tool,
            commands::tools::toggle_tool_list,
            commands::tools::get_tool_policies,
            commands::tools::toggle_mcp_server_auto_approve,
            commands::tools::toggle_tool_auto_approve,
            // transfer
            commands::transfer::export_conversation,
            commands::transfer::import_conversation,
            commands::transfer::cleanup_invalid_tool_messages,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
