<script setup lang="ts">
import { useOrchestrationStore } from "../stores/orchestration";
import { nextTick, ref } from "vue";
import {
  getOrchestrationOptions, setOrchestrationOptions, redactSensitiveText,
  type OrchestrationMode, type OrchestrationOptions,
} from "../services/orchestration";

const orchestration = useOrchestrationStore();
const options: { value: OrchestrationMode; label: string; title: string }[] = [
  { value: "direct", label: "普通对话", title: "单智能体直接回答" },
  { value: "collaborative", label: "自由协同", title: "现有 @ 角色自由协同" },
  { value: "adaptive", label: "智能调度", title: "独立评估 → 分级执行 → 独立验收与返工" },
];
async function pick(mode: OrchestrationMode) {
  await orchestration.setMode(mode);
}
const dialog = ref<HTMLDialogElement>();
const draft = ref<OrchestrationOptions>();
const saving = ref(false);
const message = ref("");

async function openOptions() {
  message.value = "";
  draft.value = undefined;
  dialog.value?.showModal();
  try {
    draft.value = await getOrchestrationOptions();
    await nextTick();
    dialog.value?.querySelector("select")?.focus();
  } catch (error) {
    message.value = redactSensitiveText(String(error));
  }
}

async function saveOptions() {
  if (!draft.value || saving.value) return;
  saving.value = true;
  try {
    const current = draft.value;
    await setOrchestrationOptions({
      ...current,
      allow_assessment_fallback: current.read_only_channel === "auto" && current.allow_assessment_fallback,
    });
    dialog.value?.close();
  } catch (error) {
    message.value = redactSensitiveText(String(error));
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <div class="orch-mode-row">
  <div class="orch-mode-picker" role="radiogroup" aria-label="任务组织方式">
    <button
      v-for="option in options"
      :key="option.value"
      type="button"
      role="radio"
      :aria-checked="orchestration.mode === option.value"
      :class="['orch-mode-option', { active: orchestration.mode === option.value }]"
      :title="option.title"
      @click="pick(option.value)"
    >
      {{ option.label }}
    </button>
  </div>
  <button v-if="orchestration.mode === 'adaptive'" class="orch-options-trigger" type="button" @click="openOptions">调度设置</button>
  </div>
  <Teleport to="body">
    <dialog ref="dialog" class="orch-options" aria-labelledby="orch-preferences-title">
      <form @submit.prevent="saveOptions">
        <h3 id="orch-preferences-title">智能调度设置</h3>
        <p>应用于此设备上之后启动的任务。一次可 @ 2 至 4 个执行角色，每人都会分到任务。规划、执行和汇总会增加模型调用。</p>
        <fieldset v-if="draft" :disabled="saving">
          <label class="channel">评估、规划、集成和审核
            <select v-model="draft.read_only_channel">
              <option value="auto">自动选择可用的只读渠道</option>
              <option value="direct_api">仅直连 API</option>
              <option value="claude_code">仅 Claude Code</option>
            </select>
          </label>
          <label v-if="draft.read_only_channel === 'auto'" class="choice">
            <input type="checkbox" v-model="draft.allow_assessment_fallback">
            <span>允许一次备用评估
              <small>评估服务不可用且尚未执行工具时，可切换到直连 API 或 Claude Code。任务内容将发给备用服务，可能额外计费。</small>
            </span>
          </label>
          <p v-else>指定渠道不可用时暂停任务。工作节点仍由分派的智能体执行。</p>
          <label class="choice">
            <input type="checkbox" v-model="draft.allow_workspace_apply">
            <span>允许自动写回 Git 工作区
              <small>仅应用通过检查和审核、且位于节点声明范围内的改动。关闭时仅保留候选草稿。</small>
            </span>
          </label>
        </fieldset>
        <p v-if="message" role="alert">{{ message }}</p>
        <footer>
          <button type="button" @click="dialog?.close()">取消</button>
          <button type="submit" :disabled="!draft || saving">{{ saving ? "保存中…" : "保存设置" }}</button>
        </footer>
      </form>
    </dialog>
  </Teleport>
</template>

<style scoped>
.orch-mode-row { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.orch-options-trigger { background: transparent; border: none; color: #206782; cursor: pointer; font-size: 11px; padding: 3px; }
.orch-options { box-sizing: border-box; margin: auto; width: min(410px, 94vw); max-height: 92vh; border: 1px solid #d9e1e6; border-radius: 14px; padding: 20px; color: #283741; background: #fff; box-shadow: 0 14px 45px #142d4730; font: 14px/1.5 "Microsoft YaHei", sans-serif; }
.orch-options::backdrop { background: #112a4252; }
.orch-options h3 { margin: 0; font-size: 17px; }
.orch-options fieldset { border: 0; padding: 0; margin: 0; min-width: 0; }
.orch-options small, .orch-options p { display: block; color: #566776; font-size: 12px; margin: 4px 0 10px; overflow-wrap: anywhere; }
.orch-options label { display: flex; gap: 8px; margin-top: 12px; font-weight: 600; }
.orch-options .channel { flex-direction: column; }
.orch-options select { font: inherit; font-weight: normal; padding: 7px; background: #f5f8fa; border: 1px solid #cbd6df; color: inherit; border-radius: 6px; }
.orch-options .choice { align-items: flex-start; padding-top: 12px; border-top: 1px solid #e3e9ed; }
.orch-options input { accent-color: #226e88; margin-top: 4px; }
.orch-options small { font-weight: normal; }
.orch-options footer { margin-top: 15px; display: flex; justify-content: flex-end; gap: 8px; }
.orch-options button { border-radius: 6px; padding: 7px 14px; color: #29445b; background: #edf3f6; border: none; cursor: pointer; }
.orch-options button[type=submit] { background: #196b88; color: white; }
.orch-options button:disabled { opacity: .6; }
.orch-options [role=alert] { color: #a63429; }
.orch-mode-picker { display: inline-flex; gap: 2px; padding: 2px; border: 1px solid #d5d8de; border-radius: 6px; background: #f4f5f7; }
.orch-mode-option { border: 0; background: transparent; border-radius: 4px; padding: 3px 10px; font-size: 11px; color: #5f6368; cursor: pointer; }
.orch-mode-option.active { background: #fff; color: #267a9c; font-weight: 600; box-shadow: 0 1px 2px rgba(0, 0, 0, .08); }
</style>