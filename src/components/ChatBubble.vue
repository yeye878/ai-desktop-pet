<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useChatStore, messageAgentFromPayload, type AiFinishedPayload, type FileAttachment, type Message, type MessageAgent } from "../stores/chat";
import { usePetStore } from "../stores/pet";
import { useSkillsStore, type Skill } from "../stores/skills";
import { useAgentsStore, type Agent } from "../stores/agents";
import { useSessionsStore } from "../stores/sessions";
import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow, type DragDropEvent } from "@tauri-apps/api/window";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { LogicalPosition, LogicalSize } from "@tauri-apps/api/dpi";
import type { UnlistenFn } from "@tauri-apps/api/event";
import BgCanvas from "./BgCanvas.vue";
import AgentActivity from "./AgentActivity.vue";
import SessionPermissionPicker from "./SessionPermissionPicker.vue";
import UserQuestion from "./UserQuestion.vue";
import { createInteractionSubmission, subscribePendingInteraction, type AskUserPayload } from "../services/pendingInteractions";
import { isNearBottom, legacyActivity, type AgentActivityTool } from "../services/agentActivity";
import { saveActivityPresentation } from "../services/agentActivityCache";
import { ArrowDown } from "@lucide/vue";
import AppIcon from "./AppIcon.vue";
import CollaborationBar from "./CollaborationBar.vue";
import OrchestrationModePicker from "./OrchestrationModePicker.vue";
import OrchestrationTaskCard from "./OrchestrationTaskCard.vue";
import OrchestrationDetailPanel from "./OrchestrationDetailPanel.vue";
import { useOrchestrationStore } from "../stores/orchestration";
import { subscribeCollaboration, type CollaborationReply, type CollaborationState } from "../services/collaboration";
import {
  SLASH_COMMANDS,
  slashCommandMatches,
  slashQueryFromInput,
  type SlashCommand,
} from "../services/slashCommands";
import {
  extractMentionNames,
  insertMentionAt,
  mentionQueryFromInput,
} from "../services/mentions";
import { renderMessageSegments, type MessageRenderSegment } from "../services/markdown";
import {
  DEFAULT_VOICE_SETTINGS,
  isSpeechRecognitionSupported,
  parseVoiceSettings,
  type VoiceSettings,
  type VoiceStatus,
} from "../services/voice";

const emit = defineEmits<{ close: [] }>();
const chat = useChatStore();
const pet = usePetStore();
const skillsStore = useSkillsStore();
const agentsStore = useAgentsStore();
const sessions = useSessionsStore();
const orchestration = useOrchestrationStore();
const isAdaptiveRunning = computed(
  () =>
    orchestration.mode === "adaptive" &&
    !!sessions.activeMainId &&
    orchestration.isRunning(sessions.activeMainId),
);

type ActiveTab = "chat" | "clipboard";
type ClipboardItem = {
  id: string | number;
  content: string;
  pinned: boolean;
  created_at: string | number;
};
type ChatHistoryItem = {
  id?: number;
  session_id?: string;
  role: string;
  content: string;
  thinking?: string | null;
  created_at?: string | number;
  quoted_role?: string | null;
  quoted_content?: string | null;
  agent_id?: string | null;
  agent_name?: string | null;
  agent_avatar?: string | null;
};
type ActiveChat = {
  message: string;
  thinking: string;
  started_at: string | number;
  session_id?: string | null;
};
/** 所有 AI / 协同事件都带 session_id，用于把事件路由到正确的会话窗口。 */
type SessionScopedPayload = {
  session_id?: string | null;
};
type AiThinkingPayload = SessionScopedPayload & {
  text?: string;
};
type AiErrorPayload = SessionScopedPayload & {
  message: string;
  thinking: string | null;
  aborted: boolean;
};
type AnswerDeltaPayload = SessionScopedPayload & {
  text: string;
};
type AiFinishedEventPayload = AiFinishedPayload & SessionScopedPayload;
type AiToolEventPayload = AgentActivityTool & SessionScopedPayload;
type ApiProfile = {
  id: string;
  name: string;
  api_key: string;
  base_url: string;
  model: string;
  confirm_enabled: boolean;
  thinking_depth: string;
  execution_mode: string;
  search_provider: string;
  auto_approved_tools: string[];
};
type SlashPickerItem =
  | {
      type: "skill";
      key: string;
      title: string;
      description: string;
      hint: string;
      skill: Skill;
    }
  | {
      type: "command";
      key: string;
      title: string;
      description: string;
      hint: string;
      command: SlashCommand;
    };

const ACTIVE_TAB_KEY = "ai-desktop-pet.active-chat-tab";
const currentWindow = getCurrentWindow();
const activeTab = ref<ActiveTab>(loadActiveTab());
const input = ref("");
const inputRef = ref<HTMLInputElement | null>(null);
const clipboardItems = ref<ClipboardItem[]>([]);
const clipboardSearch = ref("");
const chatBubbleRef = ref<HTMLDivElement | null>(null);
const messagesRef = ref<HTMLDivElement | null>(null);
const chatEndRef = ref<HTMLDivElement | null>(null);
const followingActivity = ref(true);
function trackChatScroll() {
  if (messagesRef.value) followingActivity.value = isNearBottom(messagesRef.value);
}
function jumpToLatest() {
  followingActivity.value = true;
  void scrollToBottomAfterRender();
}
const activeMessageMenuId = ref<number | null>(null);
const slashSelectedIndex = ref(0);
const mentionSelectedIndex = ref(0);
const isFileOver = ref(false);
const BG_KEY = "ai-desktop-pet.chat-bg";
const CUSTOM_BG_KEY = "ai-desktop-pet.chat-bg-custom";
const VOICE_SETTINGS_KEY = "voice_settings";
const chatBg = ref(localStorage.getItem(BG_KEY) || "none");
const customBgImage = ref(localStorage.getItem(CUSTOM_BG_KEY) || "");
const bgCanvasRef = ref<InstanceType<typeof BgCanvas> | null>(null);
const voiceStatus = ref<VoiceStatus>("idle");
const voiceInterimText = ref("");
const voiceError = ref("");
const voiceSettings = ref<VoiceSettings>({ ...DEFAULT_VOICE_SETTINGS });
let scrollFrame: number | null = null;
let scrollTimers: ReturnType<typeof setTimeout>[] = [];
let unlistenDragDrop: UnlistenFn | null = null;
let unlistenThinking: UnlistenFn | null = null;
let unlistenAnswerDelta: UnlistenFn | null = null;
let unlistenToolEvent: UnlistenFn | null = null;
let unlistenAiFinished: UnlistenFn | null = null;
let unlistenAiError: UnlistenFn | null = null;
let unlistenChatCleared: UnlistenFn | null = null;
let unlistenSessionChanged: UnlistenFn | null = null;
let unlistenSessionsChanged: UnlistenFn | null = null;
let sessionRefreshTimer: ReturnType<typeof setTimeout> | null = null;
let unlistenVoiceChanged: UnlistenFn | null = null;
let unlistenSyncMessage: UnlistenFn | null = null;
let unlistenApiConfigChanged: UnlistenFn | null = null;
let unlistenScheduledTaskTriggered: UnlistenFn | null = null;
let stopCollaboration: (() => void) | null = null;

interface ToolConfirmPayload {
  id: string;
  tool_name: string;
  arguments: string;
  summary?: string;
  command?: string | null;
  path?: string | null;
}
const pendingConfirm = ref<ToolConfirmPayload | null>(null);
const pendingQuestion = ref<AskUserPayload | null>(null);
const confirmSubmission = createInteractionSubmission(pendingConfirm, (id, value) => invoke("confirm_tool", { id, approved: value }));
const confirmSubmitting = computed(() => confirmSubmission.submittingId.value === pendingConfirm.value?.id);

/**
 * 消息正文按 Markdown 渲染（**粗体**、# 标题、- 列表、[链接](url)……）。
 * 渲染器按消息 id + 文本做缓存，流式刷新时不会重复解析同一段内容；
 * @提及 由渲染器输出 .bubble-mention 高亮，[QUOTE] 仍走微信式引用块。
 */
const renderedMessages = computed(() => {
  const map = new Map<number, MessageRenderSegment[]>();
  for (const message of chat.messages) {
    if (message.role !== "assistant" && message.role !== "user") continue;
    const raw = message.displayContent ?? message.content;
    map.set(
      message.id,
      renderMessageSegments(raw, {
        names: extractMentionNames(raw),
        mention: { htmlTag: '<span class="bubble-mention">' },
        cacheKey: "bubble:" + message.id,
      }),
    );
  }
  return map;
});
function renderedMessageSegments(message: Message): MessageRenderSegment[] {
  return renderedMessages.value.get(message.id) ?? [];
}
let stopToolConfirm: (() => void) | undefined;
let stopQuestion: (() => void) | undefined;
function questionAnswered(id: string) {
  if (pendingQuestion.value?.id === id) pendingQuestion.value = null;
}

interface PendingFile {
  id: string;
  path: string;
  name: string;
  size: number;
  extension: string;
  isImage: boolean;
  isDir: boolean;
  previewUrl: string;
  status: "loading" | "ready" | "error";
  errorMessage?: string;
}
interface RustFileMetadata {
  path: string;
  name: string;
  size: number;
  extension: string;
  exists: boolean;
  is_file: boolean;
  is_dir: boolean;
}
const IMAGE_EXTENSIONS = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];
const MAX_FILE_SIZE = 50 * 1024 * 1024;
const MAX_FILES = 5;
const pendingFiles = ref<PendingFile[]>([]);
const fileValidationError = ref("");
let fileErrorTimer: ReturnType<typeof setTimeout> | null = null;

const thinkingContent = ref("");
const streamingAnswer = ref("");
const isThinkingCollapsed = ref(true);
const backendType = ref("claude_code");
const currentApiProfile = ref<ApiProfile | null>(null);
const apiProfiles = ref<ApiProfile[]>([]);
const activeApiProfileId = ref("");
const userAvatar = computed(() => {
  return pet.userAvatar.trim();
});
const voiceButtonTitle = computed(() => {
  if (!voiceSettings.value.enabled) return "语音交互已关闭";
  if (!isSpeechRecognitionSupported()) return "当前 WebView 不支持语音识别";
  return voiceStatus.value === "speaking" ? "打开语音面板" : "打开语音输入";
});
const filteredClipboardItems = computed(() => {
  const keyword = clipboardSearch.value.trim().toLowerCase();
  const items = keyword
    ? clipboardItems.value.filter((item) => item.content.toLowerCase().includes(keyword))
    : clipboardItems.value;

  return [...items].sort((a, b) => {
    if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
    return getClipboardTime(b.created_at) - getClipboardTime(a.created_at);
  });
});
const slashQuery = computed(() => {
  if (activeTab.value === "chat" && chat.isLoading) return null;
  return slashQueryFromInput(input.value);
});
const slashItems = computed<SlashPickerItem[]>(() => {
  const query = slashQuery.value;
  if (query === null) return [];

  const skillItems: SlashPickerItem[] =
    activeTab.value === "chat"
      ? skillsStore.skills
          .filter((skill) => skillMatchesSlashQuery(skill, query))
          .map((skill) => ({
            type: "skill",
            key: `skill:${skill.id}`,
            title: skill.name || "(未命名技能)",
            description: skill.description || "激活这个 skill 并继续输入你的需求",
            hint: skill.is_active ? "已激活" : "/skill",
            skill,
          }))
      : [];

  const commandItems: SlashPickerItem[] = SLASH_COMMANDS
    .filter((command) => slashCommandMatches(command, query, "pet"))
    .map((command) => ({
      type: "command",
      key: `command:${command.id}`,
      title: command.title,
      description: command.description,
      hint: command.trigger,
      command,
    }));

  return [...skillItems, ...commandItems].slice(0, 10);
});
const showSlashMenu = computed(() => slashQuery.value !== null && slashItems.value.length > 0);

// === @ 提及智能体 ===
const mentionQuery = computed(() => {
  if (activeTab.value !== "chat" || chat.isLoading) return null;
  return mentionQueryFromInput(input.value);
});
const mentionItems = computed<Agent[]>(() => {
  const query = mentionQuery.value;
  if (query === null) return [];
  const q = query.query.toLowerCase();
  return agentsStore.agents
    .filter((agent) => {
      if (!q) return true;
      if (q === "cc" && agent.id === "builtin-claude") return agentsStore.findByName(query.query)?.id === agent.id;
      return [agent.name, agent.description].some((v) => v.toLowerCase().includes(q));
    })
    .slice(0, 8);
});
const showMentionMenu = computed(
  () => mentionQuery.value !== null && mentionItems.value.length > 0,
);

/** 用户消息里被 @ 的智能体名字（用于发送时传给后端） */
function petMentionNames(text: string): string[] {
  return extractMentionNames(text).filter((name) => agentsStore.findByName(name));
}

// Loading 超时保底机制
let loadingTimeout: ReturnType<typeof setTimeout> | null = null;
function resetLoadingTimeout() {
  if (loadingTimeout) clearTimeout(loadingTimeout);
  loadingTimeout = setTimeout(() => {
    if (chat.collaboration?.status === "running") return;
    if (pendingConfirm.value || pendingQuestion.value || chat.activity.items.some((item) => item.kind === "tool" && ["running", "waiting"].includes(item.tool.status))) {
      resetLoadingTimeout();
      return;
    }
    if (chat.isLoading) {
      chat.isLoading = false;
      appendAssistantOnce("⚠️ 响应超时，请重试", thinkingContent.value || undefined, undefined, "failed");
      thinkingContent.value = "";
      streamingAnswer.value = "";
      isThinkingCollapsed.value = true;
      pendingConfirm.value = null;
      pet.setState("confused");
    }
  }, 90000); // 90 秒超时
}
function clearLoadingTimeout() {
  if (loadingTimeout) {
    clearTimeout(loadingTimeout);
    loadingTimeout = null;
  }
}

onMounted(async () => {
  stopToolConfirm = subscribePendingInteraction("tool", pendingConfirm);
  stopQuestion = subscribePendingInteraction("question", pendingQuestion);
  // 协同事件也带 session_id：只把当前活跃主会话的状态/回复写入 chat store，
  // 避免别的会话（或 agent 窗口）的协同事件污染浮动聊天窗。
  const sessionScopedChat = {
    get collaboration() {
      return chat.collaboration;
    },
    receiveCollaborationState(state: CollaborationState) {
      if (!isActiveMainSessionEvent(state as CollaborationState & SessionScopedPayload)) return false;
      return chat.receiveCollaborationState(state);
    },
    receiveCollaborationReply(reply: CollaborationReply) {
      if (!isActiveMainSessionEvent(reply as CollaborationReply & SessionScopedPayload)) return false;
      return chat.receiveCollaborationReply(reply);
    },
  } as unknown as ReturnType<typeof useChatStore>;
  stopCollaboration = subscribeCollaboration(sessionScopedChat, () => {
    thinkingContent.value = "";
    streamingAnswer.value = "";
    pendingConfirm.value = null;
    void scrollToBottomAfterRender();
  }, (status, newTurn) => {
    if (newTurn || status.status !== "running") {
      thinkingContent.value = "";
      streamingAnswer.value = "";
      if (status.status !== "running") {
        pendingConfirm.value = null;
        pendingQuestion.value = null;
      }
    }
    if (status.status === "running") resetLoadingTimeout();
    else { clearLoadingTimeout(); pet.setState("idle"); }
  });
  void agentsStore.startSync().catch((error) => console.error("加载智能体失败", error));
  void sessions.startSync().catch((error) => console.error("加载会话失败", error));
  void orchestration.start().then(() => orchestration.bindSession(sessions.activeMainId));
  watch(() => sessions.activeMainId, (id) => {
    if (id) void orchestration.bindSession(id);
  });
  watch(
    () => [
      sessions.activeMainId ? orchestration.activeBySession[sessions.activeMainId] : undefined,
      sessions.activeMainId ? orchestration.activeRun(sessions.activeMainId)?.state : undefined,
    ],
    ([runId]) => {
      if (runId && orchestration.mode === "adaptive" && chat.isLoading) {
        clearLoadingTimeout();
        chat.isLoading = false;
        isThinkingCollapsed.value = true;
        pet.setState("idle");
      }
    },
  );
  unlistenDragDrop = await currentWindow.onDragDropEvent((event) => {
    handleDragDropEvent(event.payload);
  });

  unlistenThinking = await listen<AiThinkingPayload | string>("ai-thinking", (event) => {
    const payload = typeof event.payload === "string" ? { text: event.payload } : event.payload;
    if (!isActiveMainSessionEvent(payload)) return;
    const text = payload?.text ?? "";
    if (!text) return;
    chat.isLoading = true;
    resetLoadingTimeout(); // 重置超时
    thinkingContent.value += text;
    chat.activity.appendThinking(text);
    scrollToBottomAfterRender();
  });

  unlistenAnswerDelta = await listen<AnswerDeltaPayload>("ai-answer-delta", (event) => {
    if (!isActiveMainSessionEvent(event.payload)) return;
    if (!event.payload?.text) return;
    chat.isLoading = true;
    resetLoadingTimeout(); // 重置超时
    streamingAnswer.value += event.payload.text;
    chat.activity.appendText(event.payload.text);
    scrollToBottomAfterRender();
  });

  unlistenAiFinished = await listen<AiFinishedEventPayload>("ai-finished", (event) => {
    if (!isActiveMainSessionEvent(event.payload)) return;
    clearLoadingTimeout(); // 清除超时
    const replyAgent = messageAgentFromPayload(event.payload);
    appendAssistantOnce(event.payload.text, event.payload.thinking ?? undefined, replyAgent);
    chat.isLoading = false;
    thinkingContent.value = "";
    streamingAnswer.value = "";
    isThinkingCollapsed.value = true;
    pendingConfirm.value = null;
    pet.setState("speaking");
    pet.updateMood({ happiness: 0.05 });

    setTimeout(() => {
      if (pet.state === "speaking") pet.setState("idle");
    }, 3000);
  });

  unlistenAiError = await listen<AiErrorPayload>("ai-error", (event) => {
    if (!isActiveMainSessionEvent(event.payload)) return;
    clearLoadingTimeout(); // 清除超时
    // 区分可恢复中断和致命错误
    const hadContent = !!streamingAnswer.value || !!thinkingContent.value;
    let text: string;
    if (event.payload.aborted) {
      text = "已中止";
    } else if (hadContent) {
      // 有部分内容时，显示警告而非错误
      text = `⚠️ ${event.payload.message}`;
    } else {
      text = `出错了: ${event.payload.message}`;
    }
    appendAssistantOnce(text, event.payload.thinking ?? (thinkingContent.value || undefined), undefined, event.payload.aborted ? "aborted" : "failed");
    chat.isLoading = false;
    thinkingContent.value = "";
    streamingAnswer.value = "";
    isThinkingCollapsed.value = true;
    pendingConfirm.value = null;
    // 有部分内容时保持 idle，无内容时才 confused
    pet.setState(event.payload.aborted ? "idle" : (hadContent ? "idle" : "confused"));
  });

  unlistenChatCleared = await listen("chat-history-cleared", () => {
    resetChatUi();
    orchestration.clearSessions();
  });

  // 活跃主会话切换 / 会话列表变化（新建、改名、删除、首条消息生成标题）后刷新历史。
  unlistenSessionChanged = await listen<{ session?: { id?: string; slot?: string } }>("chat-session-changed", () => {
    scheduleHistoryRefresh();
  });
  unlistenSessionsChanged = await listen("chat-sessions-changed", () => {
    scheduleHistoryRefresh();
  });

  unlistenSyncMessage = await listen<any>("sync-chat-message", (event) => {
    const payload = event.payload;
    if (!isActiveMainSessionEvent(payload)) return;
    const last = chat.messages[chat.messages.length - 1];
    if (last && last.role === payload.role && last.content === payload.content) {
      return;
    }
    const syncAgent: MessageAgent | null = payload.agent?.name
      ? { id: payload.agent.id || undefined, name: payload.agent.name, avatar: payload.agent.avatar || undefined }
      : null;
    const orchActivity =
      payload.role === "assistant" && payload.orchestration_run_id
        ? orchestration.buildRunActivity(payload.orchestration_run_id, payload.content)
        : [];
    const added = chat.addMessage(
      payload.role,
      payload.content,
      payload.thinking || undefined,
      payload.files ?? payload.fileAttachments,
      undefined,
      undefined,
      syncAgent,
    );
    if (orchActivity.length) {
      added.activity = orchActivity;
      added.displayContent = payload.content;
      try {
        saveActivityPresentation(globalThis.localStorage, {
          session_id: payload.session_id || sessions.activeMainId,
          content: added.content,
          thinking: added.thinking,
          timestamp: added.timestamp,
          agent: added.agent ?? null,
          activity: orchActivity,
          displayContent: payload.content,
        });
      } catch { /* ignore */ }
    }
    if (payload.role === "user" && orchestration.mode !== "adaptive") {
      chat.isLoading = true;
      chat.activity.reset();
      followingActivity.value = true;
      pendingConfirm.value = null;  // Clear any pending tool confirmation
      thinkingContent.value = "";
      streamingAnswer.value = "";
      isThinkingCollapsed.value = false;
      pet.setState("thinking");
    }
  });

  unlistenToolEvent = await listen<AiToolEventPayload>("ai-tool-event", (event) => {
    if (!isActiveMainSessionEvent(event.payload)) return;
    chat.isLoading = true;
    resetLoadingTimeout();
    chat.activity.upsertTool(event.payload);
    void scrollToBottomAfterRender();
  });

  unlistenScheduledTaskTriggered = await listen<{ message: string }>("scheduled-task-triggered", () => {
    pet.setState("happy");
    scrollToBottomAfterRender();
    setTimeout(() => {
      if (pet.state === "happy") pet.setState("idle");
    }, 2600);
  });

  try {
    void skillsStore.load().catch(() => {});
    await loadVoiceSettings();
    await loadApiState();
    await refreshChatState();
    if (!pet.userAvatar) {
      pet.userAvatar = await invoke<string>("get_user_avatar");
    }
    await refreshClipboardItems();
  } catch {
    // Ignore initialization failures; the chat can still open.
  }

  window.addEventListener("storage", handleStorageChange);
  window.addEventListener("voice-settings-changed", handleVoiceSettingsChanged);
  unlistenVoiceChanged = await listen("voice-settings-changed", () => {
    void loadVoiceSettings();
  });
  unlistenApiConfigChanged = await listen("api-config-changed", () => {
    void loadApiState();
  });
  await scrollToBottomAfterRender();
});

onBeforeUnmount(() => {
  historyRefreshVersion++;
  clearLoadingTimeout();
  unlistenToolEvent?.();
  stopCollaboration?.();
  agentsStore.stopSync();
  sessions.stopSync();
  if (sessionRefreshTimer !== null) {
    clearTimeout(sessionRefreshTimer);
    sessionRefreshTimer = null;
  }
  pendingConfirm.value = null;
  if (scrollFrame !== null) {
    cancelAnimationFrame(scrollFrame);
    scrollFrame = null;
  }
  scrollTimers.forEach(clearTimeout);
  scrollTimers = [];
  if (unlistenDragDrop) {
    unlistenDragDrop();
    unlistenDragDrop = null;
  }
  if (unlistenThinking) {
    unlistenThinking();
    unlistenThinking = null;
  }
  if (unlistenAnswerDelta) {
    unlistenAnswerDelta();
    unlistenAnswerDelta = null;
  }
  if (unlistenAiFinished) {
    unlistenAiFinished();
    unlistenAiFinished = null;
  }
  if (unlistenAiError) {
    unlistenAiError();
    unlistenAiError = null;
  }
  stopToolConfirm?.();
  stopQuestion?.();
  if (unlistenChatCleared) {
    unlistenChatCleared();
    unlistenChatCleared = null;
  }
  if (unlistenSessionChanged) {
    unlistenSessionChanged();
    unlistenSessionChanged = null;
  }
  if (unlistenSessionsChanged) {
    unlistenSessionsChanged();
    unlistenSessionsChanged = null;
  }
  if (unlistenSyncMessage) {
    unlistenSyncMessage();
    unlistenSyncMessage = null;
  }
  if (unlistenVoiceChanged) {
    unlistenVoiceChanged();
    unlistenVoiceChanged = null;
  }
  if (unlistenApiConfigChanged) {
    unlistenApiConfigChanged();
    unlistenApiConfigChanged = null;
  }
  if (unlistenScheduledTaskTriggered) {
    unlistenScheduledTaskTriggered();
    unlistenScheduledTaskTriggered = null;
  }
  if (fileErrorTimer) {
    clearTimeout(fileErrorTimer);
    fileErrorTimer = null;
  }
  window.removeEventListener("storage", handleStorageChange);
  window.removeEventListener("voice-settings-changed", handleVoiceSettingsChanged);
});

watch(chatBg, () => {
  bgCanvasRef.value?.clearPointer();
});

function handleStorageChange(e: StorageEvent) {
  if (e.key === BG_KEY) {
    chatBg.value = e.newValue || "none";
  } else if (e.key === CUSTOM_BG_KEY) {
    customBgImage.value = e.newValue || "";
  }
}

function handleVoiceSettingsChanged() {
  void loadVoiceSettings();
}


watch(
  () => [
    activeTab.value,
    chat.messages.length,
    chat.isLoading,
    clipboardItems.value.length,
    clipboardSearch.value,
  ],
  () => {
    scrollToBottomAfterRender();
  },
  { flush: "post" },
);

watch(
  () => [slashQuery.value, slashItems.value.length],
  () => {
    slashSelectedIndex.value = 0;
  },
);

watch(
  () => [mentionQuery.value?.query ?? "", mentionItems.value.length],
  () => {
    mentionSelectedIndex.value = 0;
  },
);

async function sendMessage() {
  const text = input.value.trim();
  const files = [...pendingFiles.value];

  if (!text && files.length === 0) return;

  if (activeTab.value === "clipboard") {
    await saveClipboardText(text);
    return;
  }
  if (chat.isLoading || isAdaptiveRunning.value) return;
  closeMessageMenu();

  const fullMessage = buildMessageWithFiles(text, files);

  const fileAttachments: FileAttachment[] | undefined =
    files.length > 0
      ? files.map((f) => ({ name: f.name, isImage: f.isImage, extension: f.extension, isDir: f.isDir }))
      : undefined;
  const aiAttachments =
    files.length > 0
      ? files.map((f) => ({
          path: f.path,
          name: f.name,
          size: f.size,
          extension: f.extension,
          isImage: f.isImage,
        }))
      : [];

  const displayText = text || "(已发送文件)";
  chat.addMessage("user", displayText, undefined, fileAttachments);

  // Broadcast user message to other windows (like the dashboard)
  await currentWindow.emit("sync-chat-message", {
    role: "user",
    content: displayText,
    fileAttachments: fileAttachments,
    session_id: sessions.activeMainId || undefined,
  });

  input.value = "";
  clearPendingFiles();
  chat.collaboration = null;
  chat.activity.reset();
  followingActivity.value = true;
  if (orchestration.mode !== "adaptive") {
    chat.isLoading = true;
    resetLoadingTimeout(); // 启动超时保底
    pet.setState("thinking");
  }
  pendingConfirm.value = null;  // Clear any pending tool confirmation
  thinkingContent.value = "";
  isThinkingCollapsed.value = false;

  await nextTick();
  scrollToBottom();

  try {
    const sendArgs: Record<string, unknown> = {
      message: fullMessage,
      attachments: aiAttachments,
      mentionAgents: petMentionNames(text),
      collaborationEnabled: chat.collaborationEnabled,
    };
    if (sessions.activeMainId) sendArgs.sessionId = sessions.activeMainId;
    const result = await invoke<{ started: boolean; orchestrated?: boolean }>("send_to_ai", sendArgs);
    if (result?.orchestrated) {
      chat.isLoading = false;
      clearLoadingTimeout();
      isThinkingCollapsed.value = true;
      if (sessions.activeMainId) void orchestration.bindSession(sessions.activeMainId);
      pet.setState("idle");
    }
  } catch (err) {
    chat.isLoading = false;
    isThinkingCollapsed.value = true;
    chat.addMessage("assistant", `出错了: ${err}`);
    pet.setState("confused");
  }
}

function skillMatchesSlashQuery(skill: Skill, query: string): boolean {
  if (!query) return true;
  const haystack = [
    skill.name,
    skill.description,
    skill.id,
    ...skill.keywords,
  ].join(" ").toLowerCase();
  return haystack.includes(query);
}

function moveSlashSelection(delta: number) {
  const total = slashItems.value.length;
  if (total === 0) return;
  slashSelectedIndex.value = (slashSelectedIndex.value + delta + total) % total;
}

async function chooseSlashItem(item = slashItems.value[slashSelectedIndex.value]) {
  if (!item) return;
  if (item.type === "skill") {
    await activateSlashSkill(item.skill);
  } else {
    await runSlashCommand(item.command);
  }
}

async function activateSlashSkill(skill: Skill) {
  try {
    await skillsStore.setActive(skill.id);
    input.value = `请使用「${skill.name || "这个"}」技能：`;
    slashSelectedIndex.value = 0;
    pet.updateMood({ happiness: 0.02 });
    await nextTick();
    inputRef.value?.focus();
  } catch (err) {
    appendAssistantOnce(`切换技能失败：${err}`);
    pet.setState("confused");
  }
}

async function runSlashCommand(command: SlashCommand) {
  input.value = "";
  slashSelectedIndex.value = 0;

  switch (command.id) {
    case "clear-skill":
      try {
        await skillsStore.setActive(null);
        appendAssistantOnce("已清除当前激活的 skill。");
      } catch (err) {
        appendAssistantOnce(`清除技能失败：${err}`);
      }
      break;
    case "new-chat":
      await startNewConversation();
      break;
    case "clear-chat":
      await clearChat();
      break;
    case "skills":
      await openSkillsSettingsPanel();
      break;
    case "chat":
      switchTab("chat");
      break;
    case "clipboard":
      switchTab("clipboard");
      break;
  }

  await nextTick();
  inputRef.value?.focus();
}

async function openSkillsSettingsPanel() {
  const size = new LogicalSize(380, 460);
  const pos = await currentWindow.outerPosition().catch(() => null);
  const scale = await currentWindow.scaleFactor().catch(() => window.devicePixelRatio || 1);
  const x = pos ? Math.round(pos.x / scale + 16) : 220;
  const y = pos ? Math.round(pos.y / scale) : 180;
  const position = new LogicalPosition(x, y);
  const existing = await WebviewWindow.getByLabel("settings");

  if (existing) {
    await existing.setSize(size);
    await existing.setPosition(position);
    await existing.setAlwaysOnTop(true);
    await existing.show();
    await existing.setFocus();
    await existing.emit("switch-tab", "system");
    return;
  }

  const baseUrl = window.location.href.split("#")[0].split("?")[0];
  new WebviewWindow("settings", {
    url: `${baseUrl}?window=settings&tab=system`,
    x: position.x,
    y: position.y,
    width: size.width,
    height: size.height,
    title: "AI Desktop Pet Settings",
    transparent: true,
    decorations: false,
    alwaysOnTop: true,
    resizable: false,
    skipTaskbar: true,
    shadow: false,
    focus: true,
    parent: "pet",
  });
}

function openMessageMenu(msg: Message) {
  activeMessageMenuId.value = activeMessageMenuId.value === msg.id ? null : msg.id;
}

function closeMessageMenu() {
  activeMessageMenuId.value = null;
}

async function copyMessage(msg: Message) {
  try {
    await navigator.clipboard.writeText(msg.content);
    pet.updateMood({ happiness: 0.01 });
  } catch (err) {
    appendAssistantOnce(`复制失败: ${err}`);
  } finally {
    closeMessageMenu();
  }
}

async function resendMessage(msg: Message) {
  const text = msg.content.trim();
  if (!text || chat.isLoading || isAdaptiveRunning.value) return;
  closeMessageMenu();
  activeTab.value = "chat";
  localStorage.setItem(ACTIVE_TAB_KEY, "chat");
  input.value = text;
  await nextTick();
  await sendMessage();
}

async function toggleVoiceInput() {
  const mainWindow = await WebviewWindow.getByLabel("main");
  await (mainWindow ?? currentWindow).emit("open-voice-panel");
}

async function abortAi() {
  const targetSessionId = sessions.activeMainId || undefined;
  clearLoadingTimeout();
  if (chat.isLoading) appendAssistantOnce("已中止", thinkingContent.value || undefined, undefined, "aborted");
  chat.isLoading = false;
  thinkingContent.value = "";
  streamingAnswer.value = "";
  pendingConfirm.value = null;  // Clear pending tool confirmation on abort
  pendingQuestion.value = null;
  try {
    await invoke("abort_ai", { sessionId: targetSessionId });
  } catch {
    // Ignore abort failures.
  }
}

async function handleToolConfirm(approved: boolean) {
  await confirmSubmission.submit(approved);
}

async function loadVoiceSettings() {
  try {
    voiceSettings.value = parseVoiceSettings(await invoke<string>("get_setting_value", {
      key: VOICE_SETTINGS_KEY,
    }));
  } catch {
    voiceSettings.value = { ...DEFAULT_VOICE_SETTINGS };
  }
}

async function loadApiState() {
  try {
    backendType.value = await invoke<string>("get_backend_type");
    const config = await invoke<ApiProfile>("get_api_config");
    currentApiProfile.value = config;
    const result = await invoke<{ active_id: string; profiles: ApiProfile[] }>("list_api_profiles");
    apiProfiles.value = result.profiles || [];
    activeApiProfileId.value = result.active_id || config.id || "";
  } catch {
    apiProfiles.value = [];
  }
}

async function refreshClipboardItems() {
  clipboardItems.value = normalizeClipboardItems(
    await invoke<Array<ClipboardItem | string>>("get_clipboard_items"),
  );
}

/**
 * 事件归属判断：payload 带 session_id 时只处理当前活跃主会话的事件；
 * 老后端/预览夹具缺省 session_id 时保持旧行为（兼容）。
 */
function isActiveMainSessionEvent(payload: SessionScopedPayload | null | undefined): boolean {
  const sessionId = payload?.session_id;
  if (!sessionId) return true;
  const activeId = sessions.activeMainId;
  return !activeId || sessionId === activeId;
}

/** 会话列表/活跃会话变化后稍等再刷新，让 sessions store 先完成 activeMainId 更新。 */
function scheduleHistoryRefresh(delay = 140) {
  if (sessionRefreshTimer !== null) clearTimeout(sessionRefreshTimer);
  sessionRefreshTimer = setTimeout(() => {
    sessionRefreshTimer = null;
    void refreshChatState().catch((error) => console.error("刷新会话历史失败", error));
  }, delay);
}

function sessionMessageKey(message: Message): string {
  return [message.session_id || "", message.role, message.content, message.thinking || "", message.agent?.id || message.agent?.name || ""].join("\u0000");
}

let historyRefreshVersion = 0;

async function refreshChatState() {
  const version = ++historyRefreshVersion;
  if (!sessions.activeMainId) {
    try {
      await sessions.load();
    } catch (error) {
      console.error("加载会话列表失败", error);
    }
  }
  if (version !== historyRefreshVersion) return;
  const sessionId = sessions.activeMainId;
  const historyArgs = sessionId ? { sessionId } : {};
  const [history, active] = await Promise.all([
    invoke<ChatHistoryItem[]>("get_chat_history", historyArgs),
    invoke<ActiveChat | null>("get_active_chat", historyArgs),
  ]);

  if (version !== historyRefreshVersion || sessionId !== sessions.activeMainId) return;

  // 会话列表刷新会重建消息数组；把仍在内存里的工具轨迹/展示片段按内容合并回去，
  // 避免刚结束的回合因为一次 reload 丢掉思考与工具过程（数据库不存这些展示数据）。
  const previousMessages = new Map<string, Message[]>();
  for (const message of chat.messages) {
    if ((message.session_id || "") !== (sessionId || "")) continue;
    const key = sessionMessageKey(message);
    const group = previousMessages.get(key) ?? [];
    group.push(message);
    previousMessages.set(key, group);
  }

  chat.setMessages(history.map(normalizeChatHistoryItem), sessionId);

  for (const message of chat.messages) {
    if (message.activity?.length) continue;
    const candidates = previousMessages.get(sessionMessageKey(message)) ?? [];
    // 同一句回复可以多次出现；只复用时间相近的一条，且最多使用一次。
    const index = candidates.reduce((best, candidate, i) => {
      const delta = Math.abs(candidate.timestamp - message.timestamp);
      return delta <= 3000 && (best < 0 || delta < Math.abs(candidates[best].timestamp - message.timestamp)) ? i : best;
    }, -1);
    if (index < 0) continue;
    const [previous] = candidates.splice(index, 1);
    if (previous.activity?.length) message.activity = previous.activity;
    if (previous.toolEvents?.length) message.toolEvents = previous.toolEvents;
    if (previous.displayContent) message.displayContent = previous.displayContent;
  }

  const activeForCurrentSession = active && (!active.session_id || !sessionId || active.session_id === sessionId)
    ? active
    : null;

  if (activeForCurrentSession) {
    if (!chat.messages.some((msg) => msg.role === "user" && msg.content === activeForCurrentSession.message)) {
      chat.addMessage("user", activeForCurrentSession.message);
    }
    chat.isLoading = true;
    thinkingContent.value = activeForCurrentSession.thinking || "";
    chat.activity.reset();
    chat.activity.items.push(...legacyActivity(activeForCurrentSession.thinking));
    isThinkingCollapsed.value = false;
    pet.setState("thinking");
  } else {
    chat.isLoading = false;
    thinkingContent.value = "";
    chat.activity.reset();
    isThinkingCollapsed.value = true;
  }

  await scrollToBottomAfterRender();
}

function normalizeChatHistoryItem(item: ChatHistoryItem) {
  return {
    session_id: item.session_id,
    role: item.role === "assistant" ? "assistant" as const : "user" as const,
    content: item.content,
    thinking: item.thinking || undefined,
    timestamp: getChatTime(item.created_at),
    quote: item.quoted_content
      ? {
          role: item.quoted_role === "assistant" ? "assistant" as const : "user" as const,
          content: item.quoted_content,
        }
      : undefined,
    agent: item.agent_name
      ? {
          id: item.agent_id || undefined,
          name: item.agent_name,
          avatar: item.agent_avatar || undefined,
        }
      : undefined,
  };
}

function appendAssistantOnce(content: string, thinking?: string, agent?: MessageAgent | null, reason: "completed" | "failed" | "aborted" = "completed") {
  const last = chat.messages[chat.messages.length - 1];
  if (last?.role === "assistant" && last.content === content) return;
  const message = chat.addMessage("assistant", content, thinking, undefined, undefined, undefined, agent);
  chat.captureActivity(message, reason);
  scrollToBottomAfterRender();
}

async function saveClipboardText(text: string) {
  try {
    await invoke("save_clipboard_item", { content: text });
    await refreshClipboardItems();
    input.value = "";
    pet.updateMood({ happiness: 0.02 });
    await scrollToBottomAfterRender();
  } catch (err) {
    chat.addMessage("assistant", `剪切板保存失败: ${err}`);
    activeTab.value = "chat";
    pet.setState("confused");
  }
}

async function copyClipboardItem(item: ClipboardItem) {
  try {
    await navigator.clipboard.writeText(item.content);
    pet.updateMood({ happiness: 0.01 });
  } catch (err) {
    chat.addMessage("assistant", `剪切板复制失败: ${err}`);
    activeTab.value = "chat";
  }
}

async function deleteClipboardItem(item: ClipboardItem) {
  try {
    await invoke("delete_clipboard_item", { id: item.id });
    clipboardItems.value = clipboardItems.value.filter((current) => current.id !== item.id);
  } catch (err) {
    chat.addMessage("assistant", `剪切板删除失败: ${err}`);
    activeTab.value = "chat";
  }
}

async function toggleClipboardPinned(item: ClipboardItem) {
  const pinned = !item.pinned;
  try {
    await invoke("set_clipboard_item_pinned", { id: item.id, pinned });
    clipboardItems.value = clipboardItems.value.map((current) =>
      current.id === item.id ? { ...current, pinned } : current,
    );
  } catch (err) {
    chat.addMessage("assistant", `剪切板置顶失败: ${err}`);
    activeTab.value = "chat";
  }
}

async function clearClipboard() {
  if (clipboardItems.value.length === 0) return;
  const confirmed = window.confirm("确定要清空全部剪切板暂存内容吗？此操作不可撤销。");
  if (!confirmed) return;

  try {
    await invoke("clear_clipboard_items");
    clipboardItems.value = [];
    clipboardSearch.value = "";
  } catch (err) {
    chat.addMessage("assistant", `剪切板清空失败: ${err}`);
    activeTab.value = "chat";
  }
}

function resetChatUi() {
  chat.clearMessages();
  chat.isLoading = false;
  thinkingContent.value = "";
  streamingAnswer.value = "";
  isThinkingCollapsed.value = true;
  pendingConfirm.value = null;
  pendingQuestion.value = null;
}

async function startNewConversation() {
  try {
    await invoke("start_new_conversation");
    // 新会话由后端创建并设为活跃主会话；刷新列表后载入该会话（通常为空）的历史。
    await sessions.load();
    chat.isLoading = false;
    chat.activity.reset();
    thinkingContent.value = "";
    streamingAnswer.value = "";
    isThinkingCollapsed.value = true;
    pendingConfirm.value = null;
    pendingQuestion.value = null;
    await refreshChatState();
    await scrollToBottomAfterRender();
  } catch (err) {
    chat.addMessage("assistant", `新对话创建失败: ${err}`);
  }
}

async function clearChat() {
  const confirmed = window.confirm("确定要清空所有聊天记录吗？此操作不可撤销。");
  if (!confirmed) return;

  try {
    await invoke("clear_chat_history");
    resetChatUi();
    await currentWindow.emit("chat-history-cleared");
  } catch (err) {
    chat.addMessage("assistant", `对话清空失败: ${err}`);
  }
}

function scrollToBottom() {
  const container = messagesRef.value;
  if (!container) return;

  if (activeTab.value === "chat") {
    if (!followingActivity.value) return;
    container.scrollTop = container.scrollHeight;
    chatEndRef.value?.scrollIntoView({ block: "end" });
  } else {
    container.scrollTop = 0;
  }
}

function handleDragDropEvent(event: DragDropEvent) {
  if (event.type === "enter" || event.type === "over") {
    isFileOver.value = isPositionInsideBubble(event.position);
    return;
  }
  isFileOver.value = false;
  if (event.type === "drop" && event.paths.length > 0 && isPositionInsideBubble(event.position)) {
    void addToPendingFiles(event.paths);
  }
}

function isPositionInsideBubble(position: { x: number; y: number }) {
  const rect = chatBubbleRef.value?.getBoundingClientRect();
  if (!rect) return false;
  const scale = window.devicePixelRatio || 1;
  const x = position.x / scale;
  const y = position.y / scale;
  return x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
}

function showFileError(msg: string) {
  fileValidationError.value = msg;
  if (fileErrorTimer) clearTimeout(fileErrorTimer);
  fileErrorTimer = setTimeout(() => {
    fileValidationError.value = "";
  }, 3000);
}

async function addToPendingFiles(paths: string[]) {
  if (fileErrorTimer) clearTimeout(fileErrorTimer);
  fileValidationError.value = "";

  const hasLnk = paths.some(p => p.toLowerCase().endsWith(".lnk"));
  if (hasLnk) {
    for (const p of paths) {
      if (p.toLowerCase().endsWith(".lnk")) {
        try {
          const res = await invoke<{ name: string; path: string }>("register_shortcut_file", { path: p });
          const successMsg = `已自动记住应用「${res.name}」的启动路径：\n\`${res.path}\`\n\n下次你可以对我说：“打开 ${res.name}”啦！`;

          chat.addMessage("assistant", successMsg);
          await currentWindow.emit("sync-chat-message", {
            role: "assistant",
            content: successMsg,
            session_id: sessions.activeMainId || undefined,
          });

          try {
            await invoke("set_pet_state", { newState: "happy" });
          } catch {}
        } catch (err) {
          showFileError(`注册快捷方式失败: ${err}`);
        }
      } else {
        await processNormalFiles([p]);
      }
    }
    return;
  }

  await processNormalFiles(paths);
}

async function processNormalFiles(paths: string[]) {
  if (pendingFiles.value.length + paths.length > MAX_FILES) {
    fileValidationError.value = `最多同时添加 ${MAX_FILES} 个文件`;
    fileErrorTimer = setTimeout(() => {
      fileValidationError.value = "";
    }, 3000);
    return;
  }

  try {
    const metadataList = await invoke<RustFileMetadata[]>("get_file_metadata", { paths });

    for (const meta of metadataList) {
      if (!meta.exists) {
        showFileError(`路径不存在: ${meta.name}`);
        continue;
      }
      if (!meta.is_file && !meta.is_dir) {
        showFileError(`不是文件或目录: ${meta.name}`);
        continue;
      }
      if (meta.is_file && meta.size > MAX_FILE_SIZE) {
        showFileError(`文件过大: ${meta.name} (最大 50MB)`);
        continue;
      }

      const isImage = !meta.is_dir && IMAGE_EXTENSIONS.includes(meta.extension);
      let previewUrl = "";

      if (isImage) {
        previewUrl = convertFileSrc(meta.path);
      }

      pendingFiles.value.push({
        id: `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
        path: meta.path,
        name: meta.name,
        size: meta.size,
        extension: meta.extension,
        isImage,
        isDir: meta.is_dir,
        previewUrl,
        status: "ready",
      });
    }
  } catch (err) {
    showFileError(`获取文件信息失败: ${err}`);
  }
}

function removePendingFile(id: string) {
  pendingFiles.value = pendingFiles.value.filter((f) => f.id !== id);
}

function clearPendingFiles() {
  pendingFiles.value = [];
  fileValidationError.value = "";
}

async function handleImageError(file: PendingFile) {
  try {
    const dataUrl = await invoke<string>("read_file_as_data_url", { path: file.path });
    file.previewUrl = dataUrl;
  } catch {
    file.status = "error";
    file.errorMessage = "预览不可用";
  }
}

function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function getFileIcon(ext: string): string {
  const map: Record<string, string> = {
    pdf: "\u{1F4C4}",
    doc: "\u{1F4DD}",
    docx: "\u{1F4DD}",
    xls: "\u{1F4CA}",
    xlsx: "\u{1F4CA}",
    csv: "\u{1F4CA}",
    ppt: "\u{1F4D1}",
    pptx: "\u{1F4D1}",
    zip: "\u{1F4E6}",
    rar: "\u{1F4E6}",
    "7z": "\u{1F4E6}",
    mp3: "\u{1F3B5}",
    wav: "\u{1F3B5}",
    flac: "\u{1F3B5}",
    mp4: "\u{1F3AC}",
    avi: "\u{1F3AC}",
    mkv: "\u{1F3AC}",
    txt: "\u{1F4C3}",
    md: "\u{1F4C3}",
    json: "\u{1F4C3}",
    js: "\u{1F4BB}",
    ts: "\u{1F4BB}",
    py: "\u{1F4BB}",
    rs: "\u{1F4BB}",
    go: "\u{1F4BB}",
    java: "\u{1F4BB}",
  };
  return map[ext] || "\u{1F4CE}";
}

function buildMessageWithFiles(text: string, files: PendingFile[]): string {
  if (files.length === 0) return text;

  const imageCount = files.filter((f) => f.isImage).length;
  const dirCount = files.filter((f) => f.isDir).length;
  const regularFileCount = files.length - imageCount - dirCount;
  const fileLines = files
    .map((f, i) => {
      const typeLabel = f.isDir ? "目录" : f.isImage ? "图片" : "文件";
      const icon = f.isDir ? "\u{1F4C2}" : f.isImage ? "\u{1F4F7}" : getFileIcon(f.extension);
      const sizeLabel = f.isDir ? "目录" : formatFileSize(f.size);
      return `${i + 1}. ${icon} ${typeLabel}: "${f.name}" (路径: ${f.path}, 大小: ${sizeLabel})`;
    })
    .join("\n");

  const hints = [
    imageCount > 0 ? "图片会随消息作为视觉输入发送，请直接观察图片内容。" : "",
    regularFileCount > 0 ? "普通文件可使用 read_file 工具读取内容。" : "",
    dirCount > 0 ? "目录可先用 list_directory 查看结构，再用 read_file 读取其中的文件。" : "",
  ].filter(Boolean).join(" ");
  const fileBlock = `\n\n---\n[用户附加了以下本地文件]\n${fileLines}\n\n提示: ${hints}`;

  return text ? `${text}${fileBlock}` : `[用户附加了文件，但没有输入文字]${fileBlock}`;
}

async function scrollToBottomAfterRender() {
  await nextTick();
  scrollToBottom();
  if (scrollFrame !== null) {
    cancelAnimationFrame(scrollFrame);
  }
  scrollFrame = requestAnimationFrame(() => {
    scrollFrame = null;
    scrollToBottom();
  });
  scrollTimers.forEach(clearTimeout);
  scrollTimers = [80, 220, 420].map((delay) =>
    setTimeout(() => {
      scrollToBottom();
    }, delay),
  );
}

function onBgMouseMove(e: MouseEvent) {
  if (bgCanvasRef.value) {
    const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
    bgCanvasRef.value.onMouseMove(e.clientX - rect.left, e.clientY - rect.top);
  }
}

function clearBgPointer() {
  bgCanvasRef.value?.clearPointer();
}

function onBgClick(e: MouseEvent) {
  closeMessageMenu();
  if (bgCanvasRef.value) {
    const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
    bgCanvasRef.value.onClick(e.clientX - rect.left, e.clientY - rect.top);
  }
}

function moveMentionSelection(delta: number) {
  const total = mentionItems.value.length;
  if (total === 0) return;
  mentionSelectedIndex.value = (mentionSelectedIndex.value + delta + total) % total;
}

/** 选中一个智能体：把 @查询 替换成 @名字 并继续输入 */
function chooseMentionItem(agent = mentionItems.value[mentionSelectedIndex.value]) {
  const query = mentionQuery.value;
  if (!agent || !query) return;
  input.value = insertMentionAt(input.value, query, agentsStore.mentionName(agent));
  mentionSelectedIndex.value = 0;
  void nextTick(() => inputRef.value?.focus());
}

function onKeyDown(e: KeyboardEvent) {
  if (showMentionMenu.value) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveMentionSelection(1);
      return;
    }
    if (e.key === "ArrowUp") {
      e.preventDefault();
      moveMentionSelection(-1);
      return;
    }
    if (e.key === "Enter" || e.key === "Tab") {
      e.preventDefault();
      void chooseMentionItem();
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      const query = mentionQuery.value;
      if (query) {
        input.value = input.value.slice(0, query.start);
      }
      mentionSelectedIndex.value = 0;
      return;
    }
  }

  if (showSlashMenu.value) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveSlashSelection(1);
      return;
    }
    if (e.key === "ArrowUp") {
      e.preventDefault();
      moveSlashSelection(-1);
      return;
    }
    if (e.key === "Enter" || e.key === "Tab") {
      e.preventDefault();
      void chooseSlashItem();
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      input.value = "";
      slashSelectedIndex.value = 0;
      return;
    }
  }

  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    sendMessage();
  }
}

function switchTab(tab: ActiveTab) {
  closeMessageMenu();
  activeTab.value = tab;
  localStorage.setItem(ACTIVE_TAB_KEY, tab);
  scrollToBottomAfterRender();
}

function loadActiveTab(): ActiveTab {
  return localStorage.getItem(ACTIVE_TAB_KEY) === "clipboard" ? "clipboard" : "chat";
}

function normalizeClipboardItems(items: Array<ClipboardItem | string>): ClipboardItem[] {
  return items.map((item, index) => {
    if (typeof item !== "string") {
      return {
        id: item.id,
        content: item.content,
        pinned: Boolean(item.pinned),
        created_at: item.created_at,
      };
    }

    return {
      id: `legacy-${index}-${item}`,
      content: item,
      pinned: false,
      created_at: Date.now() - index,
    };
  });
}

function getClipboardTime(value: string | number): number {
  const rawTime = typeof value === "number" ? value : new Date(value).getTime();
  const time = rawTime > 0 && rawTime < 10_000_000_000 ? rawTime * 1000 : rawTime;
  return Number.isFinite(time) ? time : 0;
}

function getChatTime(value: string | number | undefined): number {
  if (value === undefined || value === null) return Date.now();
  return getClipboardTime(value);
}

function formatTime(ts: number): string {
  const d = new Date(ts);
  return `${d.getHours().toString().padStart(2, "0")}:${d.getMinutes().toString().padStart(2, "0")}`;
}

function formatClipboardTime(value: string | number): string {
  const time = getClipboardTime(value);
  return time > 0 ? formatTime(time) : "";
}
</script>

<template>
  <div
    ref="chatBubbleRef"
    class="chat-bubble"
    :class="{ 'file-over': isFileOver }"
    @mousedown.stop
  >
    <div class="header-decor"></div>

    <div class="chat-header">
      <div class="tabs">
        <button
          :class="['tab-btn', { active: activeTab === 'chat' }]"
          @click="switchTab('chat')"
        >
          <span class="tab-icon"><AppIcon name="chat-cabin" :size="14" /></span>
          <span>对话</span>
        </button>
        <button
          :class="['tab-btn', { active: activeTab === 'clipboard' }]"
          @click="switchTab('clipboard')"
        >
          <span class="tab-icon"><AppIcon name="clipboard" :size="14" /></span>
          <span>剪切板</span>
        </button>
      </div>
      <button
        v-if="activeTab === 'chat'"
        class="header-action-btn"
        title="新对话"
        @click="startNewConversation"
      >
        <AppIcon name="plus" :size="15" />
      </button>
      <button
        v-if="activeTab === 'chat'"
        class="header-action-btn"
        title="清空对话"
        @click="clearChat"
      >
        <AppIcon name="trash" :size="14" />
      </button>
      <button
        v-else
        class="header-action-btn"
        title="清空剪切板"
        @click="clearClipboard"
      >
        <AppIcon name="trash" :size="14" />
      </button>
      <button class="close-btn" @click="emit('close')">
        <svg width="14" height="14" viewBox="0 0 14 14" fill="none">
          <path d="M1 1L13 13M13 1L1 13" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
        </svg>
      </button>
    </div>

    <div
      class="messages-area"
      @mousemove.passive="onBgMouseMove"
      @mouseleave="clearBgPointer"
      @blur.capture="clearBgPointer"
      @click.self="onBgClick"
    >
      <BgCanvas
        v-if="chatBg !== 'none'"
        ref="bgCanvasRef"
        :mode="chatBg"
        :custom-image="customBgImage"
      />
      <div ref="messagesRef" class="chat-messages" @click="onBgClick" @scroll.passive="trackChatScroll">
      <template v-if="activeTab === 'chat'">
        <div v-if="chat.messages.length === 0 && !chat.isLoading" class="empty-hint">
          <div class="empty-icon"><AppIcon name="brand-pet" :size="24" /></div>
          <div>点击输入框和我聊天吧~</div>
        </div>

        <div
          v-for="(msg, idx) in chat.messages"
          :key="msg.id"
          :class="['message', msg.role, { 'msg-enter': idx === chat.messages.length - 1 }]"
          @contextmenu.prevent.stop="msg.role !== 'system' && openMessageMenu(msg)"
        >
          <!-- 系统分割线 -->
          <div v-if="msg.role === 'system'" class="system-divider">
            <span class="system-divider-line"></span>
            <span class="system-divider-text">{{ msg.content }}</span>
            <span class="system-divider-line"></span>
          </div>

          <template v-else>
          <div v-if="msg.role === 'assistant'" class="avatar bot-avatar">
            <AppIcon name="brand-pet" :size="16" />
          </div>

          <div class="msg-body">
            <div v-if="msg.agent && msg.role === 'assistant'" class="msg-agent-badge">
              <span class="msg-agent-avatar">
                <AppIcon v-if="msg.agent.id === 'main'" name="brand-pet" :size="12" />
                <AppIcon v-else-if="msg.agent.id === 'builtin-claude' || msg.agent.name.toLowerCase() === 'claude'" name="claude" :size="12" />
                <AppIcon v-else-if="msg.agent.id === 'builtin-codex' || msg.agent.name.toLowerCase() === 'codex'" name="codex" :size="12" />
                <AppIcon v-else-if="msg.agent.id === 'builtin-dsh' || msg.agent.name.toLowerCase() === 'dsh'" name="dsh" :size="12" />
                <AppIcon v-else-if="msg.agent.id === 'builtin-opencode' || msg.agent.name.toLowerCase() === 'opencode'" name="opencode" :size="12" />
                <AppIcon v-else :name="msg.agent.avatar || '🤖'" :size="12" />
              </span>
              <span class="msg-agent-name">{{ msg.agent.name }}</span>
            </div>
            <AgentActivity v-if="msg.role === 'assistant'" :items="msg.activity" :tools="msg.toolEvents" :thinking="msg.activity ? undefined : msg.thinking" compact />

            <div class="bubble md-body">
              <template v-for="(seg, si) in renderedMessageSegments(msg)" :key="si">
                <div v-if="seg.type === 'quote'" class="bubble-quote" v-html="seg.html"></div>
                <div v-else class="bubble-text" v-html="seg.html"></div>
              </template>
            </div>
            <div v-if="msg.files && msg.files.length > 0" class="msg-files">
              <div v-for="(file, fi) in msg.files" :key="fi" class="msg-file-tag">
                <span>{{ file.isDir ? "\u{1F4C2}" : file.isImage ? "\u{1F4F7}" : getFileIcon(file.extension) }}</span>
                <span>{{ file.name }}</span>
              </div>
            </div>
            <div class="msg-time">{{ formatTime(msg.timestamp) }}</div>
            <div
              v-if="activeMessageMenuId === msg.id"
              class="message-action-menu"
              @click.stop
              @contextmenu.prevent.stop
            >
              <button type="button" @click="copyMessage(msg)">复制</button>
              <button type="button" :disabled="chat.isLoading || isAdaptiveRunning" @click="resendMessage(msg)">重新发送</button>
            </div>
          </div>

          <div v-if="msg.role === 'user'" class="avatar user-avatar">
            <img v-if="userAvatar" :src="userAvatar" alt="用户头像" />
            <AppIcon v-else name="user-avatar" :size="15" />
          </div>
          </template>
        </div>

        <div v-if="chat.isLoading && orchestration.mode !== 'adaptive'" class="message assistant msg-enter">
          <div class="avatar bot-avatar">
            <span class="avatar-thinking"><AppIcon name="brand-pet" :size="16" /></span>
          </div>
          <div class="msg-body">
            <AgentActivity :items="chat.activity.items" :thinking="thinkingContent" :active="true" :waiting="!!pendingConfirm || !!pendingQuestion" :awaiting-answer="!!pendingQuestion" compact @stop="abortAi" />


          </div>
        </div>
        <OrchestrationTaskCard v-if="orchestration.mode === 'adaptive' && sessions.activeMainId" :session-id="sessions.activeMainId" />
        <div ref="chatEndRef" class="chat-end" aria-hidden="true"></div>
      </template>

      <template v-else>
        <div class="clipboard-search">
          <span class="clipboard-search-icon"><AppIcon name="search" :size="14" /></span>
          <input v-model="clipboardSearch" type="search" placeholder="搜索剪切板..." />
        </div>

        <div v-if="clipboardItems.length === 0" class="empty-hint">
          <div class="empty-icon"><AppIcon name="clipboard" :size="20" /></div>
          <div>把临时内容存在这里吧~</div>
        </div>
        <div v-else-if="filteredClipboardItems.length === 0" class="empty-hint">
          <div class="empty-icon"><AppIcon name="search" :size="20" /></div>
          <div>没有匹配的剪切板内容</div>
        </div>
        <div
          v-for="item in filteredClipboardItems"
          v-else
          :key="item.id"
          class="clipboard-item"
          :class="{ pinned: item.pinned }"
        >
          <div class="clipboard-item-main">
            <div class="bubble clipboard-bubble">{{ item.content }}</div>
            <div class="clipboard-footer">
              <div class="clipboard-meta">
                <span v-if="item.pinned" class="pin-label">置顶</span>
                <span>{{ formatClipboardTime(item.created_at) }}</span>
              </div>
              <div class="clipboard-actions">
                <button
                  type="button"
                  class="clipboard-action-btn"
                  :class="{ active: item.pinned }"
                  :title="item.pinned ? '取消置顶' : '置顶'"
                  :aria-label="item.pinned ? '取消置顶' : '置顶'"
                  @click="toggleClipboardPinned(item)"
                >
                  <span class="clipboard-action-icon"><AppIcon name="pin" :size="12" /></span>
                  <span class="clipboard-action-label">{{ item.pinned ? '取消置顶' : '置顶' }}</span>
                </button>
                <button
                  type="button"
                  class="clipboard-action-btn"
                  title="复制"
                  aria-label="复制"
                  @click="copyClipboardItem(item)"
                >
                  <span class="clipboard-action-icon"><AppIcon name="copy" :size="12" /></span>
                  <span class="clipboard-action-label">复制</span>
                </button>
                <button
                  type="button"
                  class="clipboard-action-btn danger"
                  title="删除"
                  aria-label="删除"
                  @click="deleteClipboardItem(item)"
                >
                  <span class="clipboard-action-icon"><AppIcon name="trash" :size="12" /></span>
                  <span class="clipboard-action-label">删除</span>
                </button>
              </div>
            </div>
          </div>
        </div>
      </template>
      </div>
      <button v-if="activeTab === 'chat' && !followingActivity" type="button" class="activity-jump" title="回到最新消息" aria-label="回到最新消息" @click="jumpToLatest"><ArrowDown :size="16" /></button>
    </div>

    <Transition name="fade">
      <div v-if="fileValidationError" class="file-validation-error">
        {{ fileValidationError }}
      </div>
    </Transition>

    <Transition name="slide-up">
      <div v-if="pendingConfirm" class="floating-confirm-overlay">
        <div class="tool-confirm-card">
          <div class="confirm-card-header">
            <span class="confirm-card-icon"><AppIcon name="shield-bolt" :size="16" /></span>
            <span class="confirm-card-title">请求运行敏感操作</span>
          </div>

          <div class="confirm-card-body">
            <div class="confirm-tool-info">
              <span class="info-label">操作类别:</span>
              <span class="info-value">{{ pendingConfirm.summary || pendingConfirm.tool_name }}</span>
            </div>
            <div v-if="pendingConfirm.command" class="confirm-tool-info">
              <span class="info-label">命令:</span>
              <span class="info-value">{{ pendingConfirm.command }}</span>
            </div>
            <div v-if="pendingConfirm.path" class="confirm-tool-info">
              <span class="info-label">路径:</span>
              <span class="info-value">{{ pendingConfirm.path }}</span>
            </div>
            <div class="confirm-tool-args">
              <span class="info-label">核心参数:</span>
              <pre class="args-code"><code>{{ pendingConfirm.arguments }}</code></pre>
            </div>
          </div>

          <div class="confirm-card-actions">
            <button class="confirm-btn deny" :disabled="confirmSubmitting" @click="handleToolConfirm(false)">
              拒绝
            </button>
            <button class="confirm-btn approve" :disabled="confirmSubmitting" @click="handleToolConfirm(true)">
              允许
            </button>
          </div>
        </div>
      </div>
    </Transition>

    <Transition name="fade">
      <div v-if="pendingQuestion" class="question-overlay">
        <UserQuestion :question="pendingQuestion" compact @answered="questionAnswered" />
      </div>
    </Transition>

    <Transition name="slide-up">
      <div v-if="pendingFiles.length > 0" class="file-preview-area">
        <div class="file-preview-header">
          <span>{{ pendingFiles.length }} 个文件待发送</span>
          <button class="clear-all-btn" @click="clearPendingFiles">全部移除</button>
        </div>
        <div class="file-preview-list">
          <TransitionGroup name="file-item">
            <div
              v-for="file in pendingFiles"
              :key="file.id"
              class="file-preview-item"
              :class="{ error: file.status === 'error' }"
            >
              <template v-if="file.isImage">
                <img
                  v-if="file.previewUrl && file.status !== 'error'"
                  :src="file.previewUrl"
                  class="preview-thumbnail"
                  @error="handleImageError(file)"
                />
                <div v-else class="preview-fallback">
                  <span class="file-icon">{{ getFileIcon(file.extension) }}</span>
                  <span class="fallback-text">预览不可用</span>
                </div>
              </template>
              <template v-else>
                <div class="preview-file-card">
                  <span class="file-icon-lg">{{ file.isDir ? "\u{1F4C2}" : getFileIcon(file.extension) }}</span>
                  <span class="file-name" :title="file.name">{{ file.name }}</span>
                  <span class="file-size">{{ file.isDir ? "目录" : formatFileSize(file.size) }}</span>
                </div>
              </template>
              <button class="remove-file-btn" @click="removePendingFile(file.id)">&times;</button>
            </div>
          </TransitionGroup>
        </div>
      </div>
    </Transition>

    <Transition name="slide-up">
      <div v-if="showMentionMenu" class="mention-menu" @mousedown.prevent>
        <button
          v-for="(agent, index) in mentionItems"
          :key="agent.id"
          type="button"
          class="mention-item"
          :class="{ active: index === mentionSelectedIndex }"
          @mouseenter="mentionSelectedIndex = index"
          @click="chooseMentionItem(agent)"
        >
          <span class="mention-avatar">
            <AppIcon v-if="agent.id === 'builtin-claude'" name="claude" :size="14" />
            <AppIcon v-else-if="agent.id === 'builtin-codex'" name="codex" :size="14" />
            <AppIcon v-else-if="agent.id === 'builtin-dsh'" name="dsh" :size="14" />
            <AppIcon v-else-if="agent.id === 'builtin-opencode'" name="opencode" :size="14" />
            <AppIcon v-else :name="agent.avatar || '🤖'" :size="14" />
          </span>
          <span class="mention-main">
            <span class="mention-title">@{{ agent.name }}</span>
            <span class="mention-desc">{{ agent.description || "自定义智能体" }}</span>
          </span>
          <span class="mention-hint">Tab</span>
        </button>
      </div>
    </Transition>

    <Transition name="slide-up">
      <div v-if="showSlashMenu" class="slash-menu" @mousedown.prevent>
        <button
          v-for="(item, index) in slashItems"
          :key="item.key"
          type="button"
          class="slash-item"
          :class="{ active: index === slashSelectedIndex, skill: item.type === 'skill' }"
          @mouseenter="slashSelectedIndex = index"
          @click="chooseSlashItem(item)"
        >
          <span class="slash-item-mark">{{ item.type === "skill" ? "#" : "/" }}</span>
          <span class="slash-item-main">
            <span class="slash-item-title">{{ item.title }}</span>
            <span class="slash-item-desc">{{ item.description }}</span>
          </span>
          <span class="slash-item-hint">{{ item.hint }}</span>
        </button>
      </div>
    </Transition>

    <OrchestrationModePicker v-if="activeTab === 'chat'" />
    <CollaborationBar v-if="activeTab === 'chat' && orchestration.mode !== 'adaptive'" />
    <OrchestrationDetailPanel />
    <div
      v-if="activeTab === 'chat' && backendType !== 'direct_api' && sessions.activeMainId"
      class="chat-access-row"
      title="当前后端与这条会话的权限档位"
    >
      <SessionPermissionPicker
        :session-id="sessions.activeMainId"
        :backend="backendType"
        :disabled="chat.isLoading"
        compact
        placement="up"
      />
    </div>
    <div class="chat-input">
      <button
        v-if="activeTab === 'chat'"
        class="voice-btn"
        :class="{ active: voiceStatus === 'listening', speaking: voiceStatus === 'speaking' }"
        :disabled="chat.isLoading || !voiceSettings.enabled || !isSpeechRecognitionSupported()"
        :title="voiceButtonTitle"
        :aria-label="voiceButtonTitle"
        @click="toggleVoiceInput"
      >
        <svg v-if="voiceStatus === 'listening'" width="16" height="16" viewBox="0 0 24 24" fill="none">
          <path d="M12 3V21M5 8V16M19 8V16" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
        </svg>
        <svg v-else width="16" height="16" viewBox="0 0 24 24" fill="none">
          <path d="M12 3C10.3431 3 9 4.34315 9 6V11C9 12.6569 10.3431 14 12 14C13.6569 14 15 12.6569 15 11V6C15 4.34315 13.6569 3 12 3Z" stroke="currentColor" stroke-width="2"/>
          <path d="M5 10V11C5 14.866 8.13401 18 12 18M19 10V11C19 14.866 15.866 18 12 18M12 18V21" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>
        </svg>
      </button>
      <input
        ref="inputRef"
        v-model="input"
        :placeholder="activeTab === 'chat' ? (voiceStatus === 'listening' ? '正在听你说话...' : '说点什么...') : '保存到剪切板...'"
        @keydown="onKeyDown"
      />
      <button
        class="send-btn"
        :disabled="(!input.trim() && pendingFiles.length === 0) || (activeTab === 'chat' && (chat.isLoading || isAdaptiveRunning))"
        @click="sendMessage"
      >
        <svg v-if="activeTab === 'chat'" width="18" height="18" viewBox="0 0 24 24" fill="none">
          <path d="M22 2L11 13" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
          <path d="M22 2L15 22L11 13L2 9L22 2Z" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
        </svg>
        <svg v-else width="18" height="18" viewBox="0 0 24 24" fill="none">
          <path d="M19 21H5C4.46957 21 3.96086 20.7893 3.58579 20.4142C3.21071 20.0391 3 19.5304 3 19V5C3 4.46957 3.21071 3.96086 3.58579 3.58579C3.96086 3.21071 4.46957 3 5 3H14L20 9V19C20 19.5304 19.7893 20.0391 19.4142 20.4142C19.0391 20.7893 18.5304 21 18 21" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
          <path d="M12 17V11M9 14L12 11L15 14" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
        </svg>
      </button>
    </div>

    <div v-if="voiceInterimText || voiceError" class="voice-status">
      <span v-if="voiceInterimText">{{ voiceInterimText }}</span>
      <span v-else>{{ voiceError }}</span>
    </div>

    <div v-if="isFileOver" class="drop-hint">
      <div class="drop-icon"><AppIcon name="paperclip" :size="24" /></div>
      <div>松开添加文件</div>
    </div>
  </div>
</template>

<style scoped>
.question-overlay { position: absolute; inset: 4px; z-index: 100; display: grid; place-items: center; padding: 6px; box-sizing: border-box; background: #f4f7fad9; border-radius: 6px; min-height: 0; overflow: hidden; }
.activity-jump { position: absolute; right: 14px; bottom: 10px; z-index: 5; width: 30px; height: 30px; display: grid; place-items: center; border: 1px solid #d5d8de; border-radius: 4px; background: #fff; color: #414852; cursor: pointer; }
.chat-bubble {
  position: absolute;
  left: var(--chat-bubble-left, 0);
  top: var(--chat-bubble-top, 0);
  width: var(--chat-bubble-width, 100%);
  height: var(--chat-bubble-height, 100%);
  box-sizing: border-box;
  pointer-events: auto;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(145deg, rgba(255, 255, 255, 0.94), rgba(255, 249, 238, 0.88)),
    repeating-linear-gradient(0deg, rgba(24, 42, 72, 0.024) 0 1px, transparent 1px 24px),
    var(--pet-bg-glass, rgba(255,255,255,0.92));
  background-size: 480px 480px, auto, auto, auto;
  backdrop-filter: blur(24px) saturate(1.18);
  -webkit-backdrop-filter: blur(24px) saturate(1.18);
  border-radius: 18px;
  box-shadow:
    0 8px 0 rgba(24, 42, 72, 0.045),
    0 22px 54px rgba(24, 42, 72, 0.14),
    0 6px 18px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.10),
    inset 0 1px 0 rgba(255, 255, 255, 0.78);
  display: flex;
  flex-direction: column;
  overflow: hidden;
  z-index: 100;
  border: 2px solid rgba(255, 255, 255, 0.74);
  transition: box-shadow 0.3s, border-color 0.3s;
}

.chat-bubble::before {
  content: "";
  position: absolute;
  inset: 10px;
  border: 1px dashed rgba(var(--pet-primary-rgb, 255, 107, 107), 0.18);
  border-radius: 12px;
  pointer-events: none;
  z-index: 0;
}

.chat-bubble::after {
  content: "";
  position: absolute;
  top: -18px;
  right: 18px;
  width: 128px;
  height: 54px;
  background: url("../assets/art/chat-tape.png") center / contain no-repeat;
  opacity: 0.46;
  filter: drop-shadow(0 7px 10px rgba(24, 42, 72, 0.08));
  pointer-events: none;
  z-index: 1;
  transform: rotate(2deg);
}

.chat-bubble.file-over {
  box-shadow:
    0 8px 0 rgba(24, 42, 72, 0.04),
    0 22px 54px rgba(24, 42, 72, 0.14),
    0 0 0 3px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.26);
}

.header-decor {
  position: relative;
  z-index: 2;
  height: 4px;
  background:
    linear-gradient(90deg, rgba(255, 216, 92, 0.9), rgba(102, 200, 255, 0.82), rgba(255, 147, 199, 0.82)),
    var(--pet-header-gradient, linear-gradient(135deg, #ff6b6b, #ff8e53));
  background-size: 240% 240%;
  animation: softGradientShift 10s ease-in-out infinite;
  flex-shrink: 0;
}

.chat-header {
  position: relative;
  z-index: 2;
  display: flex;
  gap: 6px;
  align-items: center;
  padding: 10px 12px 9px;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.88), rgba(255, 249, 238, 0.72)),
    linear-gradient(90deg, rgba(var(--pet-primary-rgb, 255, 107, 107), 0.10), rgba(var(--pet-accent-rgb, 255, 160, 122), 0.06));
  background-size: 420px 420px, auto, auto;
  color: #334155;
  font-size: 13px;
  border-bottom: 1px solid rgba(24, 42, 72, 0.07);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.70);
}

.chat-header > * {
  position: relative;
  z-index: 4;
}

.tabs {
  display: flex;
  gap: 4px;
  flex: 0 1 auto;
  width: fit-content;
  margin-right: auto;
  min-width: 0;
  max-width: 178px;
  padding: 3px;
  border-radius: 12px;
  background: rgba(255, 255, 255, 0.58);
  border: 1px solid rgba(24, 42, 72, 0.06);
}

.tab-btn {
  display: flex;
  align-items: center;
  gap: 4px;
  border: none;
  border-radius: 9px;
  padding: 6px 10px;
  font-size: 12px;
  cursor: pointer;
  transition: all 0.2s;
  background: transparent;
  color: #64748b;
  font-weight: 650;
  white-space: nowrap;
}

.tab-btn:hover {
  background: rgba(255, 255, 255, 0.76);
  color: #334155;
}

.tab-btn.active {
  background:
    linear-gradient(135deg, rgba(var(--pet-primary-rgb, 255, 107, 107), 0.16), rgba(var(--pet-accent-rgb, 255, 160, 122), 0.12)),
    rgba(255, 255, 255, 0.96);
  color: var(--pet-primary, #ff6b6b);
  font-weight: 760;
  box-shadow:
    0 2px 0 rgba(var(--pet-primary-rgb, 255, 107, 107), 0.08),
    0 8px 18px rgba(24, 42, 72, 0.08);
}

.tab-icon {
  font-size: 13px;
}

.header-action-btn {
  width: 28px;
  height: 28px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  background: rgba(255, 255, 255, 0.72);
  border: 1px solid rgba(24, 42, 72, 0.06);
  border-radius: 9px;
  padding: 0;
  font-size: 13px;
  cursor: pointer;
  color: var(--pet-primary, #ff6b6b);
  transition: background 0.2s, color 0.2s, transform 0.2s, box-shadow 0.2s;
  line-height: 1;
  box-shadow: 0 3px 8px rgba(24, 42, 72, 0.04);
}

.header-action-btn:hover {
  background: white;
  color: var(--pet-primary-dark, #e55a5a);
  transform: translateY(-1px);
  box-shadow: 0 6px 14px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.12);
}

.close-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(255, 255, 255, 0.72);
  border: 1px solid rgba(24, 42, 72, 0.06);
  border-radius: 9px;
  width: 26px;
  height: 26px;
  color: #94a3b8;
  cursor: pointer;
  transition: all 0.2s;
  box-shadow: 0 3px 8px rgba(24, 42, 72, 0.04);
}

.close-btn:hover {
  background: rgba(239, 68, 68, 0.10);
  border-color: rgba(239, 68, 68, 0.18);
  color: #ef4444;
  transform: rotate(90deg);
}

.messages-area {
  flex: 1;
  position: relative;
  overflow: hidden;
  min-height: 0;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(135deg, rgba(102, 200, 255, 0.08), transparent 42%),
    linear-gradient(225deg, rgba(255, 216, 92, 0.10), transparent 44%);
  background-size: 520px 520px, auto, auto;
}

.chat-messages {
  position: relative;
  z-index: 1;
  height: 100%;
  overflow-y: auto;
  padding: 14px 14px 13px;
  display: flex;
  flex-direction: column;
  gap: 12px;
  user-select: text;
  -webkit-user-select: text;
  scrollbar-width: thin;
  scrollbar-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.20) transparent;
}

.chat-messages::-webkit-scrollbar {
  width: 4px;
}

.chat-messages::-webkit-scrollbar-thumb {
  background: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.20);
  border-radius: 4px;
}

.chat-end {
  width: 100%;
  height: 1px;
  flex: 0 0 1px;
}

.empty-hint {
  text-align: center;
  color: #7b8798;
  font-size: 13px;
  min-height: 210px;
  padding: 18px 18px 22px;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: flex-end;
  gap: 7px;
  border: 1px dashed rgba(var(--pet-primary-rgb, 255, 107, 107), 0.18);
  border-radius: 14px;
  background:
    url("../assets/art/chat-empty.png") center 12px / min(82%, 238px) auto no-repeat,
    linear-gradient(145deg, rgba(255, 255, 255, 0.62), rgba(255, 249, 238, 0.50));
  box-shadow:
    inset 0 1px 0 rgba(255, 255, 255, 0.58),
    0 5px 14px rgba(24, 42, 72, 0.05);
}

.empty-icon {
  display: none;
}

.message {
  display: flex;
  align-items: flex-end;
  gap: 8px;
  animation: msgSlideIn 0.3s ease-out;
}

.message.user {
  justify-content: flex-end;
}

.message.system {
  justify-content: center;
  align-items: center;
  gap: 0;
}

.system-divider {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  padding: 4px 0;
}

.system-divider-line {
  flex: 1;
  height: 1px;
  background: rgba(15, 23, 42, 0.08);
}

.system-divider-text {
  font-size: 11px;
  color: #94a3b8;
  white-space: nowrap;
  flex-shrink: 0;
}

@keyframes msgSlideIn {
  from {
    opacity: 0;
    transform: translateY(8px);
  }
  to {
    opacity: 1;
    transform: translateY(0);
  }
}

.avatar {
  width: 30px;
  height: 30px;
  border-radius: 50%;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 14px;
  flex-shrink: 0;
  overflow: hidden;
  border: 2px solid rgba(255, 255, 255, 0.82);
  box-shadow:
    0 5px 12px rgba(24, 42, 72, 0.12),
    inset 0 1px 0 rgba(255, 255, 255, 0.38);
}

.avatar img {
  width: 100%;
  height: 100%;
  object-fit: cover;
}

.bot-avatar {
  background:
    radial-gradient(circle at 35% 25%, rgba(255, 255, 255, 0.58), transparent 34%),
    var(--pet-header-gradient, linear-gradient(135deg, #ff6b6b, #ff8e53));
  background-size: 180% 180%;
  color: #ffffff;
  animation: softGradientShift 8s ease-in-out infinite;
}

.user-avatar {
  background: linear-gradient(135deg, #66c8ff, #a7a2ff);
  color: white;
}

.avatar-thinking {
  animation: avatarPulse 1.5s ease-in-out infinite;
}

@keyframes avatarPulse {
  0%, 100% { opacity: 1; transform: scale(1); }
  50% { opacity: 0.6; transform: scale(0.9); }
}

.msg-body {
  max-width: 78%;
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.bubble {
  padding: 10px 13px;
  border-radius: 16px;
  font-size: 13px;
  line-height: 1.5;
  word-break: break-word;
  cursor: text;
  user-select: text;
  -webkit-user-select: text;
  position: relative;
  z-index: 1;
  backdrop-filter: blur(6px);
  -webkit-backdrop-filter: blur(6px);
}

.message.user .bubble {
  background:
    linear-gradient(145deg, rgba(255, 255, 255, 0.16), transparent 36%),
    var(--pet-bubble-user, linear-gradient(135deg, #ff6b6b, #ff8e8e));
  color: white;
  border-bottom-right-radius: 6px;
  border: 1px solid rgba(255, 255, 255, 0.28);
  box-shadow:
    0 4px 0 rgba(var(--pet-primary-rgb, 255, 107, 107), 0.10),
    0 10px 20px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.16);
}

.message.user .bubble::before {
  content: '';
  position: absolute;
  inset: 0;
  border-radius: inherit;
  background: rgba(255, 255, 255, 0.15);
  z-index: -1;
  pointer-events: none;
}

.message.assistant .bubble {
  background:
    linear-gradient(180deg, rgba(255, 255, 255, 0.90), rgba(255, 251, 244, 0.78)),
    var(--pet-bubble-bot, rgba(255, 107, 107, 0.08));
  color: var(--pet-font-color, var(--pet-bubble-bot-text, #4a4a4a));
  text-shadow: 0 1px 0 rgba(255, 255, 255, 0.64);
  border-bottom-left-radius: 6px;
  border: 1px solid rgba(24, 42, 72, 0.07);
  box-shadow:
    0 3px 0 rgba(24, 42, 72, 0.035),
    0 10px 18px rgba(24, 42, 72, 0.08);
}

.message.assistant .bubble::before {
  content: '';
  position: absolute;
  inset: 0;
  border-radius: inherit;
  background:
    linear-gradient(90deg, rgba(var(--pet-primary-rgb, 255, 107, 107), 0.14), transparent 5px);
  z-index: -1;
  pointer-events: none;
}

.streaming-answer {
  margin-top: 4px;
  white-space: pre-wrap;
}

/* Markdown 正文容器：外层 .md-body 已经在 global.css 里定义排版 */
.bubble-text {
  display: block;
}

/* AI 回复里的 [QUOTE] 引用块（微信式） */
.bubble-quote {
  margin: 0 0 7px;
  padding: 6px 10px;
  border-radius: 8px;
  border-left: 3px solid rgba(var(--pet-primary-rgb, 204, 112, 82), 0.5);
  background: rgba(24, 42, 72, 0.05);
  opacity: 0.92;
}
.bubble-quote:last-child {
  margin-bottom: 0;
}

.message.user .bubble .bubble-quote {
  border-left-color: rgba(255, 255, 255, 0.55);
  background: rgba(0, 0, 0, 0.14);
}

.msg-time {
  font-size: 10px;
  color: #94a3b8;
  padding: 0 4px;
}

.message.user .msg-time {
  text-align: right;
}

.message-action-menu {
  display: inline-flex;
  align-self: flex-start;
  gap: 6px;
  margin-top: 5px;
  padding: 4px;
  border: 1px solid rgba(24, 42, 72, 0.08);
  border-radius: 10px;
  background: rgba(255, 255, 255, 0.92);
  box-shadow: 0 8px 18px rgba(24, 42, 72, 0.12);
  user-select: none;
  -webkit-user-select: none;
}

.message.user .message-action-menu {
  align-self: flex-end;
}

.message-action-menu button {
  min-width: 58px;
  height: 28px;
  padding: 0 9px;
  border: 1px solid rgba(24, 42, 72, 0.08);
  border-radius: 8px;
  background: rgba(255, 255, 255, 0.86);
  color: #475569;
  cursor: pointer;
  font-size: 11px;
  font-weight: 700;
  line-height: 1;
}

.message-action-menu button:hover:not(:disabled) {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.30);
  color: var(--pet-primary, #ff6b6b);
  background: #ffffff;
}

.message-action-menu button:disabled {
  opacity: 0.48;
  cursor: not-allowed;
}

.thinking-section {
  margin-bottom: 4px;
}

.thinking-bubble {
  max-width: 100%;
}

.thinking-header {
  display: flex;
  align-items: center;
  gap: 4px;
  cursor: pointer;
  user-select: none;
  -webkit-user-select: none;
  font-size: 12px;
  color: #65758a;
  padding: 2px 0;
  transition: color 0.2s;
}

.thinking-header:hover {
  color: var(--pet-primary, #ff6b6b);
}

.thinking-toggle {
  font-size: 10px;
  width: 12px;
  flex-shrink: 0;
  transition: transform 0.2s;
}

.thinking-label {
  font-size: 12px;
}

.thinking-loading {
  color: var(--pet-primary, #ff6b6b);
  font-weight: 600;
}

.thinking-dots {
  display: inline-flex;
  gap: 1px;
}

.thinking-dots span {
  animation: dotBounce 1.4s ease-in-out infinite;
  font-weight: bold;
  color: var(--pet-primary, #ff6b6b);
}

.thinking-dots span:nth-child(2) {
  animation-delay: 0.2s;
}

.thinking-dots span:nth-child(3) {
  animation-delay: 0.4s;
}

@keyframes dotBounce {
  0%, 60%, 100% { transform: translateY(0); opacity: 0.4; }
  30% { transform: translateY(-4px); opacity: 1; }
}

.stop-btn {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: 3px;
  background: var(--pet-primary, #ff6b6b);
  color: white;
  border: none;
  border-radius: 6px;
  padding: 3px 8px;
  font-size: 11px;
  cursor: pointer;
  transition: all 0.2s;
  box-shadow: 0 4px 10px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.16);
}

.stop-btn:hover {
  background: var(--pet-primary-dark, #e55a5a);
  transform: scale(1.05);
}

.thinking-content {
  margin-top: 6px;
  padding: 8px 10px;
  background: rgba(255, 255, 255, 0.62);
  border-radius: 10px;
  font-size: 11px;
  line-height: 1.6;
  color: #64748b;
  max-height: 120px;
  overflow-y: auto;
  white-space: pre-wrap;
  word-break: break-word;
  border: 1px solid rgba(24, 42, 72, 0.07);
}

.thinking-streaming {
  border-left: 2px solid var(--pet-primary, #ff6b6b);
  background: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.045);
}

.thinking-waiting {
  color: #ccc;
  font-style: italic;
  text-align: center;
  padding: 12px;
}

.thinking-expand-enter-active,
.thinking-expand-leave-active {
  transition: all 0.25s ease;
  overflow: hidden;
}

.thinking-expand-enter-from,
.thinking-expand-leave-to {
  max-height: 0;
  opacity: 0;
  margin-top: 0;
  padding: 0 10px;
}

.clipboard-search {
  position: sticky;
  top: 0;
  z-index: 1;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 7px 10px;
  border: 1px solid rgba(var(--pet-primary-rgb, 255, 107, 107), 0.14);
  border-radius: 14px;
  background: rgba(255, 255, 255, 0.86);
  box-shadow: 0 5px 14px rgba(24, 42, 72, 0.06);
}

.clipboard-search-icon {
  color: #94a3b8;
  font-size: 12px;
}

.clipboard-search input {
  min-width: 0;
  flex: 1;
  border: none;
  outline: none;
  background: transparent;
  color: var(--pet-font-color, #333);
  font-size: 12px;
}

.clipboard-search input::placeholder {
  color: #cbd5e1;
}

.clipboard-item {
  display: flex;
  flex-direction: column;
  align-items: stretch;
  gap: 6px;
  animation: msgSlideIn 0.3s ease-out;
}

.clipboard-item-main {
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.clipboard-meta {
  display: flex;
  align-items: center;
  gap: 6px;
  min-height: 14px;
  color: #94a3b8;
  font-size: 10px;
}

.clipboard-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  padding: 0 4px 0 6px;
}

.pin-label {
  color: var(--pet-primary, #ff6b6b);
  font-weight: 600;
}

.clipboard-bubble {
  background:
    linear-gradient(145deg, rgba(255, 255, 255, 0.76), rgba(255, 249, 230, 0.78)),
    linear-gradient(135deg, #fff9e6, #fff3cd) !important;
  color: var(--pet-font-color, #6b5a2e) !important;
  border-left: 3px solid var(--pet-accent, #fbbf24);
  border-bottom-left-radius: 6px;
}

.clipboard-item.pinned .clipboard-bubble {
  border-left-color: var(--pet-primary, #ff6b6b);
}

.clipboard-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 6px;
  flex-wrap: wrap;
  margin-left: auto;
}

.clipboard-action-btn {
  height: 30px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  min-width: 0;
  padding: 0 9px;
  border: 1px solid rgba(24, 42, 72, 0.07);
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.82);
  color: #64748b;
  cursor: pointer;
  font-size: 11px;
  font-weight: 600;
  line-height: 1;
  box-shadow: 0 3px 8px rgba(24, 42, 72, 0.05);
  transition:
    transform 0.2s,
    border-color 0.2s,
    background 0.2s,
    color 0.2s,
    box-shadow 0.2s;
}

.clipboard-action-icon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  font-size: 13px;
  line-height: 1;
}

.clipboard-action-label {
  white-space: nowrap;
}

.clipboard-action-btn:hover {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.28);
  color: var(--pet-primary, #ff6b6b);
  background: white;
  transform: translateY(-1px);
  box-shadow: 0 6px 12px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.12);
}

.clipboard-action-btn:hover .clipboard-action-icon {
  transform: scale(1.05);
}

.clipboard-action-btn.active {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.3);
  background: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.12);
  color: var(--pet-primary, #ff6b6b);
}

.clipboard-action-btn.active:hover {
  background: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.16);
}

.clipboard-action-btn.danger:hover {
  border-color: rgba(239, 68, 68, 0.28);
  color: #ef4444;
  background: rgba(239, 68, 68, 0.08);
  box-shadow: 0 6px 12px rgba(239, 68, 68, 0.1);
}

.slash-menu {
  position: relative;
  z-index: 4;
  display: flex;
  flex-direction: column;
  gap: 4px;
  margin: 0 12px 8px;
  padding: 6px;
  max-height: 220px;
  overflow-y: auto;
  border: 1px solid rgba(24, 42, 72, 0.10);
  border-radius: 14px;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.94), rgba(255, 249, 238, 0.90));
  background-size: 420px 420px, auto;
  box-shadow:
    0 12px 24px rgba(24, 42, 72, 0.12),
    inset 0 1px 0 rgba(255, 255, 255, 0.72);
}

.slash-item {
  display: grid;
  grid-template-columns: 24px minmax(0, 1fr) auto;
  align-items: center;
  gap: 8px;
  width: 100%;
  min-height: 46px;
  padding: 7px 8px;
  border: 1px solid transparent;
  border-radius: 10px;
  background: transparent;
  color: #334155;
  text-align: left;
  cursor: pointer;
}

.slash-item.active {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.26);
  background: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.09);
}

.slash-item.skill.active {
  background:
    linear-gradient(90deg, rgba(102, 200, 255, 0.16), rgba(var(--pet-primary-rgb, 255, 107, 107), 0.08));
}

.slash-item-mark {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  border-radius: 8px;
  background: rgba(255, 255, 255, 0.82);
  color: var(--pet-primary, #ff6b6b);
  font-size: 13px;
  font-weight: 800;
  box-shadow: inset 0 0 0 1px rgba(24, 42, 72, 0.06);
}

.slash-item-main {
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.slash-item-title {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
  font-weight: 800;
}

.slash-item-desc {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: #64748b;
  font-size: 11px;
}

.slash-item-hint {
  color: #94a3b8;
  font-size: 10px;
  white-space: nowrap;
}

.chat-access-row { display: flex; justify-content: flex-end; align-items: center; padding: 0 12px; min-height: 24px; flex-shrink: 0; }
.chat-input {
  position: relative;
  z-index: 2;
  display: flex;
  align-items: center;
  padding: 10px 12px 12px;
  gap: 8px;
  border-top: 1px solid rgba(24, 42, 72, 0.07);
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.54), rgba(255, 249, 238, 0.78));
  background-size: 420px 420px, auto;
}

.chat-input input {
  flex: 1;
  min-width: 0;
  border: 1px solid rgba(24, 42, 72, 0.08);
  border-radius: 16px;
  padding: 9px 14px;
  font-size: 13px;
  outline: none;
  background: rgba(255, 255, 255, 0.88);
  transition: all 0.2s;
  color: var(--pet-font-color, #333);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.72);
}

.chat-input input:focus {
  border-color: var(--pet-primary, #ff6b6b);
  box-shadow: 0 0 0 3px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.1);
  background: white;
}

.chat-input input::placeholder {
  color: #aab4c2;
}

.voice-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 35px;
  height: 35px;
  flex-shrink: 0;
  border: 1px solid rgba(var(--pet-primary-rgb, 255, 107, 107), 0.22);
  border-radius: 12px;
  background: rgba(255, 255, 255, 0.86);
  color: var(--pet-primary, #ff6b6b);
  cursor: pointer;
  transition: all 0.2s;
  box-shadow: 0 5px 12px rgba(15, 23, 42, 0.08);
}

.voice-btn:hover:not(:disabled) {
  transform: scale(1.06);
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.38);
  box-shadow: 0 8px 16px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.14);
}

.voice-btn.active {
  background: var(--pet-header-gradient, linear-gradient(135deg, #ff6b6b, #ff8e53));
  color: white;
  animation: voicePulse 1.1s ease-in-out infinite;
}

.voice-btn.speaking {
  color: white;
  background: linear-gradient(135deg, #38bdf8, #8b5cf6);
}

.voice-btn:disabled {
  opacity: 0.42;
  cursor: not-allowed;
}

@keyframes voicePulse {
  0%, 100% {
    box-shadow: 0 0 0 0 rgba(var(--pet-primary-rgb, 255, 107, 107), 0.32);
  }
  50% {
    box-shadow: 0 0 0 7px rgba(var(--pet-primary-rgb, 255, 107, 107), 0);
  }
}

.voice-status {
  position: relative;
  z-index: 2;
  padding: 0 14px 9px 52px;
  margin-top: 0;
  min-height: 14px;
  color: var(--pet-primary, #ff6b6b);
  font-size: 11px;
  line-height: 1.4;
  background:
    url("../assets/art/paper-grain.webp"),
    rgba(255, 249, 238, 0.78);
  background-size: 420px 420px, auto;
  word-break: break-word;
}

.send-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 37px;
  height: 37px;
  background: var(--pet-header-gradient, linear-gradient(135deg, #ff6b6b, #ff8e53));
  background-size: 220% 220%;
  color: white;
  border: none;
  border-radius: 13px;
  cursor: pointer;
  transition: all 0.2s;
  box-shadow:
    0 4px 0 rgba(var(--pet-primary-rgb, 255, 107, 107), 0.12),
    0 8px 18px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.20);
  flex-shrink: 0;
}

.send-btn:hover:not(:disabled) {
  background-position: 100% 50%;
  transform: scale(1.08);
  box-shadow: 0 10px 22px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.28);
}

.send-btn:disabled {
  opacity: 0.4;
  cursor: not-allowed;
}

.drop-hint {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  background:
    linear-gradient(135deg, rgba(255, 255, 255, 0.92), rgba(255, 249, 238, 0.88));
  backdrop-filter: blur(8px);
  color: var(--pet-primary, #ff6b6b);
  font-size: 14px;
  font-weight: 600;
  pointer-events: none;
  border-radius: 18px;
  border: 2px dashed rgba(var(--pet-primary-rgb, 255, 107, 107), 0.48);
  box-shadow: inset 0 0 0 8px rgba(255, 255, 255, 0.32);
}

.drop-icon {
  font-size: 32px;
  animation: dropBounce 0.6s ease infinite alternate;
}

@keyframes dropBounce {
  from { transform: translateY(0); }
  to { transform: translateY(-6px); }
}

@keyframes softGradientShift {
  0%, 100% {
    background-position: 0% 50%;
  }
  50% {
    background-position: 100% 50%;
  }
}

/* 交互式工具确认卡片样式 */
.floating-confirm-overlay {
  padding: 0 14px 10px;
  position: relative;
  z-index: 10;
}

.tool-confirm-card {
  background:
    linear-gradient(145deg, rgba(255, 255, 255, 0.96), rgba(255, 249, 238, 0.90));
  backdrop-filter: blur(12px);
  border: 1px solid rgba(245, 158, 11, 0.38);
  border-radius: 16px;
  padding: 12px;
  box-shadow:
    0 4px 12px rgba(245, 158, 11, 0.12),
    0 14px 30px rgba(24, 42, 72, 0.12),
    inset 0 1px 0 rgba(255, 255, 255, 0.8);
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.confirm-card-header {
  display: flex;
  align-items: center;
  gap: 8px;
  border-bottom: 1px solid rgba(245, 158, 11, 0.12);
  padding-bottom: 6px;
}

.confirm-card-icon {
  font-size: 16px;
  animation: pulseLight 1.5s infinite;
}

.confirm-card-title {
  font-size: 13px;
  font-weight: 700;
  color: #b45309;
}

.confirm-card-body {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.confirm-tool-info {
  display: flex;
  gap: 8px;
  align-items: center;
  font-size: 12px;
}

.confirm-tool-args {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.info-label {
  font-weight: 600;
  color: #64748b;
  min-width: 60px;
  font-size: 11px;
}

.info-value {
  color: #1e293b;
  font-weight: 500;
}

.args-code {
  background: rgba(15, 23, 42, 0.06);
  border: 1px solid rgba(15, 23, 42, 0.08);
  padding: 8px 10px;
  border-radius: 8px;
  font-family: Consolas, Monaco, monospace;
  font-size: 11px;
  color: #0f172a;
  max-height: 120px;
  overflow-y: auto;
  white-space: pre-wrap;
  word-break: break-all;
  margin: 0;
}

.confirm-card-actions {
  display: flex;
  gap: 8px;
  margin-top: 4px;
}

.confirm-btn {
  flex: 1;
  padding: 8px;
  border: none;
  border-radius: 10px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  transition: all 0.2s;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
}

.confirm-btn.deny {
  background: rgba(239, 68, 68, 0.08);
  color: #dc2626;
  border: 1px solid rgba(239, 68, 68, 0.15);
}

.confirm-btn.deny:hover {
  background: #ef4444;
  color: white;
  box-shadow: 0 4px 12px rgba(239, 68, 68, 0.2);
}

.confirm-btn.approve {
  background: rgba(34, 197, 94, 0.08);
  color: #16a34a;
  border: 1px solid rgba(34, 197, 94, 0.15);
}

.confirm-btn.approve:hover {
  background: #22c55e;
  color: white;
  box-shadow: 0 4px 12px rgba(34, 197, 94, 0.2);
}

@keyframes slideUp {
  from { transform: translateY(12px); opacity: 0; }
  to { transform: translateY(0); opacity: 1; }
}

@keyframes pulseLight {
  0%, 100% { opacity: 1; transform: scale(1); }
  50% { opacity: 0.6; transform: scale(0.92); }
}

/* ===== 文件预览区 ===== */
.file-preview-area {
  position: relative;
  z-index: 2;
  padding: 8px 10px 0;
  border-top: 1px solid rgba(24, 42, 72, 0.07);
  background: rgba(255, 249, 238, 0.58);
}

.file-preview-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  font-size: 11px;
  color: #64748b;
  margin-bottom: 6px;
}

.clear-all-btn {
  background: none;
  border: none;
  color: #94a3b8;
  font-size: 11px;
  cursor: pointer;
  padding: 2px 6px;
  border-radius: 4px;
  transition: color 0.15s, background 0.15s;
}

.clear-all-btn:hover {
  color: #ef4444;
  background: rgba(239, 68, 68, 0.08);
}

.file-preview-list {
  display: flex;
  gap: 8px;
  flex-wrap: wrap;
  padding-bottom: 8px;
  max-height: 120px;
  overflow-y: auto;
}

.file-preview-item {
  position: relative;
  width: 72px;
  height: 72px;
  border-radius: 12px;
  border: 1px solid rgba(24, 42, 72, 0.08);
  background: rgba(255, 255, 255, 0.84);
  overflow: hidden;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  transition: transform 0.2s, box-shadow 0.2s;
  flex-shrink: 0;
}

.file-preview-item:hover {
  transform: translateY(-2px);
  box-shadow: 0 6px 14px rgba(24, 42, 72, 0.08);
}

.file-preview-item.error {
  opacity: 0.55;
}

.preview-thumbnail {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.preview-fallback,
.preview-file-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 2px;
  padding: 4px;
  width: 100%;
  height: 100%;
}

.file-icon {
  font-size: 20px;
}

.file-icon-lg {
  font-size: 24px;
}

.fallback-text {
  font-size: 9px;
  color: #94a3b8;
}

.file-name {
  font-size: 10px;
  max-width: 62px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  text-align: center;
  color: #334155;
}

.file-size {
  font-size: 9px;
  color: #94a3b8;
}

.remove-file-btn {
  position: absolute;
  top: 2px;
  right: 2px;
  width: 18px;
  height: 18px;
  border-radius: 8px;
  background: rgba(51, 65, 85, 0.68);
  color: white;
  border: none;
  font-size: 14px;
  line-height: 1;
  cursor: pointer;
  display: flex;
  align-items: center;
  justify-content: center;
  opacity: 0;
  transition: opacity 0.15s, background 0.15s;
  padding: 0;
}

.file-preview-item:hover .remove-file-btn {
  opacity: 1;
}

.remove-file-btn:hover {
  background: rgba(239, 68, 68, 0.85);
}

/* 验证错误提示 */
.file-validation-error {
  padding: 5px 12px;
  font-size: 11px;
  color: #ef4444;
  background: rgba(239, 68, 68, 0.06);
  border-top: 1px solid rgba(239, 68, 68, 0.1);
}

/* 消息气泡中的文件标签 */
.msg-files {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
  margin-top: 6px;
}

.msg-file-tag {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  padding: 2px 8px;
  border-radius: 6px;
  background: rgba(255, 255, 255, 0.2);
  font-size: 11px;
  border: 1px solid rgba(15, 23, 42, 0.08);
}

/* 文件预览过渡动画 */
.slide-up-enter-active,
.slide-up-leave-active {
  transition: all 0.25s ease;
  overflow: hidden;
}

.slide-up-enter-from,
.slide-up-leave-to {
  opacity: 0;
  transform: translateY(8px);
  max-height: 0;
  padding-top: 0;
  padding-bottom: 0;
}

.file-item-enter-active,
.file-item-leave-active {
  transition: all 0.2s ease;
}

.file-item-enter-from {
  opacity: 0;
  transform: scale(0.8);
}

.file-item-leave-to {
  opacity: 0;
  transform: scale(0.8);
}

.fade-enter-active,
.fade-leave-active {
  transition: opacity 0.2s ease;
}

.fade-enter-from,
.fade-leave-to {
  opacity: 0;
}

/* Product polish layer */
.chat-bubble {
  border-color: rgba(33, 48, 74, 0.11);
  border-radius: 18px;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.92), rgba(245, 251, 255, 0.78)),
    var(--pet-bg-glass, rgba(255, 255, 255, 0.94));
  background-size: 420px 420px, auto, auto;
  box-shadow:
    0 18px 42px rgba(33, 48, 74, 0.17),
    inset 0 1px 0 rgba(255, 255, 255, 0.78);
}

.chat-bubble::before,
.chat-bubble::after {
  opacity: 0.42;
}

.chat-header {
  border-bottom-color: rgba(33, 48, 74, 0.09);
  background:
    linear-gradient(180deg, rgba(255, 255, 255, 0.66), rgba(255, 255, 255, 0.16));
}

.tabs {
  border-color: rgba(33, 48, 74, 0.08);
  background: rgba(255, 255, 255, 0.54);
}

.tab-btn,
.header-action-btn,
.close-btn,
.voice-btn,
.send-btn,
.clipboard-action-btn,
.message-action-menu button,
.confirm-btn,
.clear-all-btn {
  transition:
    transform 0.16s ease,
    border-color 0.16s ease,
    background 0.16s ease,
    color 0.16s ease,
    box-shadow 0.16s ease,
    opacity 0.16s ease;
}

.tab-btn:hover,
.header-action-btn:hover,
.close-btn:hover,
.voice-btn:hover:not(:disabled),
.send-btn:hover:not(:disabled),
.clipboard-action-btn:hover,
.message-action-menu button:hover:not(:disabled),
.confirm-btn:hover,
.clear-all-btn:hover {
  transform: translateY(-1px);
}

.tab-btn:active,
.header-action-btn:active,
.close-btn:active,
.voice-btn:active:not(:disabled),
.send-btn:active:not(:disabled),
.clipboard-action-btn:active,
.message-action-menu button:active:not(:disabled),
.confirm-btn:active {
  transform: translateY(1px);
}

.tab-btn.active {
  box-shadow:
    0 8px 18px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.14),
    inset 0 1px 0 rgba(255, 255, 255, 0.24);
}

.messages-area {
  background: linear-gradient(180deg, rgba(255, 255, 255, 0.12), rgba(247, 251, 255, 0.36));
}

.bubble {
  border: 1px solid rgba(33, 48, 74, 0.08);
  box-shadow: 0 10px 22px rgba(33, 48, 74, 0.07);
}

.message.assistant .bubble {
  background:
    linear-gradient(180deg, rgba(255, 255, 255, 0.94), rgba(255, 253, 248, 0.82)),
    var(--pet-bubble-bot, rgba(255, 107, 107, 0.08));
}

.message.user .bubble {
  box-shadow:
    0 8px 18px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.17),
    inset 0 1px 0 rgba(255, 255, 255, 0.24);
}

.thinking-content,
.clipboard-search,
.message-action-menu,
.tool-confirm-card,
.file-preview-item,
.preview-file-card,
.msg-file-tag {
  border-color: rgba(33, 48, 74, 0.10);
  box-shadow: 0 8px 18px rgba(33, 48, 74, 0.055);
}

.chat-input,
.voice-status,
.file-preview-area {
  border-color: rgba(33, 48, 74, 0.09);
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.60), rgba(255, 249, 238, 0.70));
  background-size: 420px 420px, auto;
}

.chat-input input {
  border-color: rgba(33, 48, 74, 0.11);
  background: rgba(255, 255, 255, 0.82);
  box-shadow:
    inset 0 1px 0 rgba(255, 255, 255, 0.78),
    0 1px 2px rgba(33, 48, 74, 0.03);
}

.chat-input input:hover:not(:disabled) {
  border-color: rgba(33, 48, 74, 0.17);
  background: #ffffff;
}

.chat-input input:focus {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.34);
  box-shadow:
    0 0 0 4px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.12),
    inset 0 1px 0 rgba(255, 255, 255, 0.78);
}

.voice-btn {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.20);
  background: rgba(255, 255, 255, 0.82);
}

.voice-btn:hover:not(:disabled) {
  transform: translateY(-1px);
}

.voice-btn.active,
.send-btn {
  box-shadow:
    0 8px 18px rgba(var(--pet-primary-rgb, 255, 107, 107), 0.18),
    inset 0 1px 0 rgba(255, 255, 255, 0.20);
}

.drop-hint {
  border-color: rgba(var(--pet-primary-rgb, 255, 107, 107), 0.34);
  border-radius: 16px;
  background:
    linear-gradient(135deg, rgba(255, 255, 255, 0.94), rgba(245, 251, 255, 0.88));
}

@media (prefers-reduced-motion: reduce) {
  .chat-bubble,
  .tab-btn,
  .header-action-btn,
  .close-btn,
  .voice-btn,
  .send-btn,
  .clipboard-action-btn,
  .message-action-menu button,
  .confirm-btn {
    animation: none !important;
    transition-duration: 1ms !important;
    transform: none !important;
  }
}

/* ========== @ 提及智能体 ========== */

.mention-menu {
  display: flex;
  flex-direction: column;
  gap: 4px;
  max-height: 220px;
  overflow-y: auto;
  margin-bottom: 8px;
  padding: 6px;
  border: 1px solid rgba(24, 42, 72, 0.10);
  border-radius: 14px;
  background:
    url("../assets/art/paper-grain.webp"),
    linear-gradient(180deg, rgba(255, 255, 255, 0.92), rgba(255, 249, 238, 0.8));
  background-size: 420px 420px, auto;
  box-shadow: 0 12px 24px rgba(24, 42, 72, 0.10);
}

.mention-item {
  display: grid;
  grid-template-columns: 32px minmax(0, 1fr) auto;
  align-items: center;
  gap: 9px;
  width: 100%;
  min-height: 46px;
  padding: 7px 9px;
  border: 1px solid transparent;
  border-radius: 10px;
  background: transparent;
  color: #1c2a48;
  text-align: left;
  cursor: pointer;
  transition: border-color 0.18s ease, background 0.18s ease;
}

.mention-item.active {
  border-color: rgba(204, 112, 82, 0.32);
  background: rgba(204, 112, 82, 0.1);
}

.mention-avatar {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 32px;
  height: 32px;
  border-radius: 9px;
  background: linear-gradient(145deg, rgba(204, 112, 82, 0.18), rgba(255, 255, 255, 0.7));
  font-size: 17px;
}

.mention-main {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.mention-title {
  font-size: 13px;
  font-weight: 600;
  color: #1c2a48;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.mention-desc {
  font-size: 11px;
  color: rgba(24, 42, 72, 0.55);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.mention-hint {
  font-size: 10px;
  color: rgba(24, 42, 72, 0.38);
}

/* 气泡里的 @名字 高亮 */
.bubble-mention {
  display: inline-block;
  padding: 0 5px;
  margin: 0 1px;
  border-radius: 6px;
  background: rgba(204, 112, 82, 0.12);
  color: #c95e3c;
  font-weight: 600;
}

/* 回复归属的智能体徽章 */
.msg-agent-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  margin-bottom: 6px;
  padding: 3px 10px 3px 5px;
  border-radius: 999px;
  background: rgba(24, 42, 72, 0.055);
  border: 1px solid rgba(24, 42, 72, 0.10);
  font-size: 12px;
  color: rgba(24, 42, 72, 0.6);
  width: fit-content;
}

.msg-agent-avatar {
  font-size: 14px;
  line-height: 1;
}

.msg-agent-name {
  font-weight: 600;
}
</style>
