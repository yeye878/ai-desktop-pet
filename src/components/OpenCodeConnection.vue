<script setup lang="ts">
import { onMounted, ref } from "vue";
import { invoke } from "@tauri-apps/api/core";

defineProps<{ modelSaved: boolean }>();
defineEmits<{ reset: [] }>();

interface OpenCodeStatus {
  installed: boolean;
  version: string;
  executable: string;
  workspace: string;
  error: string;
}

const status = ref<OpenCodeStatus>();
const busy = ref(false);
const error = ref("");

async function refresh() {
  if (busy.value) return;
  busy.value = true;
  error.value = "";
  try {
    status.value = await invoke<OpenCodeStatus>("check_opencode_status");
    error.value = status.value.error;
  } catch (cause) {
    status.value = undefined;
    error.value = String(cause);
  } finally {
    busy.value = false;
  }
}

async function openConfig() {
  try {
    await invoke("open_opencode_config");
  } catch (cause) {
    error.value = String(cause);
  }
}

onMounted(refresh);
</script>

<template>
  <div class="opencode-connection">
    <strong aria-live="polite">
      {{ busy ? "正在检查 OpenCode…" : status?.installed ? "已检测到 OpenCode " + status.version : "OpenCode 暂不可用" }}
    </strong>
    <p v-if="error" role="alert">{{ error }}</p>
    <dl v-if="status?.installed">
      <dt>程序入口</dt><dd>{{ status.executable }}</dd>
      <dt>工作目录</dt><dd>{{ status.workspace }}</dd>
    </dl>
    <p>在终端用 <code>opencode auth login</code> 配置服务商，用 <code>opencode models</code> 查看模型。
      主对话跟随本机模型，独立窗口可按会话选择模型。</p>
    <p>非交互模式使用本机权限，需确认的操作会被拒绝。桌宠不加载外部插件，也不会自动批准请求。</p>
    <div class="actions">
      <button type="button" :disabled="busy" @click="refresh">刷新状态</button>
      <button type="button" :disabled="!status?.installed" @click="openConfig">打开配置目录</button>
      <button type="button" @click="$emit('reset')">{{ modelSaved ? "已重置" : "重置会话" }}</button>
    </div>
  </div>
</template>

<style scoped>
.opencode-connection { font-size: 13px; line-height: 1.65; overflow-wrap: anywhere; }
p, dt { color: var(--dash-text-secondary, #64748b); font-size: 12px; margin: 6px 0; }
p[role="alert"] { color: var(--dash-danger, #b42318); }
dl { display: grid; grid-template-columns: 64px minmax(0, 1fr); align-items: baseline; padding: 10px 14px; border-radius: 10px; background: var(--dash-control-bg, #f5f7fa); }
dd { margin: 0; }
.actions { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }
button { padding: 6px 12px; border: 1px solid var(--dash-control-border, #d4dae3); border-radius: 8px; color: inherit; background: var(--dash-control-bg, #fff); font: inherit; cursor: pointer; }
button:hover:not(:disabled) { border-color: var(--pet-primary, #38bdf8); }
button:disabled { cursor: default; opacity: .5; }
</style>
