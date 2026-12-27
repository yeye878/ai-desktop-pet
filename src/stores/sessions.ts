import { defineStore } from "pinia";
import { ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen, type Event as TauriEvent, type UnlistenFn } from "@tauri-apps/api/event";
import { compareSessions } from "../services/sessionLabels";

/** 控制台里的对话窗口槽位：主对话 + 四个内置 CLI agent 窗口。 */
export type ChatSlot = "main" | "claude" | "codex" | "dsh" | "opencode";
export type ChatSessionKind = "main" | "agent";

export interface ChatSession {
  id: string;
  title: string;
  kind: ChatSessionKind;
  slot: ChatSlot;
  agent_id: string;
  agent_name: string;
  agent_avatar: string;
  model: string;
  /** 模型所属渠道 provider id；空串 = 跟随本机渠道（v2 多渠道模型）。 */
  provider: string;
  /** 思考强度 id；空串 = 跟随本机默认。 */
  reasoning_effort: string;
  /** 本会话的本地 CLI 权限档位；空串 = 跟随默认（没有全局默认时跟随本机 CLI 配置）。 */
  permission: string;
  created_at: number;
  updated_at: number;
  message_count: number;
  preview: string;
}

export interface CreateSessionOptions {
  agentId?: string;
  model?: string;
  provider?: string;
  reasoningEffort?: string;
  permission?: string;
  title?: string;
  activate?: boolean;
}

export interface BindSessionPatch {
  agentId?: string;
  agentName?: string;
  agentAvatar?: string;
  model?: string;
  provider?: string;
  reasoningEffort?: string;
}

/** 四个 agent 窗口的默认内置角色 id（与后端 builtin_agents 对齐）。 */
export const SLOT_DEFAULT_AGENT: Record<Exclude<ChatSlot, "main">, string> = {
  claude: "builtin-claude",
  codex: "builtin-codex",
  dsh: "builtin-dsh",
  opencode: "builtin-opencode",
};

export const AGENT_SLOTS: Array<Exclude<ChatSlot, "main">> = ["claude", "codex", "dsh", "opencode"];

function sortSessions(items: ChatSession[]): ChatSession[] {
  return [...items].sort(compareSessions);
}

/**
 * 会话列表 store。主对话与四个 agent 窗口共用；后端 chat_sessions 是唯一事实来源。
 * 任何窗口的新建/改名/删除都会通过 chat-sessions-changed 事件同步到这里。
 */
export const useSessionsStore = defineStore("sessions", () => {
  const sessions = ref<ChatSession[]>([]);
  const activeMainId = ref("");
  const loading = ref(false);
  let loadVersion = 0;
  let syncEpoch = 0;
  let syncStarted = false;
  let syncPromise: Promise<void> | null = null;
  let unlisteners: UnlistenFn[] = [];
  let reloadTimer: ReturnType<typeof setTimeout> | null = null;

  function bySlot(slot: ChatSlot): ChatSession[] {
    return sortSessions(sessions.value.filter((session) => session.slot === slot));
  }

  function find(id: string | null | undefined): ChatSession | undefined {
    if (!id) return undefined;
    return sessions.value.find((session) => session.id === id);
  }

  function activeMain(): ChatSession | undefined {
    return find(activeMainId.value) ?? bySlot("main")[0];
  }

  function invalidatePendingLoad(reload = true) {
    if (!loading.value) return;
    loadVersion++;
    loading.value = false;
    if (reload) scheduleReload();
  }

  function upsert(session: ChatSession) {
    // 后端已确认的修改不能被修改前发起的列表查询回滚。
    invalidatePendingLoad();
    const index = sessions.value.findIndex((item) => item.id === session.id);
    if (index >= 0) sessions.value[index] = { ...sessions.value[index], ...session };
    else sessions.value.push(session);
  }

  async function load(): Promise<void> {
    const version = ++loadVersion;
    loading.value = true;
    try {
      const [list, active] = await Promise.all([
        invoke<ChatSession[]>("list_chat_sessions", {}),
        invoke<ChatSession | null>("get_active_chat_session").catch(() => null),
      ]);
      if (version !== loadVersion) return;
      sessions.value = sortSessions(Array.isArray(list) ? list : []);
      const activeId = active?.id && sessions.value.some((session) => session.id === active.id)
        ? active.id
        : (activeMainId.value && sessions.value.some((session) => session.id === activeMainId.value)
          ? activeMainId.value
          : bySlot("main")[0]?.id ?? "");
      activeMainId.value = activeId;
    } finally {
      if (version === loadVersion) loading.value = false;
    }
  }

  async function create(slot: ChatSlot, options: CreateSessionOptions = {}): Promise<ChatSession> {
    const session = await invoke<ChatSession>("create_chat_session", {
      slot,
      agentId: options.agentId ?? "",
      model: options.model ?? "",
      provider: options.provider ?? "",
      reasoningEffort: options.reasoningEffort ?? "",
      permission: options.permission ?? "",
      title: options.title ?? "",
      activate: options.activate ?? true,
    });
    upsert(session);
    if (session.slot === "main" && options.activate !== false) activeMainId.value = session.id;
    return session;
  }

  async function setActiveMain(id: string): Promise<ChatSession> {
    const session = await invoke<ChatSession>("set_active_chat_session", { id });
    activeMainId.value = session.id;
    upsert(session);
    return session;
  }

  async function rename(id: string, title: string): Promise<ChatSession> {
    const session = await invoke<ChatSession>("rename_chat_session", { id, title });
    upsert(session);
    return session;
  }

  async function remove(id: string): Promise<void> {
    const result = await invoke<{ active_main_session_id?: string }>("delete_chat_session", { id });
    invalidatePendingLoad();
    sessions.value = sessions.value.filter((session) => session.id !== id);
    if (typeof result?.active_main_session_id === "string") activeMainId.value = result.active_main_session_id;
    else if (activeMainId.value === id) activeMainId.value = bySlot("main")[0]?.id ?? "";
  }

  async function bind(id: string, patch: BindSessionPatch): Promise<ChatSession> {
    const session = await invoke<ChatSession>("set_chat_session_binding", {
      id,
      agentId: patch.agentId,
      agentName: patch.agentName,
      agentAvatar: patch.agentAvatar,
      model: patch.model,
      provider: patch.provider,
      reasoningEffort: patch.reasoningEffort,
    });
    upsert(session);
    return session;
  }

  /** 只改本会话的权限档位（不改全局设置）；空串 = 回到默认（没有全局默认时跟随本机 CLI 配置）。 */
  async function setPermission(id: string, permission: string): Promise<ChatSession> {
    const session = await invoke<ChatSession>("set_chat_session_permission", { id, permission });
    upsert(session);
    return session;
  }

  /** 首个用户消息落库后后端会改标题/预览，这里只是刷新列表，不阻塞发送。 */
  function scheduleReload(delay = 180) {
    if (reloadTimer !== null) clearTimeout(reloadTimer);
    reloadTimer = setTimeout(() => {
      reloadTimer = null;
      void load().catch((error) => console.error("刷新会话列表失败", error));
    }, delay);
  }

  function startSync(): Promise<void> {
    if (syncPromise) return syncPromise;
    if (syncStarted) return load();
    const epoch = ++syncEpoch;
    const request = registerSync(epoch).then(() => {
      if (epoch === syncEpoch) syncStarted = true;
    }).catch(error => {
      if (epoch === syncEpoch) stopSync();
      throw error;
    }).finally(() => {
      if (syncPromise === request) syncPromise = null;
    });
    syncPromise = request;
    return request;
  }

  async function registerSync(epoch: number) {
    const subscribe = async <T>(event: string, callback: (event: TauriEvent<T>) => void) => {
      if (epoch !== syncEpoch) return;
      const unlisten = await listen<T>(event, payload => {
        if (epoch === syncEpoch) callback(payload);
      });
      if (epoch !== syncEpoch) unlisten();
      else unlisteners.push(unlisten);
    };
    await subscribe("chat-sessions-changed", () => scheduleReload());
    await subscribe<{ session?: ChatSession }>("chat-session-changed", ({ payload }) => {
      if (payload?.session) {
        upsert(payload.session);
        if (payload.session.slot === "main") activeMainId.value = payload.session.id;
      }
      scheduleReload();
    });
    await subscribe("chat-history-cleared", () => scheduleReload(0));
    if (epoch === syncEpoch) await load();
  }

  function stopSync(): void {
    ++syncEpoch;
    syncPromise = null;
    syncStarted = false;
    invalidatePendingLoad(false);
    unlisteners.splice(0).forEach((unlisten) => unlisten());
    if (reloadTimer !== null) {
      clearTimeout(reloadTimer);
      reloadTimer = null;
    }
  }

  return {
    sessions,
    activeMainId,
    loading,
    load,
    bySlot,
    find,
    activeMain,
    create,
    setActiveMain,
    rename,
    remove,
    bind,
    setPermission,
    scheduleReload,
    startSync,
    stopSync,
  };
});