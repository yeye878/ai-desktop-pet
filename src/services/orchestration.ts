/** 智能调度 IPC 类型与命令封装（契约同步 src-tauri/src/orchestration/contracts.rs）。 */
import { invoke } from "@tauri-apps/api/core";

export type Difficulty = "L0" | "L1" | "L2" | "L3";
export type Risk = "R0" | "R1" | "R2" | "R3";
export type OrchestrationMode = "direct" | "collaborative" | "adaptive";

export interface OrchestrationOptions {
  read_only_channel: "auto" | "direct_api" | "claude_code";
  allow_assessment_fallback: boolean;
  allow_workspace_apply: boolean;
}

export const getOrchestrationOptions = () => invoke<OrchestrationOptions>("get_orchestration_options");
export const setOrchestrationOptions = (options: OrchestrationOptions) =>
  invoke<OrchestrationOptions>("set_orchestration_options", { options });

export type RunState =
  | "queued" | "assessing" | "planning" | "executing" | "integrating"
  | "validating" | "reviewing" | "rework_required" | "waiting_input" | "blocked"
  | "cancelling" | "cancelled" | "succeeded" | "failed" | "review_failed"
  | "interrupted";

export const TERMINAL_STATES: RunState[] = ["succeeded", "failed", "review_failed", "cancelled"];
export const RESUMABLE_STATES: RunState[] = ["blocked", "waiting_input", "interrupted"];

export function isInFlightState(state: RunState): boolean {
  return !TERMINAL_STATES.includes(state) && !RESUMABLE_STATES.includes(state);
}

export interface AcceptanceCriterion {
  id: string;
  requirement: string;
  required: boolean;
  verification: "structural" | "command" | "source_check" | "model_review" | "user";
  evidence_requirements: string[];
}

export interface EffectivePolicy {
  difficulty: Difficulty;
  risk: Risk;
  force_review: boolean;
  pre_review_external_actions: boolean;
  max_concurrency: number;
  max_rework: number;
  max_transient_retries: number;
  confidence_threshold: number;
  rule_hits: string[];
  policy_version: number;
  allow_workspace_apply?: boolean;
  allow_assessment_fallback?: boolean;
}

export interface ReviewCheck {
  criterion_id: string;
  status: "pass" | "fail" | "unverified";
  evidence_refs: string[];
  explanation: string;
}

export interface ReviewIssue {
  id: string;
  severity: "blocker" | "major" | "minor";
  criterion_id: string;
  artifact_ref: string;
  responsible_node_id: string;
  description: string;
  required_fix: string;
  verification: string;
}

export interface ReviewReport {
  schema_version: number;
  task_revision: number;
  artifact_set_id: string;
  artifact_hash: string;
  verdict: "pass" | "rework" | "blocked";
  checks: ReviewCheck[];
  issues: ReviewIssue[];
}

export interface TaskNodeSpec {
  node_id: string;
  kind: string;
  dependencies: string[];
  assigned_agent_id?: string | null;
  assigned_agent_name?: string | null;
  assigned_agent_avatar?: string | null;
  assigned_backend?: string | null;
  objective: string;
  criterion_ids: string[];
  read_scopes: string[];
  write_scopes: string[];
  [key: string]: unknown;
}

export interface OrchestrationActivityTool {
  id: string;
  tool_name: string;
  status: string;
  summary?: string | null;
  arguments?: string | null;
  command?: string | null;
  path?: string | null;
  output?: string | null;
  approved?: boolean | null;
  exit_code?: number | null;
  duration_ms?: number | null;
  changes?: { path: string; kind?: string | null }[] | null;
}

export interface OrchestrationActivityEvent {
  session_id: string;
  run_id: string;
  node_id: string;
  role_kind: string;
  invocation_id: string;
  attempt: number;
  agent_id: string;
  agent_name: string;
  agent_avatar: string;
  backend: string;
  kind: "started" | "thinking" | "text" | "tool" | "completed" | "failed";
  text?: string | null;
  tool?: OrchestrationActivityTool | null;
}

/** `plan.completed` 事件 payload 的已知字段；保留旧字段 planned/nodes 与未知扩展。 */
export interface PlanDecision {
  planned?: boolean;
  nodes?: string[];
  decision?: string;
  reason_code?: string | null;
  invalid_fields?: string[];
  repair_attempts?: number;
  plan_version?: number;
  task_revision?: number;
  force_review?: boolean;
  remaining_invocations?: number | null;
  [key: string]: unknown;
}

/** 一次角色调用的持久化记录（`RunSnapshot.invocations[]`）；仅诊断摘要，不含凭证或原始推理。 */
export interface RunInvocation {
  invocation_id: string;
  node_id: string;
  attempt: number;
  role_kind: string;
  backend: string;
  started_at_ms: number | null;
  finished_at_ms: number | null;
  duration_ms: number | null;
  error_kind: string | null;
  status_code: number | null;
  error: string | null;
  attempts_used: number;
  tool_execution_started: boolean;
  model_requests?: number | null;
  tool_calls?: number | null;
  retry_after_ms: number | null;
}

interface ArtifactManifest {
  artifact_set_id: string;
  revision: number;
  task_revision?: number;
  content_hash: string;
  known_limitations?: string[];
}

export interface RunSnapshot {
  task_id: string;
  session_id: string;
  original_request: string;
  task_revision: number;
  run_id: string;
  state: RunState;
  state_revision: number;
  policy: EffectivePolicy | null;
  usage_stats: { agent_invocations?: number; tool_calls?: number; model_requests?: number; model_requests_partial?: boolean };
  final_artifact_set_id: string | null;
  status_message: string;
  nodes: (TaskNodeSpec & { state?: string; rework_round?: number })[];
  artifacts: ArtifactManifest[];
  reviews: ReviewReport[];
  latest_seq: number;
  /** 最近一次计划决定（plan.completed payload）；旧后端/旧任务可能缺省。 */
  plan?: PlanDecision | null;
  /** 最近事件中的原因码（计划回退、受阻、审核无效等）；旧任务可能缺省。 */
  reason_code?: string | null;
  /** 剩余角色调用次数（L0=4/L1=8/L2=20/L3=32 减已用）；旧任务或未知难度缺省。 */
  remaining_invocations?: number | null;
  /** 本 run 的调用计时与错误分类记录；旧库无记录时为空数组或缺省。 */
  invocations?: RunInvocation[];
}

export interface OrchestrationEvent {
  event_id: string;
  session_id: string;
  task_id: string;
  run_id: string;
  node_id: string;
  invocation_id: string;
  attempt: number;
  seq: number;
  state_revision: number;
  type: string;
  payload: Record<string, unknown>;
  created_at: number;
}

export interface RunListItem {
  run_id: string;
  task_id: string;
  state: RunState;
  state_revision: number;
  status_message: string;
  created_at: number;
  updated_at: number;
  request: string;
}

export const startOrchestratedTask = (request: string, idempotencyKey: string, sessionId?: string) =>
  invoke<{ task_id: string; run_id: string; session_id: string }>("start_orchestrated_task", { request, idempotencyKey, sessionId });

export const getRun = (runId: string) => invoke<RunSnapshot>("get_orchestrated_run", { runId });

export const listRuns = (sessionId: string) => invoke<RunListItem[]>("list_orchestrated_runs", { sessionId });

export const getEvents = (runId: string, afterSeq: number) =>
  invoke<OrchestrationEvent[]>("get_orchestration_events", { runId, afterSeq });

export const cancelRun = (runId: string, expectedRevision: number) =>
  invoke<boolean>("cancel_orchestrated_run", { runId, expectedRevision });

export const resumeRun = (runId: string, expectedRevision: number) =>
  invoke<{ task_id: string; run_id: string; previous_run_id: string }>("resume_orchestrated_run", { runId, expectedRevision });

export const amendTask = (taskId: string, expectedRevision: number, change: string) =>
  invoke<{ task_revision: number }>("amend_orchestrated_task", { taskId, expectedRevision, change });

export const getArtifact = (artifactSetId: string, revision: number) =>
  invoke<{ manifest: ArtifactManifest; items: { id: string; content: string }[]; delivery_text?: string | null }>(
    "get_orchestration_artifact", { artifactSetId, revision },
  );

interface TextApproval {
  runId: string;
  expectedRevision: number;
  taskRevision: number;
  artifactSetId: string;
  artifactRevision: number;
  artifactHash: string;
  requirements: string[];
}

function isText(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function matchesApproval(manifest: ArtifactManifest, approval: TextApproval): boolean {
  return manifest?.artifact_set_id === approval.artifactSetId && manifest.revision === approval.artifactRevision
    && manifest.task_revision === approval.taskRevision && manifest.content_hash === approval.artifactHash;
}

/** 只允许当前任务待确认的文本快照进入预览。旧版本的等待事件不具备验收凭据。 */
export function pendingTextApproval(run: RunSnapshot, events: OrchestrationEvent[]): TextApproval | null {
  if (run.state !== "waiting_input" || typeof run.policy?.force_review !== "boolean" || run.final_artifact_set_id) return null;
  if (events.some(event => event.run_id === run.run_id
    && (event.type === "workspace.drafts_retained" || event.type === "workspace.merged"))) return null;
  const event = events[events.length - 1];
  if (event?.type !== "run.waiting_input" || event.run_id !== run.run_id || event.task_id !== run.task_id
    || event.session_id !== run.session_id || event.state_revision !== run.state_revision || event.seq !== run.latest_seq) return null;
  const p = event.payload;
  if (p?.reason_code !== "user_confirmation_required" || p.text_only !== true || p.task_revision !== run.task_revision
    || !isText(p.artifact_set_id) || !isText(p.artifact_hash) || typeof p.artifact_revision !== "number"
    || !Number.isSafeInteger(p.artifact_revision) || p.artifact_revision < 1
    || !Array.isArray(p.criteria) || !p.criteria.length || !p.criteria.every(isText)
    || !Array.isArray(p.requirements) || p.requirements.length !== p.criteria.length || !p.requirements.every(isText)) return null;
  const approval = {
    runId: run.run_id, expectedRevision: run.state_revision, taskRevision: run.task_revision,
    artifactSetId: p.artifact_set_id, artifactRevision: p.artifact_revision, artifactHash: p.artifact_hash,
    requirements: p.requirements,
  };
  if (!run.artifacts.some(item => matchesApproval(item, approval))
    || run.artifacts.some(item => item.revision > approval.artifactRevision)) return null;
  if (run.policy.force_review || run.reviews.length) {
    const review = run.reviews[run.reviews.length - 1];
    if (review?.verdict !== "pass" || review.task_revision !== approval.taskRevision
      || review.artifact_set_id !== approval.artifactSetId || review.artifact_hash !== approval.artifactHash
      || !Array.isArray(review.issues) || review.issues.some(issue => issue.severity !== "minor")) return null;
  }
  return approval;
}

export async function previewOrchestrationText(approval: TextApproval): Promise<string> {
  const result = await getArtifact(approval.artifactSetId, approval.artifactRevision);
  if (!matchesApproval(result.manifest, approval)) throw new Error("交付版本已变化，请刷新后重新核对。");
  const text = result.delivery_text === undefined
    ? result.items.find(item => item.id === "reply" || item.id === "integrated")?.content
    : result.delivery_text;
  if (!isText(text)) throw new Error("当前版本没有可验收的文本。");
  return text;
}

export const confirmOrchestrationText = ({ runId, expectedRevision, artifactSetId, artifactRevision, artifactHash }: TextApproval) =>
  invoke<void>("confirm_orchestration_text", { runId, expectedRevision, artifactSetId, artifactRevision, artifactHash });

export function retainedDrafts(runId: string, events: OrchestrationEvent[]) {
  const drafts: { node_id: string; path: string }[] = [];
  for (const event of events) {
    if (event.run_id !== runId || event.type !== "workspace.drafts_retained") continue;
    const rows = event.payload?.draft_paths;
    if (!Array.isArray(rows)) continue;
    for (const row of rows) {
      if (isText(row?.path) && isText(row.node_id)) drafts.push({ node_id: row.node_id, path: row.path });
    }
  }
  return drafts;
}

export const getMode = () => invoke<OrchestrationMode>("get_orchestration_mode");

export const setMode = (mode: OrchestrationMode) => invoke<OrchestrationMode>("set_orchestration_mode", { mode });

export const STATE_LABELS: Record<RunState, string> = {
  queued: "排队中",
  assessing: "任务评估",
  planning: "生成计划",
  executing: "执行中",
  integrating: "集成中",
  validating: "必要验证",
  reviewing: "独立审核",
  rework_required: "返工中",
  waiting_input: "等待输入",
  blocked: "受阻",
  cancelling: "停止中",
  cancelled: "已取消",
  succeeded: "验收通过",
  failed: "失败",
  review_failed: "审核未通过",
  interrupted: "中断待核对",
};

export const DIFFICULTY_LABELS: Record<Difficulty, string> = {
  L0: "简单",
  L1: "普通",
  L2: "困难",
  L3: "复杂",
};

export const BACKEND_LABELS: Record<string, string> = {
  direct_api: "直连 API",
  claude_code: "Claude Code",
  codex: "Codex",
  dsh: "DeepSeek Harness",
  opencode: "OpenCode",
};

export const ROLE_KIND_LABELS: Record<string, string> = {
  assess: "任务评估",
  plan: "生成计划",
  work: "执行",
  integrate: "产物集成",
  validate: "只读补证",
  review: "独立审核",
  review_action: "动作前审",
  execute_action: "执行动作",
  verify_result: "结果核对",
};

/** 计划决定的中文标签（plan.decision）。 */
export const PLAN_DECISION_LABELS: Record<string, string> = {
  accepted: "已采纳计划",
  fallback_single: "回退为单执行者",
  single_by_policy: "按策略采用单执行者",
  blocked: "计划受阻",
};

/** 计划校验/回退原因码的中文解释；未收录的原因码直接显示原始代码。 */
export const PLAN_REASON_LABELS: Record<string, string> = {
  unknown_dependency: "计划中有一个未定义的依赖",
  duplicate_id: "计划中存在重复的节点 ID",
  duplicate_node_id: "计划中存在重复的节点 ID",
  dependency_cycle: "计划中的依赖关系形成了环",
  cycle: "计划中的依赖关系形成了环",
  non_work_node: "计划包含集成或审核等非执行节点",
  invalid_node_kind: "计划包含不支持的工作节点类型",
  invalid_node_count: "计划的工作节点数量不在 2–4 个之间",
  invalid_node_id: "计划使用了不合法的节点 ID",
  forbidden_field: "计划节点携带了越权或不允许的字段",
  unknown_criterion: "计划引用了不存在的验收项",
  missing_criteria_coverage: "计划没有覆盖全部必需验收项",
  missing_agent_coverage: "计划未按点名名单分派所有执行角色",
  invalid_scope_path: "计划中的读写范围路径不合法",
  missing_criteria: "计划没有覆盖全部必需验收项",
  criteria_uncovered: "计划没有覆盖全部必需验收项",
  invalid_criteria_ref: "计划引用了不存在的验收项",
  write_conflict: "计划中的写入范围存在冲突",
  permission_escalation: "计划试图超出原有权限边界",
  budget_insufficient: "剩余调用额度不足以完成计划",
  provider_error: "规划服务调用失败",
  invalid_json: "计划输出不是有效的 JSON",
  invalid_schema: "计划输出不符合约定的字段格式",
  plan_invalid: "计划未通过校验",
  plan_repair_failed: "计划经修正后仍未通过校验",
  blocked: "计划未能继续",
  multi_role_mentioned: "任务要求不同角色分别承担或核验，不能合并为单个执行者",
  mentioned_agent_unavailable: "任务指定的角色当前不可用",
  no_available_candidate: "当前没有可用的执行者候选",
  no_single_capable_candidate: "没有单个执行者能覆盖全部必需能力",
  single_by_policy: "按任务分级采用单执行者",
};

/** 可操作原因（run.reason_code）的中文文案；无映射时组件回退到 run.status_message。 */
export const REASON_CODE_MESSAGES: Record<string, string> = {
  review_invalid: "审核报告无效，成果已保存",
  delivery_text_missing: "交付正文缺失，已保留现有成果，请查看详情",
  rework_unchanged: "连续两次审核发现相同的重大问题，产物和证据均未变化，已停止返工",
  read_only_backend_unavailable: "当前没有可用的只读评估服务，请求已保存，尚未执行",
  too_many_mentioned_agents: "一次最多指定四个执行角色，请分批安排",
  external_action_requires_review: "高影响外部操作需要预审，当前尚未执行",
  draft_only_not_applied: "已生成候选草稿，尚未应用到工作区",
  budget_exhausted: "剩余调用额度不足，已保留现有成果",
  assessment_invalid: "评估输出无效，已停止",
  assessment_failed: "评估服务不可用，请求已保存",
  review_unavailable: "审核服务不可用，成果已保存",
  workspace_isolation_failed: "工作区隔离失败，未在目标工作区执行，已保留现有成果",
  workspace_apply_disabled: "自动回写已关闭，草稿位置可在详情中查看",
  workspace_scope_violation: "检测到声明范围外的改动，整批文件未写回",
  workspace_base_changed: "主工作区的目标文件已变化，整批改动未回写，请核对草稿",
  workspace_snapshot_changed: "审核期间候选文件有变化，已保留草稿，未回写工作区",
  workspace_merge_failed: "工作区合并失败，已保留候选成果与差异",
  plan_repaired: "计划经一次修正后通过校验",
  assessment_unavailable: "评估服务不可用，请求已保存，尚未执行",
  executor_unavailable: "执行后端不可用，已保留需求与评估",
  execution_failed: "执行失败，已保留现有成果与缺陷线索",
  integration_failed: "集成失败，已保留各节点成果",
  evidence_insufficient: "必需验收项缺少可核验证据，尚不能交付",
  user_confirmation_required: "需要你确认验收项后继续",
  success_predicate_unmet: "暂不满足交付条件，已保留成果",
};

/** 调用错误分类（invocations[].error_kind）的中文标签；未知分类回退显示原始错误码。 */
export const ERROR_KIND_LABELS: Record<string, string> = {
  rate_limited: "服务限流",
  rate_limit: "服务限流",
  rate_limit_exceeded: "服务限流",
  timeout: "请求超时",
  timed_out: "请求超时",
  first_response_timeout: "首次响应超时",
  network: "网络错误",
  network_error: "网络错误",
  connection: "连接失败",
  transient: "暂时性故障",
  server_error: "服务端故障",
  provider_error: "服务商错误",
  provider_unavailable: "服务商暂不可用",
  auth: "身份或授权失败",
  auth_failed: "身份或授权失败",
  authentication: "身份或授权失败",
  unauthorized: "身份或授权失败",
  forbidden: "权限不足",
  permission_denied: "权限不足",
  invalid_request: "请求参数无效",
  bad_request: "请求参数无效",
  account_restricted: "账户或配额限制",
  quota_exceeded: "账户或配额限制",
  payment_required: "服务商要求付费或额度不足",
  configuration: "配置错误",
  config_error: "配置错误",
  not_configured: "尚未配置服务",
  backend_unavailable: "后端不可用",
  read_only_backend_unavailable: "只读评估服务不可用",
  unsupported: "当前后端不支持",
  tool_execution_interrupted: "工具执行中断",
  cancelled: "已取消",
  canceled: "已取消",
  aborted: "已中止",
  invalid_json: "输出不是有效 JSON",
  invalid_schema: "输出字段不符合约定",
  format_error: "输出格式错误",
  parse_error: "输出解析失败",
  review_invalid: "审核报告无效",
  assessment_invalid: "评估输出无效",
  budget_exhausted: "调用额度不足",
  unknown: "未知错误",
};

const SENSITIVE_TEXT_PATTERNS: [RegExp, string][] = [
  [/Bearer[ ]+[A-Za-z0-9._~+-]+=*/gi, "Bearer [已脱敏]"],
  [/(api[_-]?key|access[_-]?token|refresh[_-]?token|token|secret|password|passwd|authorization)([ ]*[:=][ ]*)[^ ,;，；]+/gi, "$1$2[已脱敏]"],
  [/(^|[^A-Za-z0-9])(sk|pk|rk)-[A-Za-z0-9_-]{6,}/g, "$1[已脱敏]"],
];

/** 展示前对调用错误/状态摘要再做一次客户端脱敏，避免凭证样式文本出现在任务卡或详情中。 */
export function redactSensitiveText(text: string): string {
  return SENSITIVE_TEXT_PATTERNS.reduce((value, [pattern, replacement]) => value.replace(pattern, replacement), text);
}

export interface RunFeedback {
  tone: "warn" | "info";
  text: string;
  detail?: string;
  extra?: string;
}

/**
 * 根据快照的 plan / reason_code 生成任务卡的可操作原因。
 * 优先级：plan.decision=fallback_single > reason_code 中文映射 > 计划原因解释 > run.status_message 回退。
 * 旧快照没有这些诊断字段时返回 null（由任务卡保持原有 status_message 展示）。
 */
export function resolveRunFeedback(run: RunSnapshot): RunFeedback | null {
  const plan = run.plan ?? null;
  const decision = typeof plan?.decision === "string" ? plan.decision : "";
  const planNodes = Array.isArray(plan?.nodes) ? plan.nodes.filter((node) => typeof node === "string" && !!node) : [];
  const planCode = typeof plan?.reason_code === "string" ? plan.reason_code : "";
  // 已成功的运行只展示计划决定（如安全回退仍会独立审核）；不把途中诊断/草稿事件当成失败原因。
  const runCode = run.state === "succeeded" || run.state === "cancelled" ? "" : run.reason_code || "";
  if (run.state && ["blocked", "failed", "review_failed", "waiting_input"].includes(run.state) && runCode && REASON_CODE_MESSAGES[runCode]) {
    const extra = decision === "fallback_single" ? "此任务曾回退为单执行者，仍需独立审核" : "";
    return { tone: "warn", text: REASON_CODE_MESSAGES[runCode], extra };
  }
  const effectiveCode = runCode || planCode;
  const mapped = effectiveCode ? REASON_CODE_MESSAGES[effectiveCode] || "" : "";
  const planDetail = planCode ? PLAN_REASON_LABELS[planCode] || "" : "";
  const statusMessage = run.status_message ? redactSensitiveText(run.status_message) : "";
  if (decision === "fallback_single") {
    // 计划无效后安全回退：明确告知仍会由独立审核把关；原因码只作补充说明。
    const detail = planDetail || (runCode ? PLAN_REASON_LABELS[runCode] || "" : "");
    const extra = mapped && runCode && runCode !== planCode && mapped !== REASON_CODE_MESSAGES[planCode] ? mapped : "";
    return {
      tone: "warn",
      text: "计划未通过校验，已改为单执行者完成，完成后仍会独立审核",
      detail: detail ? `原因：${detail}` : "",
      extra,
    };
  }
  if (mapped) return { tone: "warn", text: mapped };
  if (decision === "accepted") {
    // 已采纳的计划：只采用计划自身原因码或通用原因；忽略更早回退事件遗留的计划校验原因码。
    const ownReason = planCode ? PLAN_REASON_LABELS[planCode] || "" : "";
    if (ownReason) return { tone: "warn", text: ownReason };
    if (planCode && statusMessage) return { tone: "warn", text: statusMessage };
    return { tone: "info", text: "已采纳执行计划", detail: planNodes.length ? `共 ${planNodes.length} 个执行节点` : "" };
  }
  if (decision === "single_by_policy") {
    // 规划器把决定本身写进 reason_code（"single_by_policy"），它不是失败原因。
    const explicit = runCode && runCode !== "single_by_policy" ? mapped || PLAN_REASON_LABELS[runCode] || "" : "";
    if (explicit) return { tone: "warn", text: explicit };
    return { tone: "info", text: "按任务分级采用单执行者完成" };
  }
  if (effectiveCode && PLAN_REASON_LABELS[effectiveCode]) return { tone: "warn", text: PLAN_REASON_LABELS[effectiveCode] };
  if (effectiveCode) {
    // 原因码没有中文映射：按约定回退到 run.status_message；受阻且没有摘要时显示原始原因码。
    if (statusMessage) return { tone: "warn", text: statusMessage };
    if (decision === "blocked") return { tone: "warn", text: `计划未能继续（${effectiveCode}）` };
    return null;
  }
  if (decision === "single_by_policy") return { tone: "info", text: "按任务分级采用单执行者完成" };
  return null;
}
