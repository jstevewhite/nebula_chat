# Trajectory — Request/Failure Inspection (Beta Spec)

Status: proposed
Target: replace the blocking "Context Inspection" modal with a durable, browsable trajectory view.

## The problem

Nebula's current Context Inspection (`context_inspection_enabled`) is a **blocking interceptor**: when the toggle is on, `src-tauri/src/lib.rs` (~line 985) emits `context-inspection-request` and parks the request on a oneshot channel until the user approves or rejects. The modal (`src/components/ChatInterface.tsx` ~line 2081) shows provider/model, message count, tool count, and the message list.

Two structural problems:

1. **The data is discarded.** On approve, the frontend calls `setContextInspectionData(null)` and the assembled payload is gone. The only escape hatch is a manual Save-to-JSON.
2. **It fires before the request, so it can never show cost, timing, or outcome** — which are the questions you usually have.

The fix is to stop intercepting and start recording. Log every assembled request durably, then render a read-only ledger over it. Inspection becomes a view, not a gate.

## Why this matters in Nebula specifically

`messages` holds the *logical conversation*. It is not what goes on the wire. Four things mutate the payload between the message list and the provider call:

- `src-tauri/src/memory/docs/inject.rs` — doc/memory injection
- `src-tauri/src/llm/compactor.rs` — compaction
- skills (`src-tauri/src/skills/`)
- MCP tool schemas (`src-tauri/src/llm/tool_shaping.rs`, `src-tauri/src/mcp/`)

The gap between `messages` and the actual request is exactly what the eyeball toggle was trying to show, and there is currently no durable record of it. When a request unexpectedly costs 40k tokens, nothing on disk explains why.

## What already exists (do not rebuild)

- SQLite lives in `src-tauri/src/memory/sqlite_manager.rs`. Tables: `conversations`, `messages`, `tool_executions`, `attachments`, plus memory/docs tables.
- **`tool_executions` already stores** `tool_call_id`, `tool_name`, `server_name`, `args_json`, `result_preview`, `result_full_json`, `status`, `created_at`. That is over half the failure-triage record.
- The assembly site already has everything needed in scope: `pruned_messages`, `tools`, `provider_id`, `model`, `context_limit`.

## Data model

### New table: `llm_requests`

One row per provider call.

```sql
CREATE TABLE IF NOT EXISTS llm_requests (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    assistant_message_id TEXT,          -- set on completion; links to messages.id
    turn_index INTEGER NOT NULL,        -- user message ordinal within the conversation
    step_index INTEGER NOT NULL,        -- provider call ordinal within the turn
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    payload_json TEXT NOT NULL,         -- VERBATIM assembled messages, post-prune
    tool_schemas_json TEXT NOT NULL,    -- tool definitions AS SENT
    context_limit INTEGER,
    started_at TEXT NOT NULL,
    first_token_at TEXT,                -- TTFT; null for non-streaming
    completed_at TEXT,
    status TEXT NOT NULL,               -- 'pending' | 'completed' | 'error' | 'cancelled'
    error_text TEXT,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    FOREIGN KEY(conversation_id) REFERENCES conversations(id)
);
CREATE INDEX IF NOT EXISTS idx_llm_requests_conversation ON llm_requests(conversation_id, started_at);
```

### New table: `llm_request_blocks`

Per-block provenance — **the highest-value part of this spec.** One row per block in the assembled payload.

```sql
CREATE TABLE IF NOT EXISTS llm_request_blocks (
    id TEXT PRIMARY KEY,
    request_id TEXT NOT NULL,
    block_index INTEGER NOT NULL,       -- position in payload_json
    role TEXT NOT NULL,                 -- system | user | assistant | tool
    producer TEXT NOT NULL,             -- 'user' | 'history' | 'memory' | 'docs' | 'skills' | 'compactor' | 'system-prompt' | 'tool-result'
    producer_detail TEXT,               -- doc id, skill name, compaction range, etc.
    char_count INTEGER NOT NULL,
    est_tokens INTEGER,
    FOREIGN KEY(request_id) REFERENCES llm_requests(id)
);
CREATE INDEX IF NOT EXISTS idx_llm_request_blocks_request ON llm_request_blocks(request_id, block_index);
```

`producer` answers "who put this here." With four independent injectors, this is what turns "this request was 40k tokens" into "31k of it was doc chunks."

### Extend `tool_executions`

Add three columns (use `ALTER TABLE ... ADD COLUMN`, tolerate the already-exists error):

- `request_id TEXT` — back-pointer to the `llm_requests` row whose response emitted this call
- `schema_json TEXT` — the tool's description + JSON Schema **as sent to the model**
- `started_at TEXT`, `duration_ms INTEGER`

**Log the schema as-sent, not by reference.** Schemas drift as MCP servers change. A schema looked up from current config after the fact may not be the one the model saw, which makes the most common failure class (model sent arguments the schema rejected) undiagnosable.

## Capture points

**1. Request start** — `src-tauri/src/lib.rs`, immediately after `ContextManager::prune_messages` and *before* the existing context-inspection block. Insert the `llm_requests` row (`status='pending'`) plus its `llm_request_blocks`. Capture unconditionally; this is no longer gated by a setting.

Provenance must be threaded from the injectors. The prune step returns a flat message list, so either tag blocks at injection time (preferred) or have each injector report the ranges it contributed. Do not reverse-engineer provenance by string-matching the assembled payload.

**2. First token** — set `first_token_at` on the first streamed delta.

**3. Completion** — set `completed_at`, `status`, `assistant_message_id`, token counts, and `error_text` on failure. **Failures must be recorded, not just logged.** A failed request is the most valuable row in the table.

**4. Tool execution** — populate the new `tool_executions` columns at the existing write site.

## UI — beta scope

New "Trajectory" tab beside "Chat" in the conversation view. Two panes.

### Left: the ledger

**One line per record**, chronological, grouped by turn:

```
TURN 1
  USER      Please search for the top US and World news…
  CONTEXT   [memory]     3 facts injected                    1.2k
  CONTEXT   [docs]       4 chunks — nebula_hld_0.6.md…      31.4k
  ASSISTANT I'll search for current headlines…
  TOOL      web_search {"queries":["top news"]}  → 12 sources   1.4s
  TOOL      jina_search_deep {"q":"…"}           → error        0.3s
  ASSISTANT Here are the top five stories…
```

Rules:
- Truncate each line to a single scannable row. Detail goes to the inspector.
- **Injected context blocks are their own rows**, not a field buried inside a payload blob. An oversized injection should be visible without opening anything.
- **Errors are first-class rows**, visually distinct.
- Show a size or duration column on the right. Sortable by duration gets you most of the value of a timeline for ~1% of the code.

### Right: the inspector

Selecting a row opens tabs. For a **tool** record all five are required — they map one-to-one onto the four ways a tool call fails:

| Tab | Content | Failure it diagnoses |
|---|---|---|
| Summary | status, hierarchy, back-link to the producing assistant message | what was it trying to do |
| Payload | `args_json`, verbatim, copyable | — |
| Result | `result_full_json` or `error_text` | the service broke |
| Schema | `schema_json` — description + JSON Schema as sent | bad arguments; model misunderstood the tool |
| Timing | started, duration | it hung (fast-reject vs. slow-timeout) |

**Payload and Schema must be reachable side by side or one click apart.** Model-sent-what-the-schema-rejected is the most common tool failure and almost nothing shows both.

For a **request** record: the assembled payload, the block/provenance table with sizes, tool count, timing (incl. TTFT), and token usage.

Record the provenance of measurements too — if duration comes from stored timestamps rather than a live stopwatch, say so. It's what lets timing survive a reload.

## Out of scope for beta

Explicitly **do not** build:

- The timeline/overview strip. It's a scrubber for 500-row sessions, not analysis. A sortable duration column covers the same question.
- Virtualization and paging. Add when a real conversation makes the ledger slow, not before.
- Zoom, pan, interval selection.
- Deep links / anchors into records.
- Export (the data is in SQLite; ship a query later if wanted).

## Disposition of the existing feature

Keep `context_inspection_enabled` and the approve/reject flow. It's a usable pre-send gate for a different purpose. It is no longer the inspection story and should not be extended — when Trajectory ships, consider relabelling it "Pause before send" so the two aren't confused.

## Retention

**Do not truncate payloads.** The moment you most need this record is when something injected far more than expected, and truncation deletes exactly that. Prune whole rows by age or by conversation deletion instead. (This is a deliberate departure from the lossy flight-recorder pattern used elsewhere; that one is an action log, this one is evidence.)

## Acceptance criteria

1. Every provider call writes an `llm_requests` row, including failures and cancellations.
2. `payload_json` for a request reproduces exactly what was sent, byte for byte.
3. Block provenance accounts for 100% of the payload — every block has a `producer`.
4. A failed tool call can be triaged from the UI alone: arguments, error, schema-as-sent, duration, and the assistant message that produced it — with no log grepping and no source lookup.
5. Turning `context_inspection_enabled` off does not disable recording.
6. `npm run build` passes; `cargo build --release` passes.

## Notes for the implementer

- Migrations: `sqlite_manager.rs` uses `CREATE TABLE IF NOT EXISTS` inline at init. Follow that pattern; for the `tool_executions` columns use `ALTER TABLE` and ignore duplicate-column errors.
- Frontend conventions (`AGENTS.md`): React 19 functional components, 2-space indent, double quotes, Tailwind, PascalCase component files, data access via Tauri `invoke`.
- There is no frontend test suite yet. At minimum `npm run build` must pass; manually verify in `npm run tauri dev`.
- New Tauri commands needed: list trajectory records for a conversation, fetch one record's detail. Keep the list query lean — the ledger only needs id, kind, one-line summary, status, duration, size.
- Suggested build order: (1) schema + capture, verify rows land correctly; (2) ledger; (3) inspector; (4) provenance tagging in the injectors. Provenance is the fiddliest and benefits from the rest existing first.

## Prior art

The design target is DeepSeek Harness's `@deepseek-ai/dsh-client-ui-trajectory`. It works because its session log is authoritative — everything model-visible is durably logged, so the view is a pure projection. Nebula doesn't need that full invariant; it needs the assembled request stored verbatim with per-block attribution, which is the same idea scoped to the one question worth answering.
