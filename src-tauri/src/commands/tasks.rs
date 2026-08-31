//! Per-conversation task checklists.

use crate::AppState;
use tauri::State;
use anyhow::Result;

#[tauri::command]
pub async fn get_conversation_tasks(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<Vec<crate::memory::sqlite_manager::PersistedTask>, String> {
    let lib = state.librarian.lock().await;
    lib.get_tasks(&conversation_id).map_err(|e| e.to_string())
}
