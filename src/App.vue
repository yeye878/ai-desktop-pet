<script setup lang="ts">
import { onMounted, onUnmounted, ref, watch, type Component } from "vue";
import type { AppWindowLabel } from "./services/windowView";
import { invoke } from "@tauri-apps/api/core";
import { LogicalSize, PhysicalPosition, PhysicalSize } from "@tauri-apps/api/dpi";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { cursorPosition, getCurrentWindow, monitorFromPoint, UserAttentionType } from "@tauri-apps/api/window";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { register, unregister } from "@tauri-apps/plugin-global-shortcut";
import { resolveSkinId, usePetStore } from "./stores/pet";
import {
  DEFAULT_VOICE_SETTINGS,
  parseVoiceSettings,
  type VoiceSettings,
} from "./services/voice";
import {
  getActiveCustomPixelPetAsset,
  setActiveCustomPixelPetAsset,
} from "./services/customPixelPetAssets";
import { isPetCanvasPoint } from "./services/petHitTest";
import { createCoalescedTask } from "./services/coalescedTask";
import { clampPanel, monitorWorkArea, panelBesidePet, safeScale, type Point, type Rect } from "./services/windowGeometry";
import { PET_CHARACTER_SETTING_KEY, resolvePetCharacterId } from "./services/petCharacters";
import { subscribePendingInteraction, type AskUserPayload } from "./services/pendingInteractions";

type PanelLabel = Exclude<AppWindowLabel, "main" | "pet">;
type WindowHandle = ReturnType<typeof getCurrentWindow> | WebviewWindow;
type ToolConfirmPayload = {
  id: string;
  tool_name: string;
  arguments: string;
  summary?: string;
  command?: string | null;
  path?: string | null;
};

const PET_W = 120;
const PET_H = 140;
const PANEL_GAP = 8;
const PANEL_SPECS: Record<PanelLabel, { width: number; height: number; title: string }> = {
  chat: { width: 340, height: 400, title: "AI Desktop Pet Chat" },
  "context-menu": { width: 170, height: 320, title: "AI Desktop Pet Menu" },
  settings: { width: 380, height: 460, title: "AI Desktop Pet Settings" },
  "tool-confirm": { width: 390, height: 350, title: "AI Desktop Pet Tool Confirm" },
  voice: { width: 430, height: 520, title: "AI Desktop Pet Voice" },
};
const VOICE_SETTINGS_KEY = "voice_settings";
// main.ts resolves the window and loads its view before mounting, preserving
// the normal synchronous parent/child mount order.
const { windowLabel: currentLabel, windowView } = defineProps<{ windowLabel: AppWindowLabel; windowView: Component }>();
const currentWindow = getCurrentWindow();
const petStore = usePetStore();
const isDraggingPet = ref(false);
let cursorHitTestTimer: ReturnType<typeof setInterval> | null = null;
let lastIgnoreCursorEvents: boolean | null = null;
let unlistenAppearanceChanged: UnlistenFn | null = null;
let unlistenFocusChanged: UnlistenFn | null = null;
let unlistenMoved: UnlistenFn | null = null;
let unlistenOpenVoice: UnlistenFn | null = null;
let unlistenVoiceSettingsChanged: UnlistenFn | null = null;
const ownerConfirm = ref<ToolConfirmPayload | null>(null);
const ownerQuestion = ref<AskUserPayload | null>(null);
let stopOwnerConfirm: (() => void) | undefined;
let stopOwnerQuestion: (() => void) | undefined;
let confirmationWindowQueue = Promise.resolve();
watch(ownerConfirm, (payload) => {
  if (currentLabel !== "main") return;
  confirmationWindowQueue = confirmationWindowQueue.catch(() => {}).then(async () => {
    if (ownerConfirm.value?.id !== payload?.id) return;
    if (payload) await openToolConfirmPanel(payload);
    else await (await WebviewWindow.getByLabel("tool-confirm"))?.hide();
  }).catch((error) => console.error("打开工具确认窗口失败", error));
});
watch(ownerQuestion, (payload) => {
  if (currentLabel !== "main" || !payload) return;
  void revealQuestionWindow(payload.id).catch((error) => console.error("显示用户问题失败", error));
});
let registeredVoiceShortcut = "";
let voiceShortcutRegistration = Promise.resolve();

function panelUrl(label: PanelLabel) {
  const baseUrl = window.location.href.split("#")[0].split("?")[0];
  return `${baseUrl}?window=${label}`;
}

async function getPetWindow(): Promise<WindowHandle | null> {
  return await WebviewWindow.getByLabel("pet");
}

type PanelPlacement = { point: Point; scale: number };
type PetAnchor = { rect: Rect; scale: number; area?: Rect };

async function getPetAnchor(): Promise<PetAnchor> {
  const petWindow = await getPetWindow();
  if (!petWindow) return { rect: { x: 200, y: 200, width: PET_W, height: PET_H }, scale: 1 };
  const [pos, rawScale] = await Promise.all([
    petWindow.outerPosition(),
    petWindow.scaleFactor().catch(() => window.devicePixelRatio || 1),
  ]);
  const scale = safeScale(rawScale);
  const rect = { x: pos.x, y: pos.y, width: PET_W * scale, height: PET_H * scale };
  const monitor = await monitorFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2).catch(() => null);
  return { rect, scale: safeScale(monitor?.scaleFactor ?? scale), area: monitorWorkArea(monitor) };
}

function placementBesidePet(label: "chat" | "settings", pet: PetAnchor): PanelPlacement {
  const spec = PANEL_SPECS[label];
  const size = { width: spec.width * pet.scale, height: spec.height * pet.scale };
  return { point: panelBesidePet(pet.rect, size, PANEL_GAP * pet.scale, pet.area), scale: pet.scale };
}

async function getCursorPlacement(label: PanelLabel): Promise<PanelPlacement> {
  const [cursor, rawScale] = await Promise.all([
    cursorPosition(),
    currentWindow.scaleFactor().catch(() => window.devicePixelRatio || 1),
  ]);
  const monitor = await monitorFromPoint(cursor.x, cursor.y).catch(() => null);
  const scale = safeScale(monitor?.scaleFactor ?? rawScale);
  const spec = PANEL_SPECS[label];
  return { point: clampPanel(cursor, { width: spec.width * scale, height: spec.height * scale }, monitorWorkArea(monitor)), scale };
}

function positionPanel(win: WebviewWindow, label: PanelLabel, placement: PanelPlacement) {
  const spec = PANEL_SPECS[label];
  return win.setPosition(new PhysicalPosition(placement.point.x, placement.point.y)).then(() =>
    win.setSize(new PhysicalSize(Math.round(spec.width * placement.scale), Math.round(spec.height * placement.scale))));
}

function initialPanelPosition(placement: PanelPlacement) {
  return { x: Math.round(placement.point.x / placement.scale), y: Math.round(placement.point.y / placement.scale) };
}

function correctNewPanelPosition(win: WebviewWindow, label: PanelLabel, placement: PanelPlacement) {
  // New window options use logical coordinates; correct the final position in
  // physical pixels after creation, particularly for mixed-DPI displays.
  void win.once("tauri://created", () => {
    void positionPanel(win, label, placement).catch(() => {});
  }).catch(() => {});
}

async function openPanel(label: PanelLabel, placement?: PanelPlacement) {
  const spec = PANEL_SPECS[label];
  const existing = await WebviewWindow.getByLabel(label);
  if (existing) {
    if (label === "voice" || !placement) {
      await existing.setSize(new LogicalSize(spec.width, spec.height));
      await existing.setIgnoreCursorEvents(false).catch(() => {});
      await existing.center();
    } else {
      await positionPanel(existing, label, placement);
    }
    await existing.setAlwaysOnTop(true);
    await existing.show();
    await existing.setFocus();
    return existing;
  }

  const created = new WebviewWindow(label, {
    url: panelUrl(label),
    ...(placement ? initialPanelPosition(placement) : { center: true }),
    width: spec.width,
    height: spec.height,
    title: spec.title,
    transparent: true,
    decorations: false,
    alwaysOnTop: true,
    resizable: false,
    skipTaskbar: true,
    shadow: false,
    focus: true,
    parent: "pet",
  });
  if (placement) correctNewPanelPosition(created, label, placement);
  return created;
}

async function closePanel(label: PanelLabel) {
  const win = await WebviewWindow.getByLabel(label);
  if (label === "context-menu") {
    await win?.hide();
  } else {
    await win?.close();
  }
}

async function toggleChat() {
  const existing = await WebviewWindow.getByLabel("chat");
  if (existing) {
    await existing.close();
    return;
  }

  const pet = await getPetAnchor();
  await openPanel("chat", placementBesidePet("chat", pet));
}

async function openContextMenu(e: MouseEvent) {
  e.preventDefault();
  e.stopPropagation();

  await openPanel("context-menu", await getCursorPlacement("context-menu"));
}

async function openSettingsPanel(tab = "appearance") {
  const pet = await getPetAnchor();
  const spec = PANEL_SPECS["settings"];
  const placement = placementBesidePet("settings", pet);

  const existing = await WebviewWindow.getByLabel("settings");
  if (existing) {
    await positionPanel(existing, "settings", placement);
    await existing.setAlwaysOnTop(true);
    await existing.show();
    await existing.setFocus();
    await existing.emit("switch-tab", tab);
    await closePanel("context-menu");
    return;
  }

  const baseUrl = window.location.href.split("#")[0].split("?")[0];
  const url = `${baseUrl}?window=settings&tab=${tab}`;

  const created = new WebviewWindow("settings", {
    url,
    ...initialPanelPosition(placement),
    width: spec.width,
    height: spec.height,
    title: spec.title,
    transparent: true,
    decorations: false,
    alwaysOnTop: true,
    resizable: false,
    skipTaskbar: true,
    shadow: false,
    focus: true,
    parent: "pet",
  });
  correctNewPanelPosition(created, "settings", placement);

  await closePanel("context-menu");
}

async function openVoicePanel() {
  const voicePanel = await openPanel("voice");
  await closePanel("context-menu");
  window.setTimeout(() => {
    void voicePanel.emit("voice-start-listening").catch(() => {});
  }, 150);
}

async function openToolConfirmPanel(payload: ToolConfirmPayload) {
  const spec = PANEL_SPECS["tool-confirm"];
  const baseUrl = window.location.href.split("#")[0].split("?")[0];
  const url = `${baseUrl}?window=tool-confirm&request=${encodeURIComponent(payload.id)}`;
  const size = new LogicalSize(spec.width, spec.height);
  const focused = await isChatWindowFocused();
  const existing = await WebviewWindow.getByLabel("tool-confirm");
  if (ownerConfirm.value?.id !== payload.id) return;
  // Focused chat surfaces already have an inline confirmation. Reuse a
  // separate window only when the user is working outside those surfaces.
  if (focused) { await existing?.hide(); return; }
  if (existing) {
    await existing.setSize(size);
    await existing.setIgnoreCursorEvents(false);
    await existing.setAlwaysOnTop(false);
    if (ownerConfirm.value?.id !== payload.id) return;
    await existing.emit("tool-confirm-payload", payload);
    await existing.show();
    await requestUserAttentionSafely(existing);
    await sendToolConfirmNotification(payload);
    return;
  }

  new WebviewWindow("tool-confirm", {
    url,
    width: spec.width,
    height: spec.height,
    title: spec.title,
    center: true,
    transparent: false,
    decorations: false,
    alwaysOnTop: false,
    resizable: false,
    skipTaskbar: false,
    shadow: true,
    focus: false,
  });
  await sendToolConfirmNotification(payload);
}

/// 当前窗口是否是 chat 或 main (用户在使用 AI 对话)
async function isChatWindowFocused(): Promise<boolean> {
  for (const label of ["main", "chat"]) {
    try {
      const win = await WebviewWindow.getByLabel(label);
      if (await win?.isFocused()) return true;
    } catch { /* A chat window can close during focus detection. */ }
  }
  return false;
}

async function revealQuestionWindow(id: string) {
  if (await isChatWindowFocused() || ownerQuestion.value?.id !== id) return;
  const main = await WebviewWindow.getByLabel("main");
  if (!main || ownerQuestion.value?.id !== id) return;
  await main.unminimize();
  await main.show();
  await requestUserAttentionSafely(main);
}

async function requestUserAttentionSafely(win: WebviewWindow) {
  try {
    await win.requestUserAttention(UserAttentionType.Critical);
  } catch {
    // 某些平台/窗口不支持, 静默失败
  }
}

async function sendToolConfirmNotification(payload: ToolConfirmPayload) {
  try {
    await invoke("send_tool_confirm_notification", {
      summary: payload.summary,
      toolName: payload.tool_name,
    });
  } catch (err) {
    console.warn("send_tool_confirm_notification failed:", err);
  }
}

async function closeCurrentWindow() {
  if (currentLabel === "voice") {
    await currentWindow.setIgnoreCursorEvents(true).catch(() => {});
  }
  if (currentLabel === "context-menu" || currentLabel === "tool-confirm") {
    await currentWindow.hide();
  } else {
    await currentWindow.close();
  }
}

async function repositionOpenPanels() {
  if (currentLabel !== "pet") return;

  const pet = await getPetAnchor();
  const [chat, settings] = await Promise.all([
    WebviewWindow.getByLabel("chat"),
    WebviewWindow.getByLabel("settings"),
  ]);

  const move = (win: WebviewWindow | null, label: "chat" | "settings") => {
    if (!win) return;
    const { point } = placementBesidePet(label, pet);
    return win.setPosition(new PhysicalPosition(point.x, point.y));
  };
  await Promise.all([move(chat, "chat"), move(settings, "settings")]);
}

async function hydrateAppearance() {
  try {
    petStore.skin = resolveSkinId(await invoke<string>("get_skin"));
  } catch {
    // Keep local defaults if persisted settings are unavailable.
  }

  try {
    petStore.fontColor = await invoke<string>("get_font_color");
  } catch {
    // Keep local defaults if persisted settings are unavailable.
  }

  try {
    petStore.userAvatar = await invoke<string>("get_user_avatar");
  } catch {
    // Keep local defaults if persisted settings are unavailable.
  }

  try {
    petStore.character = resolvePetCharacterId(await invoke<string>("get_setting_value", {
      key: PET_CHARACTER_SETTING_KEY,
    }));
  } catch {
    // Keep local defaults if persisted settings are unavailable.
  }

  try {
    petStore.customPixelPetAsset = await getActiveCustomPixelPetAsset();
    if (petStore.character === "custom-pixel" && !petStore.customPixelPetAsset) {
      petStore.character = "classic";
      await setActiveCustomPixelPetAsset(null).catch(() => null);
    }
  } catch {
    petStore.customPixelPetAsset = null;
    if (petStore.character === "custom-pixel") {
      petStore.character = "classic";
    }
  }
}

async function loadVoiceSettings(): Promise<VoiceSettings> {
  try {
    return parseVoiceSettings(await invoke<string>("get_setting_value", {
      key: VOICE_SETTINGS_KEY,
    }));
  } catch {
    return { ...DEFAULT_VOICE_SETTINGS };
  }
}

async function registerVoiceShortcut() {
  if (currentLabel !== "main") return;

  const settings = await loadVoiceSettings();
  const shortcut = (settings.shortcut || DEFAULT_VOICE_SETTINGS.shortcut).trim();
  if (shortcut === registeredVoiceShortcut) return;

  if (!shortcut) {
    if (registeredVoiceShortcut) {
      await unregister(registeredVoiceShortcut).catch(() => {});
      registeredVoiceShortcut = "";
    }
    return;
  }

  const previousShortcut = registeredVoiceShortcut;

  try {
    await register(shortcut, (event) => {
      if (event.state === "Pressed") {
        void openVoicePanel();
      }
    });
    registeredVoiceShortcut = shortcut;
    if (previousShortcut) {
      await unregister(previousShortcut).catch(() => {});
    }
  } catch (err) {
    console.warn("Failed to register voice shortcut", err);
  }
}

function queueVoiceShortcutRegistration() {
  voiceShortcutRegistration = voiceShortcutRegistration
    .catch(() => {})
    .then(() => registerVoiceShortcut());
  void voiceShortcutRegistration;
}

async function unregisterVoiceShortcut() {
  await voiceShortcutRegistration.catch(() => {});
  if (registeredVoiceShortcut) {
    await unregister(registeredVoiceShortcut).catch(() => {});
    registeredVoiceShortcut = "";
  }
}

function isPetBodyPoint(px: number, py: number) {
  return isPetCanvasPoint(px, py, petStore.character, petStore.state, petStore.position);
}

async function setPetWindowIgnoresCursorEvents(ignore: boolean) {
  if (lastIgnoreCursorEvents === ignore) return;

  try {
    await currentWindow.setIgnoreCursorEvents(ignore);
    lastIgnoreCursorEvents = ignore;
  } catch {
    lastIgnoreCursorEvents = null;
  }
}

async function updatePetWindowHitTest() {
  if (currentLabel !== "pet") return;

  if (isDraggingPet.value) {
    await setPetWindowIgnoresCursorEvents(false);
    return;
  }

  const scale = window.devicePixelRatio || 1;
  const [cursor, position] = await Promise.all([cursorPosition(), currentWindow.outerPosition()]);
  const px = (cursor.x - position.x) / scale;
  const py = (cursor.y - position.y) / scale;
  // The drag may have started while the cursor/window IPC was in flight.
  await setPetWindowIgnoresCursorEvents(!isDraggingPet.value && !isPetBodyPoint(px, py));
}

const hitTestPolling = createCoalescedTask(updatePetWindowHitTest);
const panelRepositioning = createCoalescedTask(repositionOpenPanels);

function setPetDragging(dragging: boolean) {
  isDraggingPet.value = dragging;
  hitTestPolling.request();
}

// === 桌宠窗口管理 (从 Dashboard 触发) ===
async function openPetWindow() {
  const existing = await WebviewWindow.getByLabel("pet");
  if (existing) {
    await existing.show();
    await existing.setFocus();
    return;
  }

  const baseUrl = window.location.href.split("#")[0].split("?")[0];
  const url = `${baseUrl}?window=pet`;

  new WebviewWindow("pet", {
    url,
    width: 120,
    height: PET_H,
    transparent: true,
    decorations: false,
    alwaysOnTop: true,
    resizable: false,
    skipTaskbar: true,
    shadow: false,
    focus: false,
    title: "AI Desktop Pet",
  });
}

async function closePetWindow() {
  // Close child panels first
  await Promise.all([
    closePanel("chat"),
    closePanel("context-menu"),
    closePanel("settings"),
  ]);
  const petWin = await WebviewWindow.getByLabel("pet");
  if (petWin) {
    await petWin.close();
  }
  // 通知控制台
  await currentWindow.emit("pet-window-closed");
}

async function openDashboard() {
  const mainWin = await WebviewWindow.getByLabel("main");
  if (mainWin) {
    await mainWin.show();
    await mainWin.setFocus();
  }
  await closePanel("context-menu");
}

onMounted(async () => {
  await hydrateAppearance();
  unlistenAppearanceChanged = await currentWindow.listen("appearance-changed", () => {
    void hydrateAppearance();
  });

  if (currentLabel === "context-menu") {
    unlistenFocusChanged = await currentWindow.onFocusChanged(({ payload: focused }) => {
      if (!focused) currentWindow.hide();
    });
  }

  // Pet window: hit test + panel repositioning
  if (currentLabel === "pet") {
    unlistenOpenVoice = await listen("open-voice-panel", () => {
      void openVoicePanel();
    });

    unlistenMoved = await currentWindow.onMoved(() => {
      panelRepositioning.request();
    });
    hitTestPolling.request();
    cursorHitTestTimer = setInterval(hitTestPolling.request, 50);
  }

  // Main (Dashboard) window: voice shortcut registration
  if (currentLabel === "main") {
    unlistenOpenVoice = await listen("open-voice-panel", () => {
      void openVoicePanel();
    });
    unlistenVoiceSettingsChanged = await listen("voice-settings-changed", () => {
      queueVoiceShortcutRegistration();
    });
    stopOwnerConfirm = subscribePendingInteraction("tool", ownerConfirm);
    stopOwnerQuestion = subscribePendingInteraction("question", ownerQuestion);
    window.addEventListener("voice-settings-changed", queueVoiceShortcutRegistration);
    queueVoiceShortcutRegistration();

    // Auto-launch pet on startup
    setTimeout(() => {
      openPetWindow();
    }, 500);
  }
});

onUnmounted(() => {
  if (cursorHitTestTimer) clearInterval(cursorHitTestTimer);
  unlistenAppearanceChanged?.();
  unlistenFocusChanged?.();
  unlistenMoved?.();
  unlistenOpenVoice?.();
  unlistenVoiceSettingsChanged?.();
  stopOwnerConfirm?.();
  stopOwnerQuestion?.();
  if (currentLabel === "main") {
    window.removeEventListener("voice-settings-changed", queueVoiceShortcutRegistration);
    void unregisterVoiceShortcut();
  }
  if (currentLabel === "pet") {
    void panelRepositioning.stop();
    // Drain any native click-through write before restoring pointer input.
    void hitTestPolling.stop().then(() => setPetWindowIgnoresCursorEvents(false));
  }
});
</script>

<template>
  <div :class="['window-root', `window-${currentLabel}`]">
    <!-- Dashboard 控制台 (main 窗口) -->
    <component
      :is="windowView"
      v-if="currentLabel === 'main'"
      @open-pet="openPetWindow"
      @close-pet="closePetWindow"
    />

    <!-- 桌宠本体 (pet 子窗口) -->
    <component
      :is="windowView"
      v-else-if="currentLabel === 'pet'"
      @click="toggleChat"
      @contextmenu="openContextMenu"
      @dragging="setPetDragging"
    />

    <component
      :is="windowView"
      v-else-if="currentLabel === 'chat'"
      @close="closeCurrentWindow"
    />

    <component
      :is="windowView"
      v-else-if="currentLabel === 'context-menu'"
      @close="closeCurrentWindow"
      @open-settings="openSettingsPanel"
      @open-dashboard="openDashboard"
    />

    <component
      :is="windowView"
      v-else-if="currentLabel === 'settings'"
      @close="closeCurrentWindow"
    />

    <component
      :is="windowView"
      v-else-if="currentLabel === 'voice'"
      @close="closeCurrentWindow"
    />

    <component
      :is="windowView"
      v-else-if="currentLabel === 'tool-confirm'"
      @close="closeCurrentWindow"
    />
  </div>
</template>

<style>
html,
body,
#app {
  width: 100%;
  height: 100%;
  margin: 0;
  overflow: hidden;
  background: transparent;
}

.window-root {
  width: 100vw;
  height: 100vh;
  position: relative;
  user-select: none;
  overflow: hidden;
}

/* Dashboard 窗口不需要透明背景 */
.window-main {
  background: var(--dash-shell-bg, #f8fbff);
}
</style>
