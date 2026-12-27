import { createApp } from "vue";
import { createPinia } from "pinia";
import { getCurrentWindow } from "@tauri-apps/api/window";
import App from "./App.vue";
import { loadWindowView, resolveWindowLabel } from "./services/windowView";

async function bootstrap() {
  if (import.meta.env.DEV) {
    const { installDevTauriMock } = await import("./dev-tauri-mock");
    installDevTauriMock();
  }

  const query = new URLSearchParams(window.location.search).get("window");
  const windowLabel = resolveWindowLabel(query, getCurrentWindow().label);
  const windowView = await loadWindowView(windowLabel);
  const app = createApp(App, { windowLabel, windowView });
  app.config.errorHandler = (err, _instance, info) => {
    console.error("Vue Global Error:", err, info);
  };
  app.use(createPinia());
  app.mount("#app");
}

void bootstrap().catch(error => {
  console.error("Window startup failed:", error);
  const root = document.getElementById("app");
  if (root) root.textContent = "窗口加载失败，请重新打开桌宠。";
});
