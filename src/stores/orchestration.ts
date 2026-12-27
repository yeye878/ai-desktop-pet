/** 智能调度任务 store：按 run 管理快照、实时节点过程流与事件游标；快照+seq 补齐，不只靠实时广播。 */
import { defineStore } from "pinia";
import { reactive, ref } from "vue";
import { listen, type Event as TauriEvent, type UnlistenFn } from "@tauri-apps/api/event";
import * as api from "../services/orchestration";
import { createAgentActivity, type AgentActivityItem, type AgentActivityTool } from "../services/agentActivity";
import type {
  OrchestrationActivityEvent,
  OrchestrationEvent,
  OrchestrationMode,
  RunSnapshot,
} from "../services/orchestration";

export interface NodeActivityStream {
  invocationId: string;
  nodeId: string;
  roleKind: string;
  attempt: number;
  agentId: string;
  agentName: string;
  agentAvatar: string;
  backend: string;
  status: "running" | "completed" | "failed";
  error?: string;
  items: AgentActivityItem[];
  activity: ReturnType<typeof createAgentActivity>;
}

export interface AssessmentHandoff {
  difficulty: string;
  risk: string;
  recommendedAgentId: string;
  recommendedAgentName: string;
  recommendedAgentAvatar: string;
  recommendedBackend: string;
  recommendedReason: string;
  rationale: string[];
}

/** 剥离 worker 末尾附加的元数据 JSON 封套，避免把内部协议字段流式展示到思考过程里。 */
function stripTrailingWorkerEnvelope(text: string): string {
  const match = /\n*```(?:json|JSON)?\s*\n(\{[\s\S]*\})\s*```\s*$/.exec(text);
  if (!match) return text;
  try {
    const parsed = JSON.parse(match[1]) as Record<string, unknown>;
    const isEnvelope =
      parsed &&
      typeof parsed === "object" &&
      ("summary" in parsed || "artifacts" in parsed) &&
      ("evidence_notes" in parsed || "limitations" in parsed || "request_subtask" in parsed || "artifacts" in parsed);
    if (!isEnvelope) return text;
    return text.slice(0, match.index).trimEnd();
  } catch {
    return text;
  }
}

export const useOrchestrationStore = defineStore("orchestration", () => {
  const mode = ref<OrchestrationMode>("direct");
  const runs = reactive<Record<string, RunSnapshot>>({});
  const activeBySession = reactive<Record<string, string>>({});
  const streamsByRun = reactive<Record<string, NodeActivityStream[]>>({});
  const handoffByRun = reactive<Record<string, AssessmentHandoff>>({});
  const detailRunId = ref<string | null>(null);
  let started = false;
  let listenerEpoch = 0;
  let startPromise: Promise<void> | null = null;
  let listeners: UnlistenFn[] = [];
  let refreshTimer: ReturnType<typeof setTimeout> | null = null;
  const pendingRefresh = new Set<string>();
  let generation = 0;
  const binding = new Map<string, number>();
  const seenEvents = new Map<string, number>();

  async function loadMode() {
    try {
      mode.value = await api.getMode();
    } catch {
      mode.value = "direct";
    }
  }

  async function setMode(next: OrchestrationMode) {
    mode.value = await api.setMode(next);
  }

  async function refresh(runId: string) {
    const atStart = generation;
    const epoch = listenerEpoch;
    const snapshot = await api.getRun(runId);
    if (generation !== atStart || listenerEpoch !== epoch || snapshot.run_id !== runId) return;
    const previous = runs[runId];
    if (previous && (previous.state_revision > snapshot.state_revision ||
      (previous.state_revision === snapshot.state_revision && previous.latest_seq > snapshot.latest_seq))) return;
    if (!api.isInFlightState(snapshot.state)) {
      for (const stream of streamsByRun[runId] ?? []) {
        if (stream.status !== "running") continue;
        const invocation = snapshot.invocations?.find((item) => item.invocation_id === stream.invocationId);
        stream.status = invocation?.finished_at_ms && !invocation.error ? "completed" : "failed";
        for (const item of stream.items) {
          if (item.kind === "tool" && item.tool.status === "running") item.tool.status = "interrupted";
        }
      }
    }
    // 整份快照替换（不做字段挑选）：plan / reason_code / remaining_invocations / invocations
    // 等新诊断字段随 refresh 与事件触发的刷新一起保留；旧后端缺这些可选字段时由组件回退。
    runs[runId] = snapshot;
  }

  function scheduleRefresh(runId: string) {
    pendingRefresh.add(runId);
    if (refreshTimer) return;
    const atStart = generation;
    const epoch = listenerEpoch;
    refreshTimer = setTimeout(async () => {
      refreshTimer = null;
      const ids = [...pendingRefresh];
      pendingRefresh.clear();
      for (const id of ids) {
        if (generation !== atStart || listenerEpoch !== epoch) return;
        try {
          await refresh(id);
        } catch {
          /* run 可能已被删除 */
        }
      }
    }, 250);
  }

  function ensureStream(payload: OrchestrationActivityEvent): NodeActivityStream {
    if (!streamsByRun[payload.run_id]) streamsByRun[payload.run_id] = [];
    const list = streamsByRun[payload.run_id];
    let entry = list.find((item) => item.invocationId === payload.invocation_id);
    if (!entry) {
      const items = reactive<AgentActivityItem[]>([]);
      entry = reactive({
        invocationId: payload.invocation_id,
        nodeId: payload.node_id,
        roleKind: payload.role_kind,
        attempt: payload.attempt,
        agentId: payload.agent_id,
        agentName: payload.agent_name,
        agentAvatar: payload.agent_avatar,
        backend: payload.backend,
        status: "running",
        items,
        activity: createAgentActivity(items),
      }) as NodeActivityStream;
      list.push(entry);
    }
    return entry;
  }

  function applyActivityEvent(payload: OrchestrationActivityEvent) {
    if (!payload?.run_id || !payload?.invocation_id) return;
    const current = runs[payload.run_id];
    if (current && !api.isInFlightState(current.state)) return;
    const entry = ensureStream(payload);
    if (entry.status !== "running") return;
    if (payload.kind === "started") {
      entry.status = "running";
      return;
    }
    if (payload.kind === "thinking" && payload.text) {
      entry.activity.appendThinking(payload.text);
      return;
    }
    if (payload.kind === "text" && payload.text) {
      entry.activity.appendText(payload.text);
      return;
    }
    if (payload.kind === "tool" && payload.tool) {
      entry.activity.upsertTool(payload.tool as AgentActivityTool);
      return;
    }
    if (payload.kind === "completed") {
      entry.status = "completed";
      const last = entry.items[entry.items.length - 1];
      if (last?.kind === "text") {
        const cleaned = stripTrailingWorkerEnvelope(last.text);
        if (!cleaned.trim()) entry.items.pop();
        else last.text = cleaned;
      }
      return;
    }
    if (payload.kind === "failed") {
      entry.status = "failed";
      entry.error = payload.text ? api.redactSensitiveText(payload.text) : undefined;
      for (const item of entry.items) {
        if (item.kind === "tool" && !["completed", "denied", "skipped", "failed", "interrupted", "notice"].includes(item.tool.status)) {
          item.tool.status = "interrupted";
        }
      }
    }
  }

  function applyLifecycleEvent(payload: OrchestrationEvent) {
    if (!payload?.run_id) return;
    if (typeof payload.seq === "number") {
      if ((seenEvents.get(payload.run_id) ?? -1) >= payload.seq) return;
      seenEvents.set(payload.run_id, payload.seq);
    }
    if (payload.type === "assessment.completed") {
      const p = payload.payload ?? {};
      handoffByRun[payload.run_id] = {
        difficulty: String(p.difficulty ?? ""),
        risk: String(p.risk ?? ""),
        recommendedAgentId: String(p.recommended_agent_id ?? "main"),
        recommendedAgentName: String(p.recommended_agent_name ?? "主助理"),
        recommendedAgentAvatar: String(p.recommended_agent_avatar ?? "🐾"),
        recommendedBackend: String(p.recommended_backend ?? ""),
        recommendedReason: String(p.recommended_reason ?? ""),
        rationale: Array.isArray(p.rationale) ? p.rationale.map(String) : [],
      };
    }
  }

  /** 将一次智能调度 run 的多节点过程整理为可挂载在最终消息上的 AgentActivityItem[]。 */
  function buildRunActivity(runId: string, finalContent: string): AgentActivityItem[] {
    const list = streamsByRun[runId] ?? [];
    const handoff = handoffByRun[runId];
    const items: AgentActivityItem[] = [];
    const combined = createAgentActivity(items);
    if (handoff) {
      const reason = handoff.recommendedReason ? `（${handoff.recommendedReason}）` : "";
      combined.appendThinking(
        `[任务评估 ${handoff.difficulty}/${handoff.risk}] 交由「${handoff.recommendedAgentName}」执行${reason}\n`,
      );
    }
    for (const stream of list) {
      const roleLabel = api.ROLE_KIND_LABELS[stream.roleKind] ?? stream.roleKind;
      if (stream.roleKind === "work" || stream.roleKind === "integrate" ||
          stream.roleKind === "review" || stream.roleKind === "validate") {
        const backendLabel = api.BACKEND_LABELS[stream.backend] ?? stream.backend;
        if (stream.items.length) {
          combined.appendThinking(`\n[${roleLabel} · ${stream.agentName} (${backendLabel})]\n`);
        }
      }
      for (const item of stream.items) {
        if (item.kind === "thinking") combined.appendThinking(item.text);
        else if (item.kind === "text") combined.appendText(item.text);
        else if (item.kind === "tool") combined.upsertTool({ ...item.tool });
      }
    }
    if (!items.length) return [];
    return combined.finish(finalContent, "completed").activity;
  }

  /** 窗口重载/断线后：列表 + 快照 + seq 补齐。 */
  async function bindSession(sessionId: string) {
    if (!sessionId) return;
    const previous = activeBySession[sessionId];
    const request = (binding.get(sessionId) ?? 0) + 1;
    binding.set(sessionId, request);
    const atStart = generation;
    try {
      const list = await api.listRuns(sessionId);
      if (generation !== atStart || request !== binding.get(sessionId) || activeBySession[sessionId] !== previous) return;
      if (list.length) {
        activeBySession[sessionId] = list[0].run_id;
        await refresh(list[0].run_id);
      } else {
        delete activeBySession[sessionId];
      }
    } catch {
      /* 无 Tauri 环境忽略 */
    }
  }

  function clearSessions() {
    generation++;
    binding.clear();
    seenEvents.clear();
    pendingRefresh.clear();
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = null;
    Object.keys(activeBySession).forEach((key) => delete activeBySession[key]);
    Object.keys(runs).forEach((key) => delete runs[key]);
    Object.keys(streamsByRun).forEach((key) => delete streamsByRun[key]);
    Object.keys(handoffByRun).forEach((key) => delete handoffByRun[key]);
    detailRunId.value = null;
  }

  function start(): Promise<void> {
    if (started) return Promise.resolve();
    if (startPromise) return startPromise;
    const epoch = ++listenerEpoch;
    const request = registerListeners(epoch).then(() => {
      if (epoch === listenerEpoch) started = true;
    }).catch(error => {
      if (epoch === listenerEpoch) stop();
      throw error;
    }).finally(() => {
      if (startPromise === request) startPromise = null;
    });
    startPromise = request;
    return request;
  }

  async function registerListeners(epoch: number) {
    const subscribe = async <T>(event: string, callback: (event: TauriEvent<T>) => void) => {
      if (epoch !== listenerEpoch) return;
      const unlisten = await listen<T>(event, payload => {
        if (epoch === listenerEpoch) callback(payload);
      });
      if (epoch !== listenerEpoch) unlisten();
      else listeners.push(unlisten);
    };
    const initialMode = await api.getMode().catch(() => "direct" as const);
    if (epoch !== listenerEpoch) return;
    mode.value = initialMode;
    await subscribe<{ session_id: string; task_id: string; run_id: string }>("orchestration-run-started", ({ payload }) => {
      activeBySession[payload.session_id] = payload.run_id;
      scheduleRefresh(payload.run_id);
    });
    await subscribe<OrchestrationEvent>("orchestration-event", ({ payload }) => {
      // 按 run_id + seq 去重补齐；快照刷新以数据库为当前事实。
      applyLifecycleEvent(payload);
      scheduleRefresh(payload.run_id);
    });
    await subscribe<OrchestrationActivityEvent>("orchestration-activity", ({ payload }) => {
      applyActivityEvent(payload);
    });
    await subscribe<{ run_id: string; session_id?: string }>("orchestration-run-finished", ({ payload }) => {
      if (payload.session_id && payload.run_id && !activeBySession[payload.session_id]) {
        activeBySession[payload.session_id] = payload.run_id;
      }
      if (payload.run_id) {
        const atStart = generation;
        void refresh(payload.run_id).catch(() => {
          if (generation === atStart && epoch === listenerEpoch) scheduleRefresh(payload.run_id);
        });
      }
    });
    await subscribe<OrchestrationMode>("orchestration-mode-changed", ({ payload }) => {
      mode.value = payload;
    });
  }

  function stop() {
    listenerEpoch++;
    startPromise = null;
    pendingRefresh.clear();
    if (refreshTimer) clearTimeout(refreshTimer);
    refreshTimer = null;
    listeners.splice(0).forEach((unlisten) => unlisten());
    started = false;
  }

  function activeRun(sessionId: string): RunSnapshot | undefined {
    const id = activeBySession[sessionId];
    return id ? runs[id] : undefined;
  }

  function streams(runId: string): NodeActivityStream[] {
    return streamsByRun[runId] ?? [];
  }

  function handoff(runId: string): AssessmentHandoff | undefined {
    return handoffByRun[runId];
  }

  function isRunning(sessionId: string): boolean {
    const run = activeRun(sessionId);
    return !!run && api.isInFlightState(run.state);
  }

  async function cancel(runId: string): Promise<boolean> {
    const atStart = generation;
    if (!runs[runId]) {
      await refresh(runId).catch(() => {});
    }
    if (generation !== atStart) return false;
    let ok = await api.cancelRun(runId, runs[runId]?.state_revision ?? 0);
    for (let attempt = 0; !ok && attempt < 2; attempt += 1) {
      if (generation !== atStart) return ok;
      const latest = await api.getRun(runId).catch(() => null);
      if (generation !== atStart) return ok;
      if (!latest) break;
      runs[runId] = latest;
      if (api.TERMINAL_STATES.includes(latest.state)) break;
      ok = await api.cancelRun(runId, latest.state_revision);
    }
    if (generation === atStart) await refresh(runId).catch(() => {
      if (generation === atStart) scheduleRefresh(runId);
    });
    return ok;
  }

  async function resume(runId: string) {
    const atStart = generation;
    const run = runs[runId];
    if (!run || (run.state !== "blocked" && run.state !== "interrupted")) {
      throw new Error("仅受阻或中断的任务可重新执行");
    }
    const sessionId = run.session_id;
    let result: { task_id: string; run_id: string; previous_run_id: string };
    try {
      result = await api.resumeRun(runId, run.state_revision);
    } catch (err) {
      // 刷新过期状态后由用户重新核对，禁止按新版本自动重跑。
      if (generation === atStart) {
        await refresh(runId).catch(() => {
          if (generation === atStart) scheduleRefresh(runId);
        });
        if (generation === atStart && activeBySession[sessionId] === runId) {
          await bindSession(sessionId);
        }
      }
      throw err;
    }
    if (generation !== atStart) return result;
    if (!activeBySession[sessionId] || activeBySession[sessionId] === runId) {
      activeBySession[sessionId] = result.run_id;
    }
    for (const id of [runId, result.run_id]) {
      void refresh(id).catch(() => {
        if (generation === atStart) scheduleRefresh(id);
      });
    }
    return result;
  }

  return {
    mode, runs, activeBySession, streamsByRun, handoffByRun, detailRunId,
    loadMode, setMode, refresh, bindSession, clearSessions, start, stop,
    activeRun, streams, handoff, buildRunActivity, isRunning, cancel, resume,
  };
});
