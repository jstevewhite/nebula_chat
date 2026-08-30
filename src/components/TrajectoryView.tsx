import { useState, useEffect, useMemo, useRef, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
    Search,
    ChevronRight,
    ChevronDown,
    X,
    AlertTriangle,
    FoldVertical,
    UnfoldVertical,
    Copy,
    Check,
} from "lucide-react";

/*
 * Trajectory — an explorable ledger of everything that happened in a
 * conversation, in Session order, with a local inspector for any single record.
 *
 * The ledger is deliberately *not* a second chat transcript. Chat renders
 * intent; Trajectory renders mechanism: the exact tool-call arguments the model
 * emitted, the full untruncated result that came back, failures, reasoning
 * blocks, and the turn/request structure that produced them.
 *
 * Data sources, and their limits:
 *   - `get_chat_history`  → roles, content, tool_calls, tool_call_id,
 *                           reasoning_content, attachments, created_at. Note
 *                           that compaction summaries come back under the
 *                           `system_summary` role, not `system`.
 *   - `get_conversation_tool_executions` → the audit rows, which carry the full
 *                           result JSON and the execution status. These are the
 *                           only place a *failed* call is recorded.
 *   - `get_tools`         → live JSON Schema for the Schema tab.
 *   - `stream-stats`      → model/provider/duration/tokens, but only for
 *                           messages generated in this app session; Nebula does
 *                           not persist per-request stats yet. Rows without them
 *                           say so rather than showing a fabricated number.
 */

interface ToolCall {
    id: string;
    function: { name: string; arguments: string };
}

interface Message {
    id?: string;
    role: "user" | "assistant" | "system" | "system_summary" | "tool";
    content: string | null;
    tool_calls?: ToolCall[];
    tool_call_id?: string;
    reasoning_content?: string;
    attachments?: { name: string; media_type: string; data: string; is_binary: boolean }[];
    created_at?: number | string;
}

interface ToolExecutionRecord {
    id: string;
    tool_call_id: string;
    tool_name: string;
    server_name: string;
    args_json: string;
    result_preview: string;
    result_full_json: string;
    status: string;
    created_at: string;
}

interface ToolStatus {
    name: string;
    description: string;
    server: string;
    enabled: boolean;
    input_schema: unknown;
}

export interface GenerationStats {
    tokens_per_second: number;
    total_tokens: number;
    duration_ms: number;
    model: string;
    provider: string;
}

type RowKind = "system" | "summary" | "user" | "assistant" | "reasoning" | "tool";

/**
 * One ledger row. `turn` increments on each user message and `request` on each
 * assistant message, mirroring the structure the model actually saw: a turn is
 * what the user asked for, a request is one round trip to the provider.
 */
interface Row {
    key: string;
    kind: RowKind;
    turn: number;
    /** Request ordinal, present on assistant rows and the tools they invoked. */
    request?: number;
    /** Depth 1 rows (tool calls, reasoning) indent under their assistant row. */
    depth: number;
    label: string;
    preview: string;
    message?: Message;
    call?: ToolCall;
    execution?: ToolExecutionRecord;
    failed: boolean;
    /** Key of the assistant row this row hangs off, for call folding. */
    parentKey?: string;
    /** Message id, used to look up live generation stats. */
    messageId?: string;
}

interface TrajectoryViewProps {
    conversationId: string | null;
    /** Live per-message generation stats, keyed by message id. */
    messageStats: Record<string, GenerationStats>;
    /** Bumped by the host whenever the conversation's messages change. */
    refreshKey?: number;
}

export default function TrajectoryView({
    conversationId,
    messageStats,
    refreshKey = 0,
}: TrajectoryViewProps) {
    const [messages, setMessages] = useState<Message[]>([]);
    const [executions, setExecutions] = useState<ToolExecutionRecord[]>([]);
    const [schemas, setSchemas] = useState<Record<string, unknown>>({});
    const [loading, setLoading] = useState(false);
    const [error, setError] = useState<string | null>(null);

    const [selectedKey, setSelectedKey] = useState<string | null>(null);
    const [query, setQuery] = useState("");
    const [foldedTurns, setFoldedTurns] = useState<Set<number>>(new Set());
    const [foldedCalls, setFoldedCalls] = useState<Set<string>>(new Set());

    // ---- data loading -----------------------------------------------------

    useEffect(() => {
        if (!conversationId) {
            setMessages([]);
            setExecutions([]);
            return;
        }
        let cancelled = false;
        setLoading(true);
        setError(null);

        Promise.all([
            invoke<Message[]>("get_chat_history", { conversationId }),
            invoke<ToolExecutionRecord[]>("get_conversation_tool_executions", { conversationId }),
        ])
            .then(([history, execs]) => {
                if (cancelled) return;
                setMessages(history);
                setExecutions(execs);
            })
            .catch((e) => {
                if (!cancelled) setError(String(e));
            })
            .finally(() => {
                if (!cancelled) setLoading(false);
            });

        return () => {
            cancelled = true;
        };
    }, [conversationId, refreshKey]);

    // Tool schemas come from the live MCP connections, not from the recorded
    // history, so a tool whose server is currently down has no Schema tab.
    useEffect(() => {
        let cancelled = false;
        invoke<ToolStatus[]>("get_tools")
            .then((tools) => {
                if (cancelled) return;
                const map: Record<string, unknown> = {};
                for (const t of tools) map[t.name] = t.input_schema;
                setSchemas(map);
            })
            .catch(() => {
                /* schemas are optional; the Schema tab reports their absence */
            });
        return () => {
            cancelled = true;
        };
    }, [conversationId]);

    // ---- projection -------------------------------------------------------

    const execByCallId = useMemo(() => {
        const map = new Map<string, ToolExecutionRecord>();
        for (const e of executions) map.set(e.tool_call_id, e);
        return map;
    }, [executions]);

    const rows = useMemo(
        () => projectRows(messages, execByCallId),
        [messages, execByCallId]
    );

    const turnCount = useMemo(
        () => rows.reduce((max, r) => Math.max(max, r.turn), 0),
        [rows]
    );

    // Search filters rows but keeps their turn/request labels intact, so a hit
    // stays legible without its neighbours.
    const matched = useMemo(() => {
        const q = query.trim().toLowerCase();
        if (!q) return null;
        const hits = new Set<string>();
        for (const r of rows) {
            const hay = `${r.label} ${r.preview} ${r.execution?.result_full_json ?? ""} ${
                r.call?.function.arguments ?? ""
            }`.toLowerCase();
            if (hay.includes(q)) hits.add(r.key);
        }
        return hits;
    }, [rows, query]);

    const visibleRows = useMemo(() => {
        const out: Row[] = [];
        for (const r of rows) {
            if (matched && !matched.has(r.key)) continue;

            // A folded turn keeps only its first row; the header then carries a
            // count of what it is hiding.
            if (foldedTurns.has(r.turn)) {
                const first = rows.find((x) => x.turn === r.turn);
                if (first?.key !== r.key) continue;
            }
            if (r.depth > 0 && r.parentKey && foldedCalls.has(r.parentKey)) continue;
            out.push(r);
        }
        return out;
    }, [rows, matched, foldedTurns, foldedCalls]);

    const selected = useMemo(
        () => rows.find((r) => r.key === selectedKey) ?? null,
        [rows, selectedKey]
    );

    // ---- fold controls ----------------------------------------------------

    const allTurnsFolded = turnCount > 0 && foldedTurns.size >= turnCount;
    const assistantKeys = useMemo(
        () => rows.filter((r) => r.kind === "assistant" && rows.some((c) => c.parentKey === r.key)),
        [rows]
    );
    const allCallsFolded =
        assistantKeys.length > 0 && foldedCalls.size >= assistantKeys.length;

    const toggleAllTurns = useCallback(() => {
        setFoldedTurns(
            allTurnsFolded
                ? new Set()
                : new Set(Array.from({ length: turnCount }, (_, i) => i + 1))
        );
    }, [allTurnsFolded, turnCount]);

    const toggleAllCalls = useCallback(() => {
        setFoldedCalls(
            allCallsFolded ? new Set() : new Set(assistantKeys.map((r) => r.key))
        );
    }, [allCallsFolded, assistantKeys]);

    // ---- render -----------------------------------------------------------

    if (!conversationId) {
        return <EmptyState text="Select a conversation to inspect its trajectory." />;
    }

    return (
        <div className="flex-1 flex min-h-0 overflow-hidden">
            <div className="flex-1 flex flex-col min-w-0">
                <Toolbar
                    query={query}
                    onQuery={setQuery}
                    turnsFolded={allTurnsFolded}
                    callsFolded={allCallsFolded}
                    onToggleTurns={toggleAllTurns}
                    onToggleCalls={toggleAllCalls}
                    shown={visibleRows.length}
                    total={rows.length}
                />

                <div className="flex-1 overflow-y-auto min-h-0">
                    {loading && <EmptyState text="Loading trajectory…" />}
                    {error && (
                        <div className="m-4 p-3 rounded-lg border border-red-500/40 bg-red-500/10 text-sm text-red-300">
                            <div className="flex items-center gap-2 font-semibold mb-1">
                                <AlertTriangle size={14} /> Failed to load trajectory
                            </div>
                            <div className="font-mono text-xs opacity-80">{error}</div>
                        </div>
                    )}
                    {!loading && !error && rows.length === 0 && (
                        <EmptyState text="No records yet. Send a message to build a trajectory." />
                    )}
                    {!loading && !error && rows.length > 0 && visibleRows.length === 0 && (
                        <EmptyState text={`No records match “${query}”.`} />
                    )}

                    <Ledger
                        rows={visibleRows}
                        allRows={rows}
                        selectedKey={selectedKey}
                        onSelect={setSelectedKey}
                        foldedTurns={foldedTurns}
                        foldedCalls={foldedCalls}
                        onToggleTurn={(t) =>
                            setFoldedTurns((prev) => toggled(prev, t))
                        }
                        onToggleCalls={(k) =>
                            setFoldedCalls((prev) => toggled(prev, k))
                        }
                    />
                </div>
            </div>

            {selected && (
                <Inspector
                    row={selected}
                    schema={selected.call ? schemas[selected.call.function.name] : undefined}
                    stats={selected.messageId ? messageStats[selected.messageId] : undefined}
                    onClose={() => setSelectedKey(null)}
                />
            )}
        </div>
    );
}

/* ------------------------------------------------------------------ */
/* Projection                                                          */
/* ------------------------------------------------------------------ */

/**
 * Flattens the message list into ledger rows, assigning turn and request
 * ordinals and hanging reasoning blocks and tool calls off their assistant row.
 *
 * A tool *result* message and its originating tool *call* are deliberately
 * merged into one row: they describe a single event, and splitting them costs a
 * row of vertical space without adding information.
 */
function projectRows(
    messages: Message[],
    execByCallId: Map<string, ToolExecutionRecord>
): Row[] {
    const rows: Row[] = [];
    let turn = 0;
    let request = 0;
    let lastAssistantKey: string | undefined;
    let lastRequest: number | undefined;

    // Tool result messages are consumed by the assistant row that called them.
    const resultByCallId = new Map<string, Message>();
    for (const m of messages) {
        if (m.role === "tool" && m.tool_call_id) resultByCallId.set(m.tool_call_id, m);
    }

    messages.forEach((m, i) => {
        const baseKey = m.id || `idx-${i}`;

        if (m.role === "system") {
            rows.push({
                key: baseKey,
                kind: "system",
                turn: turn || 1,
                depth: 0,
                label: "SYSTEM",
                preview: collapse(m.content ?? ""),
                message: m,
                failed: false,
                messageId: m.id,
            });
            return;
        }

        // Compaction writes its summary back as a `system_summary` message. It
        // never appears in Chat, but it changes what every later request sees,
        // so the ledger would be lying by omission without it.
        if (m.role === "system_summary") {
            rows.push({
                key: baseKey,
                kind: "summary",
                turn: turn || 1,
                depth: 0,
                label: "SUMMARY",
                preview: collapse(m.content ?? ""),
                message: m,
                failed: false,
                messageId: m.id,
            });
            return;
        }

        if (m.role === "user") {
            turn += 1;
            rows.push({
                key: baseKey,
                kind: "user",
                turn,
                depth: 0,
                label: "USER",
                preview: collapse(m.content ?? ""),
                message: m,
                failed: false,
                messageId: m.id,
            });
            return;
        }

        if (m.role === "assistant") {
            request += 1;
            lastRequest = request;
            const key = baseKey;
            lastAssistantKey = key;

            rows.push({
                key,
                kind: "assistant",
                turn: turn || 1,
                request,
                depth: 0,
                label: "ASSISTANT",
                preview: collapse(m.content ?? "") || "(tool calls only)",
                message: m,
                failed: false,
                messageId: m.id,
            });

            if (m.reasoning_content) {
                rows.push({
                    key: `${key}::reasoning`,
                    kind: "reasoning",
                    turn: turn || 1,
                    request,
                    depth: 1,
                    label: "THINKING",
                    preview: collapse(m.reasoning_content),
                    message: m,
                    failed: false,
                    parentKey: key,
                    messageId: m.id,
                });
            }

            for (const call of m.tool_calls ?? []) {
                const exec = execByCallId.get(call.id);
                const result = resultByCallId.get(call.id);
                const failed = isFailure(exec, result);
                rows.push({
                    key: `${key}::call::${call.id}`,
                    kind: "tool",
                    turn: turn || 1,
                    request,
                    depth: 1,
                    label: call.function.name,
                    preview: toolPreview(call, exec, result),
                    message: result,
                    call,
                    execution: exec,
                    failed,
                    parentKey: key,
                });
            }
            return;
        }

        // A tool message with no matching assistant tool_call is orphaned —
        // usually the tail of an interrupted turn. Show it rather than drop it.
        if (m.role === "tool" && m.tool_call_id) {
            const claimed = rows.some((r) => r.call?.id === m.tool_call_id);
            if (claimed) return;
            const exec = execByCallId.get(m.tool_call_id);
            rows.push({
                key: baseKey,
                kind: "tool",
                turn: turn || 1,
                request: lastRequest,
                depth: 1,
                label: exec?.tool_name ?? "tool",
                preview: collapse(m.content ?? ""),
                message: m,
                execution: exec,
                failed: isFailure(exec, m),
                parentKey: lastAssistantKey,
            });
        }
    });

    return rows;
}

function isFailure(exec?: ToolExecutionRecord, result?: Message): boolean {
    if (exec && exec.status && exec.status.toLowerCase() !== "success") return true;
    // Executions predating the audit log, or in-flight ones, fall back to the
    // conventional error prefix the tool runner writes into the result message.
    const text = result?.content ?? "";
    return /^\s*(error|failed)\b/i.test(text);
}

function toolPreview(
    call: ToolCall,
    exec?: ToolExecutionRecord,
    result?: Message
): string {
    const args = collapse(call.function.arguments || "{}");
    const out = collapse(exec?.result_preview || result?.content || "");
    return out ? `${args} → ${out}` : args;
}

/** Squashes whitespace so a preview stays on one line. */
function collapse(s: string): string {
    return s.replace(/\s+/g, " ").trim();
}

function toggled<T>(set: Set<T>, value: T): Set<T> {
    const next = new Set(set);
    if (next.has(value)) next.delete(value);
    else next.add(value);
    return next;
}

/* ------------------------------------------------------------------ */
/* Toolbar                                                             */
/* ------------------------------------------------------------------ */

function Toolbar({
    query,
    onQuery,
    turnsFolded,
    callsFolded,
    onToggleTurns,
    onToggleCalls,
    shown,
    total,
}: {
    query: string;
    onQuery: (v: string) => void;
    turnsFolded: boolean;
    callsFolded: boolean;
    onToggleTurns: () => void;
    onToggleCalls: () => void;
    shown: number;
    total: number;
}) {
    return (
        <div
            role="toolbar"
            aria-label="Trajectory toolbar"
            className="flex items-center gap-2 px-3 py-2 border-b border-[var(--color-border-primary)] bg-[var(--color-bg-secondary)] shrink-0"
        >
            <ToolbarButton
                active={turnsFolded}
                onClick={onToggleTurns}
                title={turnsFolded ? "Expand turns" : "Collapse turns"}
            >
                {turnsFolded ? <UnfoldVertical size={13} /> : <FoldVertical size={13} />}
                Turns
            </ToolbarButton>
            <ToolbarButton
                active={callsFolded}
                onClick={onToggleCalls}
                title={callsFolded ? "Expand calls" : "Collapse calls"}
            >
                {callsFolded ? <UnfoldVertical size={13} /> : <FoldVertical size={13} />}
                Calls
            </ToolbarButton>

            <div className="flex-1" />

            <span className="text-[11px] font-mono text-[var(--color-text-tertiary)]">
                {shown === total ? `${total} records` : `${shown} / ${total}`}
            </span>

            <div className="relative">
                <Search
                    size={13}
                    className="absolute left-2 top-1/2 -translate-y-1/2 text-[var(--color-text-tertiary)] pointer-events-none"
                />
                <input
                    type="search"
                    aria-label="Search trajectory"
                    placeholder="Search…"
                    value={query}
                    onChange={(e) => onQuery(e.target.value)}
                    className="w-48 pl-7 pr-2 py-1 text-xs rounded-md bg-[var(--color-bg-primary)] border border-[var(--color-border-secondary)] text-[var(--color-text-primary)] placeholder:text-[var(--color-text-tertiary)] focus:outline-none focus:border-[var(--color-accent-primary)]"
                />
            </div>
        </div>
    );
}

function ToolbarButton({
    active,
    onClick,
    title,
    children,
}: {
    active: boolean;
    onClick: () => void;
    title: string;
    children: React.ReactNode;
}) {
    return (
        <button
            onClick={onClick}
            title={title}
            aria-pressed={active}
            className={`flex items-center gap-1 px-2 py-1 rounded-md text-[11px] font-semibold border transition-colors ${
                active
                    ? "border-[var(--color-accent-primary)] text-[var(--color-accent-primary)] bg-[var(--color-accent-primary)]/10"
                    : "border-[var(--color-border-secondary)] text-[var(--color-text-secondary)] hover:text-[var(--color-text-primary)] hover:bg-[var(--color-bg-tertiary)]"
            }`}
        >
            {children}
        </button>
    );
}

/* ------------------------------------------------------------------ */
/* Ledger                                                              */
/* ------------------------------------------------------------------ */

const ROLE_TONE: Record<RowKind, string> = {
    // Low-emphasis hues that aid scanning without borrowing success/error
    // meaning — failure is signalled by the dedicated failed styling instead.
    system: "text-violet-300/80 bg-violet-400/10",
    summary: "text-fuchsia-300/80 bg-fuchsia-400/10",
    user: "text-sky-300/80 bg-sky-400/10",
    assistant: "text-emerald-300/80 bg-emerald-400/10",
    reasoning: "text-amber-300/80 bg-amber-400/10",
    tool: "text-slate-300/80 bg-slate-400/10",
};

function Ledger({
    rows,
    allRows,
    selectedKey,
    onSelect,
    foldedTurns,
    foldedCalls,
    onToggleTurn,
    onToggleCalls,
}: {
    rows: Row[];
    allRows: Row[];
    selectedKey: string | null;
    onSelect: (key: string) => void;
    foldedTurns: Set<number>;
    foldedCalls: Set<string>;
    onToggleTurn: (turn: number) => void;
    onToggleCalls: (key: string) => void;
}) {
    return (
        <table className="w-full border-collapse text-xs">
            <tbody>
                {rows.map((r, i) => {
                    const prev = rows[i - 1];
                    const startsTurn = !prev || prev.turn !== r.turn;
                    const hidden = foldedTurns.has(r.turn)
                        ? allRows.filter((x) => x.turn === r.turn).length - 1
                        : 0;
                    const childCount = allRows.filter((x) => x.parentKey === r.key).length;

                    return (
                        <tr
                            key={r.key}
                            aria-selected={selectedKey === r.key}
                            onClick={() => onSelect(r.key)}
                            className={`cursor-pointer border-t align-top ${
                                startsTurn
                                    ? "border-t-[var(--color-border-primary)]"
                                    : "border-t-[var(--color-border-secondary)]/40"
                            } ${
                                selectedKey === r.key
                                    ? "bg-[var(--color-accent-primary)]/15"
                                    : "hover:bg-[var(--color-bg-tertiary)]/60"
                            }`}
                        >
                            {/* Kind column: turn/request markers plus the role tag. */}
                            <td className="py-1.5 pl-3 pr-2 w-[190px] whitespace-nowrap">
                                <div className="flex items-center gap-1.5">
                                    {startsTurn ? (
                                        <button
                                            onClick={(e) => {
                                                e.stopPropagation();
                                                onToggleTurn(r.turn);
                                            }}
                                            title={
                                                foldedTurns.has(r.turn)
                                                    ? `Expand turn ${r.turn}`
                                                    : `Collapse turn ${r.turn}`
                                            }
                                            className="flex items-center gap-0.5 font-mono text-[10px] text-[var(--color-text-tertiary)] hover:text-[var(--color-text-primary)]"
                                        >
                                            {foldedTurns.has(r.turn) ? (
                                                <ChevronRight size={11} />
                                            ) : (
                                                <ChevronDown size={11} />
                                            )}
                                            T{r.turn}
                                        </button>
                                    ) : (
                                        <span className="w-[26px]" />
                                    )}

                                    {r.request !== undefined && r.depth === 0 && (
                                        <span
                                            className="font-mono text-[10px] text-[var(--color-text-tertiary)]"
                                            title={`Request #${r.request}`}
                                        >
                                            #{r.request}
                                        </span>
                                    )}

                                    <span style={{ width: r.depth * 12 }} />

                                    <span
                                        className={`px-1.5 py-0.5 rounded font-mono text-[10px] font-semibold tracking-wide ${
                                            r.failed
                                                ? "text-red-300 bg-red-500/15"
                                                : ROLE_TONE[r.kind]
                                        }`}
                                    >
                                        {r.failed && (
                                            <AlertTriangle
                                                size={9}
                                                className="inline mr-0.5 -mt-0.5"
                                            />
                                        )}
                                        {r.kind === "tool" ? "TOOL" : r.label}
                                    </span>

                                    {r.kind === "assistant" && childCount > 0 && (
                                        <button
                                            onClick={(e) => {
                                                e.stopPropagation();
                                                onToggleCalls(r.key);
                                            }}
                                            title={
                                                foldedCalls.has(r.key)
                                                    ? "Expand calls"
                                                    : "Collapse calls"
                                            }
                                            className="font-mono text-[10px] text-[var(--color-text-tertiary)] hover:text-[var(--color-text-primary)]"
                                        >
                                            {foldedCalls.has(r.key)
                                                ? `+${childCount}`
                                                : "−"}
                                        </button>
                                    )}
                                </div>
                            </td>

                            {/* Content column: one truncated line of preview. */}
                            <td className="py-1.5 pr-3 max-w-0">
                                <div className="truncate text-[var(--color-text-secondary)]">
                                    {r.kind === "tool" && (
                                        <span className="font-mono font-semibold text-[var(--color-text-primary)] mr-1">
                                            {r.label}
                                        </span>
                                    )}
                                    <span
                                        className={
                                            r.kind === "tool" || r.kind === "system"
                                                ? "font-mono"
                                                : ""
                                        }
                                    >
                                        {r.preview || (
                                            <span className="italic opacity-50">empty</span>
                                        )}
                                    </span>
                                    {hidden > 0 && (
                                        <span className="ml-2 font-mono text-[10px] text-[var(--color-text-tertiary)]">
                                            +{hidden} hidden
                                        </span>
                                    )}
                                </div>
                            </td>
                        </tr>
                    );
                })}
            </tbody>
        </table>
    );
}

/* ------------------------------------------------------------------ */
/* Inspector                                                           */
/* ------------------------------------------------------------------ */

type Tab = "summary" | "payload" | "result" | "schema" | "timing";

function Inspector({
    row,
    schema,
    stats,
    onClose,
}: {
    row: Row;
    schema: unknown;
    stats?: GenerationStats;
    onClose: () => void;
}) {
    const tabs = useMemo<Tab[]>(() => {
        const t: Tab[] = ["summary"];
        if (row.call) t.push("payload", "result", "schema");
        else if (row.kind === "tool") t.push("result");
        t.push("timing");
        return t;
    }, [row]);

    const [tab, setTab] = useState<Tab>("summary");
    const [width, setWidth] = useState(420);
    const draggingRef = useRef(false);

    // Reset to a tab this row actually has when the selection changes.
    useEffect(() => {
        setTab((current) => (tabs.includes(current) ? current : "summary"));
    }, [tabs]);

    useEffect(() => {
        const onMove = (e: MouseEvent) => {
            if (!draggingRef.current) return;
            const next = window.innerWidth - e.clientX;
            setWidth(Math.min(Math.max(next, 280), 900));
        };
        const onUp = () => {
            draggingRef.current = false;
        };
        window.addEventListener("mousemove", onMove);
        window.addEventListener("mouseup", onUp);
        return () => {
            window.removeEventListener("mousemove", onMove);
            window.removeEventListener("mouseup", onUp);
        };
    }, []);

    useEffect(() => {
        const onKey = (e: KeyboardEvent) => {
            if (e.key === "Escape") onClose();
        };
        window.addEventListener("keydown", onKey);
        return () => window.removeEventListener("keydown", onKey);
    }, [onClose]);

    return (
        <aside
            aria-label="Event details"
            style={{ width }}
            className="shrink-0 border-l border-[var(--color-border-primary)] bg-[var(--color-bg-secondary)] flex flex-col min-h-0 relative"
        >
            <div
                role="separator"
                aria-label="Resize event details"
                onMouseDown={() => {
                    draggingRef.current = true;
                }}
                className="absolute left-0 top-0 bottom-0 w-1 -ml-0.5 cursor-col-resize hover:bg-[var(--color-accent-primary)]/40 z-10"
            />

            <div className="flex items-center gap-2 px-3 py-2 border-b border-[var(--color-border-primary)] shrink-0">
                <span className="font-mono text-[10px] font-semibold px-1.5 py-0.5 rounded bg-[var(--color-bg-tertiary)] text-[var(--color-text-secondary)]">
                    {row.kind === "tool" ? "TOOL" : row.label}
                </span>
                <span className="font-mono text-[10px] text-[var(--color-text-tertiary)]">
                    Turn {row.turn}
                    {row.request !== undefined && ` · Request #${row.request}`}
                </span>
                <div className="flex-1" />
                <button
                    onClick={onClose}
                    title="Close details"
                    aria-label="Close details"
                    className="text-[var(--color-text-tertiary)] hover:text-[var(--color-text-primary)]"
                >
                    <X size={14} />
                </button>
            </div>

            <div
                role="tablist"
                aria-label="Event details"
                className="flex border-b border-[var(--color-border-primary)] shrink-0"
            >
                {tabs.map((t) => (
                    <button
                        key={t}
                        role="tab"
                        aria-selected={tab === t}
                        onClick={() => setTab(t)}
                        className={`px-3 py-1.5 text-[11px] font-semibold capitalize transition-colors ${
                            tab === t
                                ? "text-[var(--color-text-primary)] border-b-2 border-[var(--color-accent-primary)]"
                                : "text-[var(--color-text-secondary)] hover:bg-[var(--color-bg-tertiary)]"
                        }`}
                    >
                        {t}
                    </button>
                ))}
            </div>

            <div role="tabpanel" className="flex-1 overflow-y-auto min-h-0 p-3">
                {tab === "summary" && <SummaryTab row={row} stats={stats} />}
                {tab === "payload" && (
                    <CodeBlock
                        value={pretty(row.call?.function.arguments ?? row.execution?.args_json)}
                        empty="This record has no call payload."
                    />
                )}
                {tab === "result" && (
                    <CodeBlock
                        value={
                            pretty(row.execution?.result_full_json) ??
                            row.message?.content ??
                            undefined
                        }
                        empty="No result was recorded for this call."
                    />
                )}
                {tab === "schema" && (
                    <CodeBlock
                        value={schema === undefined ? undefined : JSON.stringify(schema, null, 2)}
                        empty="No schema available — the tool's server is not currently connected."
                    />
                )}
                {tab === "timing" && <TimingTab row={row} stats={stats} />}
            </div>
        </aside>
    );
}

function SummaryTab({ row, stats }: { row: Row; stats?: GenerationStats }) {
    const fields: [string, string | undefined][] = [
        ["Kind", row.kind],
        ["Turn", String(row.turn)],
        ["Request", row.request !== undefined ? `#${row.request}` : undefined],
        ["Message id", row.messageId],
        ["Tool", row.call?.function.name ?? row.execution?.tool_name],
        ["Server", row.execution?.server_name],
        ["Call id", row.call?.id ?? row.execution?.tool_call_id],
        ["Status", row.execution?.status ?? (row.failed ? "error" : undefined)],
        ["Model", stats?.model],
        ["Provider", stats?.provider],
        ["Recorded at", row.execution?.created_at ?? formatTime(row.message?.created_at)],
        [
            "Attachments",
            row.message?.attachments?.length
                ? row.message.attachments.map((a) => a.name).join(", ")
                : undefined,
        ],
    ];

    const body =
        row.kind === "reasoning"
            ? row.message?.reasoning_content
            : row.kind === "tool"
              ? undefined
              : row.message?.content;

    return (
        <div className="space-y-3">
            <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-[11px]">
                {fields
                    .filter(([, v]) => v)
                    .map(([k, v]) => (
                        <div key={k} className="contents">
                            <dt className="text-[var(--color-text-tertiary)]">{k}</dt>
                            <dd className="font-mono text-[var(--color-text-primary)] break-all">
                                {v}
                            </dd>
                        </div>
                    ))}
            </dl>

            {body && (
                <div>
                    <div className="text-[11px] text-[var(--color-text-tertiary)] mb-1">
                        Content
                    </div>
                    <CodeBlock value={body} empty="" />
                </div>
            )}
        </div>
    );
}

function TimingTab({ row, stats }: { row: Row; stats?: GenerationStats }) {
    if (!stats) {
        return (
            <div className="text-[11px] text-[var(--color-text-tertiary)] leading-relaxed">
                <p className="mb-2">No timing recorded for this record.</p>
                <p>
                    Nebula reports generation stats live over <code>stream-stats</code> but
                    does not yet persist them, so timing is available only for messages
                    generated since the app started.
                </p>
                {row.execution?.created_at && (
                    <p className="mt-2 font-mono">
                        Tool executed at {row.execution.created_at}
                    </p>
                )}
            </div>
        );
    }

    const rows: [string, string][] = [
        ["Duration", `${stats.duration_ms} ms`],
        ["Total tokens", String(stats.total_tokens)],
        ["Throughput", `${stats.tokens_per_second.toFixed(1)} tok/s`],
        ["Model", stats.model],
        ["Provider", stats.provider],
    ];

    return (
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-[11px]">
            {rows.map(([k, v]) => (
                <div key={k} className="contents">
                    <dt className="text-[var(--color-text-tertiary)]">{k}</dt>
                    <dd className="font-mono text-[var(--color-text-primary)]">{v}</dd>
                </div>
            ))}
        </dl>
    );
}

function CodeBlock({ value, empty }: { value?: string; empty: string }) {
    const [copied, setCopied] = useState(false);

    if (!value) {
        return (
            <div className="text-[11px] italic text-[var(--color-text-tertiary)]">{empty}</div>
        );
    }

    const copy = () => {
        navigator.clipboard.writeText(value).then(
            () => {
                setCopied(true);
                setTimeout(() => setCopied(false), 1200);
            },
            () => {
                /* clipboard may be unavailable; the text stays selectable */
            }
        );
    };

    return (
        <div className="relative group">
            <button
                onClick={copy}
                title="Copy"
                aria-label="Copy"
                className="absolute right-1 top-1 p-1 rounded bg-[var(--color-bg-tertiary)] text-[var(--color-text-tertiary)] opacity-0 group-hover:opacity-100 hover:text-[var(--color-text-primary)] transition-opacity"
            >
                {copied ? <Check size={12} /> : <Copy size={12} />}
            </button>
            <pre className="text-[11px] font-mono whitespace-pre-wrap break-all bg-[var(--color-bg-primary)] border border-[var(--color-border-secondary)] rounded-md p-2 text-[var(--color-text-primary)]">
                {value}
            </pre>
        </div>
    );
}

/** Pretty-prints JSON, falling back to the raw string when it isn't JSON. */
function pretty(raw?: string): string | undefined {
    if (!raw) return undefined;
    try {
        return JSON.stringify(JSON.parse(raw), null, 2);
    } catch {
        return raw;
    }
}

function formatTime(v?: number | string): string | undefined {
    if (v === undefined || v === null) return undefined;
    const d = typeof v === "number" ? new Date(v * 1000) : new Date(v);
    return Number.isNaN(d.getTime()) ? String(v) : d.toLocaleString();
}

function EmptyState({ text }: { text: string }) {
    return (
        <div className="flex-1 flex items-center justify-center p-8 text-sm text-[var(--color-text-tertiary)]">
            {text}
        </div>
    );
}
