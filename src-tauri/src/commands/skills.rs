//! Skill CRUD and Claude-skill import.

use crate::AppState;
use crate::mcp::config::Settings;
use tauri::State;
use anyhow::Result;
use tauri::Manager;

#[tauri::command]
pub async fn list_skills(
    state: State<'_, AppState>,
) -> Result<Vec<crate::skills::SkillSummary>, String> {
    Ok(state.skills.list().await)
}

#[tauri::command]
pub async fn get_skill(
    state: State<'_, AppState>,
    slug: String,
) -> Result<Option<crate::skills::Skill>, String> {
    Ok(state.skills.get(&slug).await)
}

#[tauri::command]
pub async fn create_skill(
    state: State<'_, AppState>,
    slug: String,
    name: String,
    description: String,
    body: String,
) -> Result<(), String> {
    state
        .skills
        .create(&slug, &name, &description, &body)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_skill(
    state: State<'_, AppState>,
    slug: String,
    name: String,
    description: String,
    body: String,
) -> Result<(), String> {
    state
        .skills
        .update(&slug, &name, &description, &body)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_skill(state: State<'_, AppState>, slug: String) -> Result<(), String> {
    state.skills.delete(&slug).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reload_skills(state: State<'_, AppState>) -> Result<(), String> {
    state.skills.reload().await.map_err(|e| e.to_string())
}

/// Resolve `~/.claude/skills` and fold the relevant settings into a
/// `ClaudeImportConfig`. Returns `None` only if the home dir can't be resolved.
pub fn build_claude_import_config(
    app: &tauri::AppHandle,
    settings: &Settings,
) -> Option<crate::skills::ClaudeImportConfig> {
    let home = app.path().home_dir().ok()?;
    Some(crate::skills::ClaudeImportConfig {
        enabled: settings.import_claude_skills,
        dir: home.join(".claude").join("skills"),
        overrides: settings.claude_skill_overrides.clone(),
    })
}

#[tauri::command]
pub async fn list_claude_skills(
    state: State<'_, AppState>,
) -> Result<Vec<crate::skills::ClaudeSkillEntry>, String> {
    Ok(state.skills.list_claude_skills().await)
}
