import type { Component } from "vue";

export type AppWindowLabel = "main" | "pet" | "chat" | "context-menu" | "settings" | "voice" | "tool-confirm";

const labels = new Set<string>(["main", "pet", "chat", "context-menu", "settings", "voice", "tool-confirm"]);

/** Query label takes precedence for browser preview and dynamically opened Tauri panels. */
export function resolveWindowLabel(query: string | null | undefined, native: string | null | undefined): AppWindowLabel {
  if (query && labels.has(query)) return query as AppWindowLabel;
  if (native && labels.has(native)) return native as AppWindowLabel;
  return "main";
}

/** Import only the window being mounted; Vite can split each entry into its own chunk. */
export async function loadWindowView(label: AppWindowLabel): Promise<Component> {
  switch (label) {
    case "main": return (await import("../components/Dashboard.vue")).default;
    case "pet": return (await import("../components/PetCanvas.vue")).default;
    case "chat": return (await import("../components/ChatBubble.vue")).default;
    case "context-menu": return (await import("../components/ContextMenu.vue")).default;
    case "settings": return (await import("../components/Settings.vue")).default;
    case "voice": return (await import("../components/VoicePanel.vue")).default;
    case "tool-confirm": return (await import("../components/ToolConfirmPanel.vue")).default;
  }
}
