<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useOrchestrationStore } from "../stores/orchestration";
import {
  BACKEND_LABELS,
  confirmOrchestrationText,
  ERROR_KIND_LABELS,
  getArtifact,
  getEvents,
  pendingTextApproval,
  PLAN_DECISION_LABELS,
  PLAN_REASON_LABELS,
  previewOrchestrationText,
  REASON_CODE_MESSAGES,
  redactSensitiveText,
  retainedDrafts,
  ROLE_KIND_LABELS,
  STATE_LABELS,
  type OrchestrationEvent,
  type RunInvocation,
} from "../services/orchestration";
import AgentActivity from "./AgentActivity.vue";
import ReviewReportPanel from "./ReviewReportPanel.vue";

const orchestration = useOrchestrationStore();
const run = computed(() => (orchestration.detailRunId ? orchestration.runs[orchestration.detailRunId] : undefined));
const streams = computed(() => (run.value ? orchestration.streams(run.value.run_id) : []));
const events = ref<OrchestrationEvent[]>([]);
const artifactContents = ref<Record<string, { id: string; content: string }[]>>({});
const showEvents = ref(false);
const eventsError = ref("");
const loadingEvents = ref(false);
const reload = ref(0);
const drafts = computed(() => run.value ? retainedDrafts(run.value.run_id, events.value) : []);
const approval = computed(() => run.value ? pendingTextApproval(run.value, events.value) : null);
const preview = ref("");
const previewError = ref("");
const confirmError = ref("");
const confirming = ref(false);
let panelVersion = 0;

watch(() => orchestration.detailRunId, (id) => {
  panelVersion++;
  events.value = [];
  artifactContents.value = {};
  showEvents.value = false;
  confirmError.value = "";
  if (id) void orchestration.refresh(id).catch(() => {});
}, { immediate: true });

// 更换任务或收到新快照后，丢弃上一次请求的迟到结果。
watch([() => orchestration.detailRunId, () => run.value?.latest_seq, reload],
  async ([id, seq], _, onCleanup) => {
    let stale = false;
    onCleanup(() => { stale = true; });
    eventsError.value = "";
    loadingEvents.value = false;
    if (!id || !seq) return;
    const last = events.value[events.value.length - 1]?.seq ?? 0;
    if (last >= seq) return;
    loadingEvents.value = true;
    try {
      const more = await getEvents(id, last);
      if (!stale) events.value.push(...more.filter(event => event.run_id === id && event.seq > last));
    } catch (err) {
      if (!stale) eventsError.value = redactSensitiveText(String(err));
    } finally {
      if (!stale) loadingEvents.value = false;
    }
  }, { immediate: true },
);

watch([approval, reload], async ([target], _, onCleanup) => {
  let stale = false;
  onCleanup(() => { stale = true; });
  preview.value = "";
  previewError.value = "";
  if (!target) return;
  try {
    const text = await previewOrchestrationText(target);
    if (!stale) preview.value = text;
  } catch (err) {
    if (!stale) previewError.value = redactSensitiveText(String(err));
  }
}, { immediate: true });

function refreshDetail() {
  confirmError.value = "";
  events.value = [];
  reload.value++;
  if (run.value) void orchestration.refresh(run.value.run_id).catch(() => {});
}

async function acceptText() {
  const target = approval.value;
  if (!target || !preview.value || confirming.value || confirmError.value) return;
  const version = panelVersion;
  confirming.value = true;
  confirmError.value = "";
  try {
    await confirmOrchestrationText(target);
  } catch (err) {
    if (version === panelVersion) confirmError.value = redactSensitiveText(String(err));
  } finally {
    await orchestration.refresh(target.runId).catch(() => {
      if (version === panelVersion && !confirmError.value) confirmError.value = "暂时无法获取验收结果，请刷新任务。";
    });
    confirming.value = false;
  }
}

async function loadArtifact(setId: string, revision: number) {
  const key = `${setId}@${revision}`;
  if (artifactContents.value[key]) return;
  const version = panelVersion;
  const result = await getArtifact(setId, revision).catch(() => null);
  if (version === panelVersion && result) artifactContents.value[key] = result.items;
}
function close() {
  orchestration.detailRunId = null;
}
const nodeStateLabel: Record<string, string> = {
  pending: "待启动", running: "进行中", completed: "完成", failed: "失败", blocked: "受阻", cancelled: "取消", skipped: "跳过",
};

// 诊断字段全部可选：旧任务没有 plan / invocations 时展示空状态说明，不影响节点、审核与交付物。
const invocations = computed<RunInvocation[]>(() => {
  const list = run.value?.invocations;
  return Array.isArray(list) ? list : [];
});
const plan = computed(() => run.value?.plan ?? null);
const planDecision = computed(() => {
  const decision = plan.value?.decision;
  return typeof decision === "string" ? decision : "";
});
const planDecisionLabel = computed(() => {
  if (!planDecision.value) return "";
  return PLAN_DECISION_LABELS[planDecision.value] ?? planDecision.value;
});
const planReasonCode = computed(() => {
  const code = plan.value?.reason_code;
  return typeof code === "string" ? code : "";
});
const runReasonCode = computed(() => run.value?.reason_code || "");
const planReasonText = computed(() => describeReasonCode(planReasonCode.value));
const runReasonText = computed(() => describeReasonCode(runReasonCode.value));
const showRunReason = computed(() => !!runReasonCode.value && runReasonCode.value !== planReasonCode.value
  && run.value?.state !== "succeeded" && run.value?.state !== "cancelled");
const planNodes = computed(() => {
  const nodes = plan.value?.nodes;
  return Array.isArray(nodes) ? nodes.filter((node): node is string => typeof node === "string" && !!node) : [];
});
const planInvalidFields = computed(() => {
  const fields = plan.value?.invalid_fields;
  return Array.isArray(fields) ? fields.filter((field): field is string => typeof field === "string" && !!field) : [];
});
const planRepairAttempts = computed(() => {
  const value = plan.value?.repair_attempts;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
});
const planVersion = computed(() => {
  const value = plan.value?.plan_version;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
});
const remainingInvocations = computed(() => {
  const value = run.value?.remaining_invocations;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
});
const usedInvocations = computed(() => {
  const value = run.value?.usage_stats?.agent_invocations;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
});
const invocationBudgetTotal = computed(() => {
  if (remainingInvocations.value === null) return null;
  return remainingInvocations.value + (usedInvocations.value ?? 0);
});
const hasStageDiagnostics = computed(
  () => !!(plan.value || run.value?.reason_code || remainingInvocations.value !== null || invocations.value.length),
);

function describeReasonCode(code: string): string {
  if (!code) return "";
  return PLAN_REASON_LABELS[code] ?? REASON_CODE_MESSAGES[code] ?? "";
}
function invocationOwner(inv: RunInvocation): string {
  const node = run.value?.nodes.find((item) => item.node_id === inv.node_id);
  return node?.assigned_agent_name || "";
}
function roleLabel(roleKind: string): string {
  return ROLE_KIND_LABELS[roleKind] ?? roleKind;
}
function errorKindLabel(kind: string | null | undefined): string {
  if (!kind) return "";
  const label = ERROR_KIND_LABELS[kind];
  return label && label !== kind ? `${label}（${kind}）` : kind;
}
function formatDuration(ms: number | null | undefined): string {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms < 0) return "—";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(seconds < 10 ? 2 : 1)} s`;
  const minutes = Math.floor(seconds / 60);
  const rest = Math.round(seconds % 60);
  return `${minutes} 分 ${rest} 秒`;
}
function formatRetryWait(ms: number | null | undefined): string {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const seconds = ms / 1000;
  return `${seconds.toFixed(Number.isInteger(seconds) ? 0 : 1)} s`;
}
function formatClock(ms: number | null | undefined): string {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return "";
  const date = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}
function invocationError(inv: RunInvocation): string {
  return inv.error ? redactSensitiveText(inv.error) : "";
}
</script>

<template>
  <Teleport to="body">
    <div v-if="run" class="orch-detail-mask" @click.self="close">
      <section class="orch-detail" role="dialog" aria-label="智能调度任务详情">
        <header>
          <h3>任务详情 · {{ STATE_LABELS[run.state] }}</h3>
          <button type="button" @click="close">关闭</button>
        </header>
        <p class="orch-detail-request">{{ run.original_request }}</p>
        <section v-if="run.state === 'waiting_input'" class="orch-confirmation">
          <h4>核对待验收文本 <span v-if="approval">· v{{ approval.artifactRevision }}</span></h4>
          <template v-if="approval">
            <ul>
              <li v-for="(requirement, index) in approval.requirements" :key="index">{{ requirement }}</li>
            </ul>
            <pre v-if="preview" class="orch-confirm-text" tabindex="0">{{ preview }}</pre>
            <p v-else-if="!previewError" role="status">正在核对交付版本…</p>
            <div v-if="preview" class="orch-confirm-actions">
              <span>确认后将这版文本发到当前会话。不会回写文件或重新调用模型。</span>
              <button type="button" :disabled="confirming || !!confirmError" @click="acceptText">
                {{ confirming ? "正在确认…" : "确认验收文本" }}
              </button>
            </div>
          </template>
          <p v-else-if="loadingEvents" role="status">正在读取验收项…</p>
          <p v-if="confirmError || previewError || eventsError || (!loadingEvents && !approval)" class="orch-confirm-error" role="alert">
            {{ confirmError || previewError || eventsError || "无法匹配当前版本的验收记录，请刷新后核对。" }}
            <button class="orch-detail-toggle" type="button" :disabled="confirming" @click="refreshDetail">刷新任务</button>
          </p>
        </section>
        <p v-else-if="eventsError" class="orch-confirm-error" role="alert">
          任务事件加载失败。{{ eventsError }}
          <button class="orch-detail-toggle" type="button" @click="refreshDetail">重新加载</button>
        </p>
        <section v-if="drafts.length" class="orch-drafts">
          <h4>保留的草稿</h4>
          <p v-for="draft in drafts" :key="draft.node_id + draft.path">
            <strong>{{ draft.node_id }}</strong> <code>{{ redactSensitiveText(draft.path) }}</code>
          </p>
        </section>
        <p v-if="run.policy" class="orch-detail-policy">
          分级依据：{{ run.policy.rule_hits.join("；") || "无额外规则命中" }}
          · 调用 {{ run.usage_stats.agent_invocations ?? 0 }} 次 · 工具 {{ run.usage_stats.tool_calls ?? 0 }} 次
        </p>
        <h4>阶段耗时与调用记录</h4>
        <div v-if="plan || run.reason_code || remainingInvocations !== null" class="orch-detail-plan">
          <p v-if="planDecision || planReasonCode" class="orch-detail-plan-line">
            <span class="plan-label">计划决定</span>
            <span v-if="planDecision" :class="['plan-decision', planDecision]">{{ planDecisionLabel }}</span>
            <span v-if="planReasonCode" class="plan-reason">
              · 原因：{{ planReasonText || planReasonCode }}<template v-if="planReasonText">（{{ planReasonCode }}）</template>
            </span>
          </p>
          <p v-if="planDecision === 'fallback_single'" class="plan-fallback-note">
            计划未通过校验，已改为单执行者完成，完成后仍会独立审核。
          </p>
          <p v-if="showRunReason" class="plan-reason">
            最近事件原因：{{ runReasonText || runReasonCode }}<template v-if="runReasonText">（{{ runReasonCode }}）</template>
          </p>
          <p v-if="planNodes.length || planRepairAttempts !== null || planVersion !== null" class="plan-extra">
            <span v-if="planNodes.length">计划节点：{{ planNodes.join("、") }}</span>
            <span v-if="planRepairAttempts !== null">修正尝试 {{ planRepairAttempts }} 次</span>
            <span v-if="planVersion !== null">计划版本 v{{ planVersion }}</span>
          </p>
          <p v-if="planInvalidFields.length" class="plan-extra">
            无效字段：<code v-for="field in planInvalidFields" :key="field">{{ field }}</code>
          </p>
          <p v-if="remainingInvocations !== null" class="orch-detail-budget">
            剩余调用 <strong>{{ remainingInvocations }}</strong> 次
            <template v-if="usedInvocations !== null && invocationBudgetTotal !== null">
              · 已用 {{ usedInvocations }} 次 / 预算 {{ invocationBudgetTotal }} 次
            </template>
          </p>
        </div>
        <p v-if="!hasStageDiagnostics" class="orch-detail-empty">旧任务没有计划诊断与调用计时记录，仅展示现有节点、审核与交付物。</p>
        <ul v-if="invocations.length" class="orch-detail-invocations">
          <li v-for="inv in invocations" :key="inv.invocation_id" class="orch-inv-item">
            <div class="orch-inv-head">
              <span class="inv-role">{{ roleLabel(inv.role_kind) }}</span>
              <code class="inv-node">{{ inv.node_id || "—" }}</code>
              <span v-if="invocationOwner(inv)" class="inv-owner">{{ invocationOwner(inv) }}</span>
              <span class="inv-attempt">尝试 #{{ inv.attempt }}</span>
              <span v-if="inv.attempts_used > 1" class="inv-attempts-used">已用 {{ inv.attempts_used }} 次尝试</span>
              <span :class="['inv-duration', { running: inv.finished_at_ms == null }]">
                {{ inv.finished_at_ms == null ? "进行中" : `耗时 ${formatDuration(inv.duration_ms)}` }}
              </span>
            </div>
            <div class="inv-meta">
              <span v-if="inv.backend" class="inv-backend">{{ BACKEND_LABELS[inv.backend] ?? inv.backend }}</span>
              <span v-if="formatClock(inv.started_at_ms)" class="inv-time">开始 {{ formatClock(inv.started_at_ms) }}</span>
              <span v-if="inv.tool_execution_started" class="inv-tool-started">已开始工具执行</span>
              <span v-if="inv.error_kind" class="inv-error-kind">错误分类：{{ errorKindLabel(inv.error_kind) }}</span>
              <span v-if="inv.status_code !== null && inv.status_code !== undefined" class="inv-status-code">状态码 {{ inv.status_code }}</span>
              <span v-if="inv.retry_after_ms !== null && inv.retry_after_ms !== undefined" class="inv-retry">
                重试等待 {{ formatRetryWait(inv.retry_after_ms) }}
              </span>
            </div>
            <p v-if="invocationError(inv)" class="inv-error">{{ invocationError(inv) }}</p>
          </li>
        </ul>
        <p v-if="invocations.length" class="inv-privacy-note">仅展示脱敏后的耗时与错误摘要，不包含凭证、请求头或原始推理内容。</p>
        <h4>节点</h4>
        <ul class="orch-detail-nodes">
          <li v-for="node in run.nodes" :key="node.node_id">
            <code>{{ node.node_id }}</code>
            <span class="node-kind">{{ node.kind }}</span>
            <span v-if="node.assigned_agent_name" class="node-agent">
              {{ node.assigned_agent_name }}<template v-if="node.assigned_backend"> · {{ BACKEND_LABELS[node.assigned_backend] ?? node.assigned_backend }}</template>
            </span>
            <span :class="['node-state', node.state]">{{ nodeStateLabel[node.state ?? "pending"] ?? node.state }}</span>
            <span class="node-objective">{{ node.objective }}</span>
          </li>
        </ul>
        <template v-if="streams.length">
          <h4>执行过程</h4>
          <div v-for="stream in streams" :key="stream.invocationId" class="orch-detail-stream">
            <div class="orch-detail-stream-head">
              <code>{{ stream.nodeId }}</code>
              <span>{{ stream.agentName }}</span>
              <span class="node-backend">{{ BACKEND_LABELS[stream.backend] ?? stream.backend }}</span>
            </div>
            <AgentActivity :items="stream.items" :active="stream.status === 'running'" compact hide-stop />
          </div>
        </template>
        <h4>审核</h4>
        <p v-if="!run.reviews.length" class="orch-detail-empty">该任务无需独立审核或尚未审核。</p>
        <ReviewReportPanel v-for="(report, index) in run.reviews" :key="index" :report="report" />
        <h4>交付物</h4>
        <div v-for="artifact in run.artifacts" :key="`${artifact.artifact_set_id}@${artifact.revision}`" class="orch-detail-artifact">
          <button type="button" @click="loadArtifact(artifact.artifact_set_id, artifact.revision)">
            v{{ artifact.revision }} · {{ artifact.content_hash.slice(0, 8) }}
          </button>
          <pre v-for="item in artifactContents[`${artifact.artifact_set_id}@${artifact.revision}`] ?? []" :key="item.id">{{ item.content }}</pre>
        </div>
        <h4>
          事件
          <button type="button" class="orch-detail-toggle" @click="showEvents = !showEvents">{{ showEvents ? "收起" : "展开" }}</button>
        </h4>
        <ol v-if="showEvents" class="orch-detail-events">
          <li v-for="event in events" :key="event.seq">
            <code>#{{ event.seq }}</code> {{ event.type }}
            <span v-if="event.node_id">· {{ event.node_id }}</span>
          </li>
        </ol>
      </section>
    </div>
  </Teleport>
</template>

<style scoped>
.orch-detail-mask { position: fixed; inset: 0; background: rgba(20, 22, 26, .35); display: grid; place-items: center; z-index: 90; }
.orch-detail { width: min(680px, 92vw); max-height: 84vh; overflow-y: auto; background: #fff; border-radius: 10px; padding: 14px 16px; font-size: 12px; color: #30343b; }
.orch-detail header { display: flex; align-items: center; justify-content: space-between; }
.orch-detail h3 { margin: 0; font-size: 14px; }
.orch-detail h4 { margin: 12px 0 4px; font-size: 12px; }
.orch-detail header button, .orch-detail-toggle { border: 1px solid #d5d8de; background: transparent; border-radius: 4px; padding: 2px 8px; font-size: 11px; cursor: pointer; }
.orch-detail-request { color: #5f6368; white-space: pre-wrap; overflow-wrap: anywhere; }
.orch-confirmation, .orch-drafts { padding: 10px 12px; border: 1px solid #d0e6de; border-radius: 6px; background: #f5fbf8; overflow-wrap: anywhere; line-height: 1.55; }
.orch-confirmation h4, .orch-drafts h4 { margin: 0; }
.orch-confirmation ul { margin: 5px 0; padding-left: 16px; }
.orch-confirm-text { margin: 8px 0; padding: 8px 10px; max-height: 35vh; overflow-y: auto; white-space: pre-wrap; background: #fff; border: 1px solid #d0e6de; border-radius: 4px; font: inherit; font-size: 13px; user-select: text; }
.orch-confirm-actions { display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; color: #52635e; }
.orch-confirm-actions button { color: white; background: #1c7351; border: none; border-radius: 4px; padding: 6px 10px; font-size: 12px; cursor: pointer; }
.orch-confirmation button:disabled { opacity: .6; cursor: default; }
.orch-confirm-error { color: #a33f3f; margin: 8px 0 0; overflow-wrap: anywhere; }
.orch-drafts { background: #fffaf2; border-color: #eadabb; }
.orch-drafts p { margin: 4px 0 0; }
.orch-drafts code { user-select: all; }
.orch-detail-policy { color: #8a8f98; }
.orch-detail-plan { margin: 4px 0 6px; padding: 7px 9px; border: 1px solid #eceef2; border-radius: 6px; background: #fafbfc; }
.orch-detail-plan p { margin: 3px 0; line-height: 1.55; overflow-wrap: anywhere; }
.plan-label { color: #8a8f98; margin-right: 4px; }
.plan-decision { display: inline-block; font-size: 10px; border-radius: 3px; padding: 0 5px; background: rgba(40, 127, 167, .12); color: #267a9c; }
.plan-decision.fallback_single, .plan-decision.blocked { background: rgba(165, 121, 36, .12); color: #a57924; }
.plan-decision.accepted { background: rgba(33, 132, 90, .12); color: #21845a; }
.plan-reason { color: #5f6368; }
.plan-fallback-note { color: #7a5a1c; }
.plan-extra { display: flex; flex-wrap: wrap; gap: 4px 10px; color: #8a8f98; font-size: 11px; }
.plan-extra code { font-size: 10px; background: rgba(115, 123, 138, .1); border-radius: 3px; padding: 0 4px; color: #5f6368; }
.orch-detail-budget { color: #5f6368; }
.orch-detail-budget strong { color: #30343b; }
.orch-detail-invocations { list-style: none; margin: 4px 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
.orch-inv-item { border: 1px solid #eceef2; border-radius: 6px; background: #fafbfc; padding: 6px 8px; min-width: 0; }
.orch-inv-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; font-size: 11px; }
.inv-role { padding: 0 5px; border-radius: 3px; background: rgba(40, 127, 167, .1); color: #267a9c; font-size: 10px; }
.inv-node { font-size: 10.5px; color: #30343b; }
.inv-owner { font-size: 10px; border-radius: 3px; padding: 0 5px; background: rgba(33, 132, 90, .12); color: #21845a; }
.inv-attempt { color: #5f6368; font-size: 10px; }
.inv-attempts-used { color: #8a8f98; font-size: 10px; }
.inv-duration { margin-left: auto; font-weight: 600; color: #30343b; white-space: nowrap; }
.inv-duration.running { color: #267a9c; font-weight: 500; }
.inv-meta { display: flex; flex-wrap: wrap; gap: 3px 10px; margin-top: 3px; font-size: 10.5px; color: #5f6368; }
.inv-backend, .inv-time { color: #8a8f98; }
.inv-error-kind, .inv-retry, .inv-tool-started { color: #a57924; }
.inv-status-code { color: #c24c4c; }
.inv-error { margin: 4px 0 0; padding: 4px 6px; border-radius: 4px; background: rgba(194, 76, 76, .07); color: #a33f3f; font-size: 10.5px; line-height: 1.5; overflow-wrap: anywhere; white-space: pre-wrap; }
.inv-privacy-note { margin: 2px 0 4px; color: #8a8f98; font-size: 10px; }
.orch-detail-nodes { list-style: none; margin: 0; padding: 0; }
.orch-detail-nodes li { display: flex; gap: 6px; align-items: baseline; margin: 4px 0; flex-wrap: wrap; }
.node-kind { color: #267a9c; }
.node-agent { font-size: 10px; border-radius: 3px; padding: 0 5px; background: rgba(33, 132, 90, .12); color: #21845a; }
.node-backend { font-size: 10px; color: #8a8f98; }
.orch-detail-stream { margin: 6px 0; padding: 6px 8px; border: 1px solid #eceef2; border-radius: 6px; background: #fafbfc; }
.orch-detail-stream-head { display: flex; gap: 6px; align-items: center; margin-bottom: 4px; font-size: 11px; }
.node-state { font-size: 10px; border-radius: 3px; padding: 0 5px; background: rgba(115, 123, 138, .14); color: #5f6368; }
.node-state.completed { background: rgba(33, 132, 90, .12); color: #21845a; }
.node-state.failed, .node-state.blocked { background: rgba(194, 76, 76, .12); color: #c24c4c; }
.node-objective { color: #5f6368; }
.orch-detail-empty { color: #8a8f98; }
.orch-detail-artifact button { border: 1px solid #d5d8de; background: transparent; border-radius: 4px; padding: 2px 8px; font-size: 11px; cursor: pointer; margin: 4px 0; }
.orch-detail-artifact pre { background: rgba(115, 123, 138, .06); border-radius: 4px; padding: 8px; white-space: pre-wrap; overflow-wrap: anywhere; max-height: 240px; overflow-y: auto; }
.orch-detail-events { margin: 4px 0; padding-left: 18px; color: #5f6368; }
</style>
