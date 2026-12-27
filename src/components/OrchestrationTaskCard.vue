<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useOrchestrationStore } from "../stores/orchestration";
import {
  BACKEND_LABELS,
  DIFFICULTY_LABELS,
  isInFlightState,
  redactSensitiveText,
  RESUMABLE_STATES,
  ROLE_KIND_LABELS,
  resolveRunFeedback,
  STATE_LABELS,
  type RunFeedback,
} from "../services/orchestration";
import AgentActivity from "./AgentActivity.vue";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{ sessionId: string }>();
const orchestration = useOrchestrationStore();
const actionBusy = ref(false);
const actionError = ref("");
const run = computed(() => orchestration.activeRun(props.sessionId));
const running = computed(() => !!run.value && isInFlightState(run.value.state));
const resumable = computed(() => !!run.value && RESUMABLE_STATES.includes(run.value.state));
const policy = computed(() => run.value?.policy ?? null);
const workNodes = computed(() => run.value?.nodes.filter((n) => n.kind === "work") ?? []);
const planNode = computed(() => run.value?.nodes.find((n) => n.kind === "plan"));
const integrateNode = computed(() => run.value?.nodes.find((n) => n.kind === "integrate"));
const assessDone = computed(() => run.value?.nodes.find((n) => n.node_id === "assess")?.state === "completed");
const workDone = computed(() => workNodes.value.length > 0 && workNodes.value.every((n) => n.state === "completed"));
const reviewNode = computed(() => run.value?.nodes.find((n) => n.node_id === "review-final"));
const latestReview = computed(() => run.value?.reviews[run.value.reviews.length - 1]);
const blockingCount = computed(() => latestReview.value?.issues.filter((i) => i.severity !== "minor").length ?? 0);

// 诊断字段全部可选：旧后端/旧快照没有时保持现有展示并回退到 status_message。
const plan = computed(() => run.value?.plan ?? null);
const planDecision = computed(() => {
  const decision = plan.value?.decision;
  return typeof decision === "string" ? decision : "";
});
const remainingInvocations = computed(() => {
  const value = run.value?.remaining_invocations;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
});
const planPhaseLabel = computed(() => {
  if (planDecision.value === "fallback_single") return "计划回退";
  if (planDecision.value === "blocked") return "计划受阻";
  if (planDecision.value === "accepted") return "计划已采纳";
  if (planDecision.value === "single_by_policy") return "单执行者";
  return "生成计划";
});
const planPhaseDone = computed(() => {
  if (planDecision.value === "fallback_single" || planDecision.value === "blocked") return false;
  if (planDecision.value === "accepted" || planDecision.value === "single_by_policy") return true;
  return planNode.value?.state === "completed";
});
const streams = computed(() => (run.value ? orchestration.streams(run.value.run_id) : []));
const collectingEvidence = computed(() => run.value?.state === "executing" && (
  streams.value.some((s) => s.roleKind === "validate" && s.status === "running") ||
  run.value.invocations?.some((i) => i.role_kind === "validate" && i.finished_at_ms === null)
));
const reworkHint = computed(() => {
  const current = run.value;
  if (!current || collectingEvidence.value || !["executing", "integrating"].includes(current.state)) return "";
  const round = current.nodes.reduce((max, node) => Math.max(max, node.rework_round ?? 0), 0);
  if (!round) return "";
  const issues = blockingCount.value ? `审核发现 ${blockingCount.value} 项需要修改，` : "";
  return `${issues}正在返工（${round}/${policy.value?.max_rework ?? 2}）`;
});
const stageHint = computed(() => {
  const current = run.value;
  if (!current || !running.value) return "";
  const hints: Record<string, string> = {
    queued: "已排队，等待开始",
    assessing: "正在判断任务范围和验收要求",
    planning: "正在拆分任务并校验依赖",
    executing: collectingEvidence.value ? "正在以只读方式补充验收证据，保留原成果" : "正在执行任务并收集证据",
    integrating: "正在集成各执行者产物",
    validating: "正在核对交付物与证据",
    reviewing: "正在独立审核当前成果",
    cancelling: "正在停止剩余调用，已发生的改动会保留",
  };
  return hints[current.state] || "";
});
const statusMessage = computed(() => redactSensitiveText(run.value?.status_message || ""));
/** 可操作原因：计划回退 > 原因码映射 > 计划原因解释 > run.status_message 回退（逻辑见 resolveRunFeedback）。 */
const feedback = computed<RunFeedback | null>(() => (run.value ? resolveRunFeedback(run.value) : null));

const handoff = computed(() => (run.value ? orchestration.handoff(run.value.run_id) : undefined));
const primaryAssignee = computed(() => {
  const node = run.value?.state === "integrating" ? integrateNode.value : workNodes.value[0];
  if (node?.assigned_agent_name) {
    return {
      id: node.assigned_agent_id || "",
      name: node.assigned_agent_name,
      avatar: node.assigned_agent_avatar || "🤖",
      backend: node.assigned_backend || "",
      reason: node.assigned_agent_id === handoff.value?.recommendedAgentId ? handoff.value?.recommendedReason || "" : "",
    };
  }
  if (handoff.value) {
    return {
      id: handoff.value.recommendedAgentId,
      name: handoff.value.recommendedAgentName,
      avatar: handoff.value.recommendedAgentAvatar,
      backend: handoff.value.recommendedBackend,
      reason: handoff.value.recommendedReason,
    };
  }
  return null;
});

const userProcessToggle = ref<boolean | null>(null);
watch(() => run.value?.run_id, () => {
  userProcessToggle.value = null;
  actionError.value = "";
});
const showProcess = computed(() => {
  if (userProcessToggle.value !== null) return userProcessToggle.value;
  return running.value;
});

function toggleProcess() {
  userProcessToggle.value = !showProcess.value;
}

function agentIconName(agentId: string, fallbackAvatar: string): string {
  if (agentId === "main") return "brand-pet";
  if (agentId === "builtin-claude") return "claude";
  if (agentId === "builtin-codex") return "codex";
  if (agentId === "builtin-opencode") return "opencode";
  if (agentId === "builtin-dsh") return "dsh";
  return fallbackAvatar || "🤖";
}

function backendLabel(backend: string): string {
  return BACKEND_LABELS[backend] || backend;
}

function roleLabel(roleKind: string): string {
  return ROLE_KIND_LABELS[roleKind] || roleKind;
}

function streamPlaceholder(roleKind: string): string {
  if (roleKind === "assess") return "正在评估任务难度、风险与匹配合适智能体…";
  if (roleKind === "plan") return "正在拆解子任务计划与分配执行者…";
  if (roleKind === "review" || roleKind === "review_action") return "正在独立核对产物与工具证据…";
  if (roleKind === "validate") return "正在以只读方式核对原成果并补充证据…";
  if (roleKind === "integrate") return "正在汇总并集成各执行者产物…";
  return "正在思考与执行任务…";
}

async function stop() {
  if (!run.value || actionBusy.value) return;
  actionBusy.value = true;
  actionError.value = "";
  try {
    const ok = await orchestration.cancel(run.value.run_id);
    if (!ok) {
      const latest = orchestration.runs[run.value.run_id];
      if (!latest || isInFlightState(latest.state) || RESUMABLE_STATES.includes(latest.state)) {
        actionError.value = "停止未生效，请刷新后重试";
      }
    }
  } catch (err) {
    actionError.value = redactSensitiveText(err instanceof Error ? err.message : String(err));
  } finally {
    actionBusy.value = false;
  }
}
async function resume() {
  if (!run.value || actionBusy.value) return;
  actionBusy.value = true;
  actionError.value = "";
  try {
    await orchestration.resume(run.value.run_id);
  } catch (err) {
    actionError.value = redactSensitiveText(err instanceof Error ? err.message : String(err));
  } finally {
    actionBusy.value = false;
  }
}
function openDetail() {
  if (run.value) orchestration.detailRunId = run.value.run_id;
}
</script>

<template>
  <div v-if="run" :class="['orch-task-card', run.state]">
    <header class="orch-task-head">
      <strong>智能调度</strong>
      <span v-if="policy" class="orch-task-tag">{{ DIFFICULTY_LABELS[policy.difficulty] }}任务</span>
      <span v-if="policy" class="orch-task-tag risk">{{ policy.risk }}</span>
      <span v-if="policy?.force_review" class="orch-task-tag review">需要独立审核</span>
      <span v-if="primaryAssignee" class="orch-task-tag assignee">
        <AppIcon :name="agentIconName(primaryAssignee.id, primaryAssignee.avatar)" :size="11" />
        <span>{{ primaryAssignee.name }}</span>
      </span>
      <span v-if="remainingInvocations !== null" :class="['orch-task-budget', { low: remainingInvocations <= 2 }]">
        剩余调用 {{ remainingInvocations }} 次
      </span>
      <span class="orch-task-state">{{ STATE_LABELS[run.state] }}</span>
    </header>
    <div class="orch-task-phases">
      <span :class="{ done: assessDone }">{{ assessDone ? "✓" : "●" }} 任务评估</span>
      <span
        v-if="planNode || planDecision"
        :class="{ done: planPhaseDone, fallback: planDecision === 'fallback_single' || planDecision === 'blocked' }"
      >
        {{ planPhaseDone ? "✓" : "●" }} {{ planPhaseLabel }}
      </span>
      <span :class="{ done: workDone }">{{ workDone ? "✓" : "●" }} 执行</span>
      <span v-if="integrateNode" :class="{ done: integrateNode.state === 'completed' }">
        {{ integrateNode.state === "completed" ? "✓" : "●" }} 集成
      </span>
      <span v-if="reviewNode" :class="{ done: reviewNode.state === 'completed' && latestReview?.verdict === 'pass' }">
        {{ latestReview?.verdict === "pass" ? "✓" : "●" }} 独立审核
      </span>
    </div>
    <p v-if="stageHint" class="orch-task-stage">{{ stageHint }}</p>
    <p v-if="feedback" :class="['orch-task-feedback', feedback.tone]">
      {{ feedback.text }}
      <span v-if="feedback.detail" class="orch-task-feedback-detail">· {{ feedback.detail }}</span>
    </p>
    <p v-if="feedback?.extra" class="orch-task-feedback warn extra">{{ feedback.extra }}</p>
    <p v-if="workNodes.length > 1" class="orch-task-handoff">
      执行进度 {{ workNodes.filter(n => n.state === "completed").length }} / {{ workNodes.length }} ·
      {{ [...new Set(workNodes.map(n => n.assigned_agent_name).filter(Boolean))].join("、") }}
    </p>
    <p v-else-if="assessDone && primaryAssignee" class="orch-task-handoff">
      交由 <strong>{{ primaryAssignee.name }}</strong>
      <span v-if="primaryAssignee.backend" class="orch-task-backend">（{{ backendLabel(primaryAssignee.backend) }}）</span>
      执行<span v-if="primaryAssignee.reason"> · {{ primaryAssignee.reason }}</span>
    </p>
    <div v-if="showProcess && streams.length" class="orch-task-streams">
      <section v-for="stream in streams" :key="stream.invocationId" class="orch-stream-item">
        <header class="orch-stream-head">
          <AppIcon :name="agentIconName(stream.agentId, stream.agentAvatar)" :size="12" />
          <strong>{{ stream.agentName }}</strong>
          <span class="orch-stream-role">{{ roleLabel(stream.roleKind) }}</span>
          <span class="orch-stream-backend">{{ backendLabel(stream.backend) }}</span>
          <span :class="['orch-stream-state', stream.status]">
            {{ stream.status === "running" ? "进行中" : stream.status === "completed" ? "已完成" : "失败" }}
          </span>
        </header>
        <p v-if="stream.status === 'running' && !stream.items.length" class="orch-stream-placeholder">
          {{ streamPlaceholder(stream.roleKind) }}
        </p>
        <AgentActivity
          v-if="stream.items.length || stream.status === 'running'"
          :items="stream.items"
          :active="stream.status === 'running'"
          compact
          hide-stop
        />
        <p v-if="stream.error" class="orch-stream-error">{{ stream.error }}</p>
      </section>
    </div>
    <p v-if="reworkHint" class="orch-task-note">{{ reworkHint }}</p>
    <p v-if="statusMessage && !running && run.state !== 'succeeded' && statusMessage !== feedback?.text" class="orch-task-note">{{ statusMessage }}</p>
    <p v-if="actionError" class="orch-task-note error">{{ actionError }}</p>
    <p v-if="run.state === 'succeeded'" class="orch-task-note ok">验收通过 · 交付版本 v{{ run.artifacts[run.artifacts.length - 1]?.revision ?? 1 }}</p>
    <footer class="orch-task-actions">
      <button v-if="streams.length" type="button" @click="toggleProcess">{{ showProcess ? "收起过程" : "过程记录" }}</button>
      <button v-if="run.state === 'waiting_input'" type="button" class="check-text" @click="openDetail">核对并验收</button>
      <button v-else type="button" @click="openDetail">查看详情</button>
      <button v-if="latestReview && latestReview.issues.length" type="button" @click="openDetail">查看问题</button>
      <button v-if="resumable && run.state !== 'waiting_input'" type="button" :disabled="actionBusy" title="按原需求重新评估和执行，可能产生新的调用" @click="resume">重新执行</button>
      <button v-if="resumable" type="button" class="stop" :disabled="actionBusy" @click="stop">放弃</button>
      <button v-if="running" type="button" class="stop" :disabled="actionBusy" @click="stop">停止</button>
    </footer>
  </div>
</template>

<style scoped>
.orch-task-card { border: 1px solid #d5d8de; border-radius: 8px; background: #fff; padding: 10px 12px; margin: 8px 0; font-size: 12px; color: #30343b; min-width: 0; }
.orch-task-card.succeeded { border-color: #21845a66; }
.orch-task-card.review_failed, .orch-task-card.failed { border-color: #c24c4c66; }
.orch-task-card.blocked, .orch-task-card.waiting_input, .orch-task-card.interrupted { border-color: #a5792466; }
.orch-task-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.orch-task-tag { display: inline-flex; align-items: center; gap: 4px; font-size: 10px; border-radius: 3px; padding: 1px 6px; background: rgba(40, 127, 167, .12); color: #267a9c; }
.orch-task-tag.risk { background: rgba(165, 121, 36, .12); color: #a57924; }
.orch-task-tag.review { background: rgba(115, 123, 138, .14); color: #5f6368; }
.orch-task-tag.assignee { background: rgba(33, 132, 90, .12); color: #21845a; }
.orch-task-budget { font-size: 10px; color: #7a808a; white-space: nowrap; }
.orch-task-budget.low { color: #a57924; }
.orch-task-state { margin-left: auto; font-weight: 600; }
.orch-task-phases { display: flex; gap: 12px; flex-wrap: wrap; margin: 8px 0 4px; color: #8a8f98; }
.orch-task-phases .done { color: #21845a; }
.orch-task-phases .fallback { color: #a57924; }
.orch-task-stage { margin: 4px 0 2px; color: #5f6368; font-size: 11.5px; line-height: 1.5; }
.orch-task-feedback { margin: 5px 0; padding: 5px 8px; border-radius: 5px; background: rgba(165, 121, 36, .1); color: #7a5a1c; font-size: 11.5px; line-height: 1.5; overflow-wrap: anywhere; }
.orch-task-feedback.info { background: rgba(40, 127, 167, .08); color: #267a9c; }
.orch-task-feedback.extra { margin-top: -2px; }
.orch-task-feedback-detail { opacity: .85; }
.orch-task-handoff { margin: 4px 0 6px; color: #4a505a; font-size: 11.5px; line-height: 1.5; }
.orch-task-backend { color: #7a808a; }
.orch-task-streams { display: flex; flex-direction: column; gap: 8px; margin: 8px 0; padding-top: 8px; border-top: 1px dashed #e2e5eb; min-width: 0; }
.orch-stream-item { border: 1px solid #eceef2; border-radius: 6px; background: #fafbfc; padding: 7px 9px; min-width: 0; }
.orch-stream-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; margin-bottom: 5px; font-size: 11px; }
.orch-stream-role { padding: 0 5px; border-radius: 3px; background: rgba(40, 127, 167, .1); color: #267a9c; font-size: 10px; }
.orch-stream-backend { color: #8a8f98; font-size: 10px; }
.orch-stream-state { margin-left: auto; font-size: 10px; color: #287fa7; }
.orch-stream-state.completed { color: #21845a; }
.orch-stream-state.failed { color: #c24c4c; }
.orch-stream-placeholder { margin: 2px 0 4px; color: #7a808a; font-size: 11px; }
.orch-stream-error { margin: 4px 0 0; color: #c24c4c; font-size: 11px; }
.orch-task-note { margin: 4px 0; color: #5f6368; }
.orch-task-note.ok { color: #21845a; }
.orch-task-note.error { color: #c24c4c; }
.orch-task-actions { display: flex; gap: 6px; flex-wrap: wrap; margin-top: 6px; }
.orch-task-actions button { border: 1px solid #d5d8de; background: transparent; border-radius: 4px; padding: 3px 10px; font-size: 11px; cursor: pointer; color: #30343b; }
.orch-task-actions button.stop { color: #c24c4c; border-color: #c24c4c66; }
.orch-task-actions button.check-text { color: #fff; background: #1c7351; border-color: #1c7351; }
</style>
