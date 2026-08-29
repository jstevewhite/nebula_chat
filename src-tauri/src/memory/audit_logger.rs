use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// One recorded tool execution, as surfaced to the Trajectory view. Mirrors the
/// `tool_executions` row so the UI can show the exact call shape, the full
/// result, and the status without a second round trip per row.
#[derive(Debug, Clone, Serialize)]
pub struct ToolExecutionRecord {
    pub id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub server_name: String,
    pub args_json: String,
    pub result_preview: String,
    pub result_full_json: String,
    pub status: String,
    pub created_at: String,
}

pub struct AuditLogger {
    conn: Arc<Mutex<Connection>>,
}

impl AuditLogger {
    pub fn new(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn log_execution(
        &self,
        conversation_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        server_name: &str,
        args_json: &str,
        result_preview: &str,
        result_full_json: &str,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let id = uuid::Uuid::new_v4().to_string();

        conn.execute(
            "INSERT INTO tool_executions (
                id, conversation_id, tool_call_id, tool_name, server_name, args_json, 
                result_preview, result_full_json, status, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, datetime('now'))",
            params![
                id,
                conversation_id,
                tool_call_id,
                tool_name,
                server_name,
                args_json,
                result_preview,
                result_full_json,
                status
            ],
        )?;
        Ok(())
    }
    /// All executions recorded for a conversation, oldest first. Ordering falls
    /// back to rowid because `created_at` has only second granularity, so calls
    /// issued in the same second would otherwise sort arbitrarily.
    pub fn list_executions_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ToolExecutionRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool_call_id, tool_name, server_name, args_json,
                    result_preview, result_full_json, status, created_at
             FROM tool_executions
             WHERE conversation_id = ?1
             ORDER BY created_at ASC, rowid ASC",
        )?;

        let rows = stmt.query_map(params![conversation_id], |row| {
            Ok(ToolExecutionRecord {
                id: row.get(0)?,
                tool_call_id: row.get(1)?,
                tool_name: row.get(2)?,
                server_name: row.get(3)?,
                args_json: row.get(4)?,
                result_preview: row.get(5)?,
                result_full_json: row.get(6)?,
                status: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_execution_by_tool_call_id(&self, tool_call_id: &str) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT result_full_json FROM tool_executions 
             WHERE tool_call_id = ?1",
        )?;

        let result: String = stmt.query_row(params![tool_call_id], |row| row.get(0))?;

        Ok(result)
    }
}
