//! 并行闭环调度器（P3，第 7/9/10.3 节）：DAG 就绪节点并行、资源锁、worktree 隔离、
//! 多执行者集成重审、定向返工。按难度限制总调用数，并为后续集成和独立审核预留额度。
//! 成功谓词由代码统一计算；“执行者说已完成”“队列跑完了”都不等于验收通过。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio_util::sync::CancellationToken;

use super::agents::{self, CandidateAgent};
use super::artifacts::ArtifactStore;
use super::contracts::{
    AcceptanceCriterion, ArtifactManifest, CheckStatus, Difficulty, EffectivePolicy,
    InvocationResult, NodeKind, NodeState, OrchestrationEvent, ReviewIssue, ReviewReport,
    ReviewVerdict, RunState, TaskNode, VerificationKind,
};
use super::executor::{
    backend_supports_read_only, truncate_utf8, uses_cli_workspace, AgentExecutor, ExecError, InvocationContext,
    TaskContract,
};
use super::persistence::{new_id, Store};
use super::planner;
use super::policy::{
    compute_effective_policy, enforce_criteria_review, has_external_writes, PolicyConfig,
};
use super::registry::InvocationRegistry;
use super::validation::{validate_work_results, ValidationOutcome};
use super::workspace;

#[derive(Clone)]
pub struct Routing {
    pub backend: String,
    /// 评估/审核后端：必须支持只读强制，否则受阻。
    pub review_backend: String,
    pub default_direct_available: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub workspace: PathBuf,
    pub permission: String,
    pub candidates: Vec<CandidateAgent>,
    pub mentioned_agent_ids: Vec<String>,
}

pub struct Deps<'a> {
    pub executor: &'a dyn AgentExecutor,
    pub store: &'a Store,
    pub registry: &'a InvocationRegistry,
    pub artifacts: &'a ArtifactStore,
    pub routing: Routing,
    pub policy_config: PolicyConfig,
    pub cancel: CancellationToken,
    pub sink: Option<Box<dyn Fn(OrchestrationEvent) + Send + Sync>>,
}

/// 成功谓词（第 7 节）：全部必需项 pass、无 blocker/major、版本当前、
/// 必需审核存在且匹配、无取消/阻塞/未核实外部动作。
pub fn success_predicate(
    required_checks: &[(String, CheckStatus)],
    force_review: bool,
    review: Option<&ReviewReport>,
    versions_current: bool,
    no_cancel_or_block: bool,
) -> bool {
    required_checks.iter().all(|(_, status)| *status == CheckStatus::Pass)
        && versions_current
        && no_cancel_or_block
        && review.map(|r| r.blocking_issues().is_empty()).unwrap_or(true)
        && (!force_review
            || review.is_some_and(|r| r.verdict == ReviewVerdict::Pass && r.blocking_issues().is_empty()))
}

/// 按证据来源决定谁能判通过（方案第 7.2 节）：
/// - structural / command / source_check 只认当前版本的程序验证结果，模型审核通过不能覆盖缺口；
/// - model_review 只认独立审核对当前版本的结论；
/// - user 只能由用户回答满足，这里始终保留为 unverified（由流程转入 waiting_input）。
/// 审核者可以指出程序检查遗漏的问题：模型对程序项判 fail 或列出阻塞缺陷时不得放行。
pub fn resolve_required_checks(
    criteria: &[AcceptanceCriterion],
    validation: &ValidationOutcome,
    review: Option<&ReviewReport>,
) -> Vec<(String, CheckStatus)> {
    use super::contracts::IssueSeverity;
    criteria
        .iter()
        .filter(|c| c.required)
        .map(|criterion| {
            let program_status = validation
                .checks
                .iter()
                .find(|check| check.criterion_id == criterion.id)
                .map(|check| check.status)
                .unwrap_or(CheckStatus::Unverified);
            let review_check = review
                .and_then(|r| r.checks.iter().find(|check| check.criterion_id == criterion.id))
                .map(|check| check.status);
            let review_blocks = review.is_some_and(|r| {
                r.issues.iter().any(|issue| {
                    issue.criterion_id == criterion.id
                        && matches!(issue.severity, IssueSeverity::Blocker | IssueSeverity::Major)
                })
            });
            let status = match criterion.verification {
                VerificationKind::Structural | VerificationKind::Command | VerificationKind::SourceCheck => {
                    if program_status == CheckStatus::Fail {
                        CheckStatus::Fail
                    } else if review_blocks || review_check == Some(CheckStatus::Fail) {
                        CheckStatus::Fail
                    } else if program_status == CheckStatus::Pass {
                        CheckStatus::Pass
                    } else {
                        CheckStatus::Unverified
                    }
                }
                VerificationKind::ModelReview => {
                    if review_blocks || review_check == Some(CheckStatus::Fail) {
                        CheckStatus::Fail
                    } else {
                        review_check.unwrap_or(CheckStatus::Unverified)
                    }
                }
                VerificationKind::User => CheckStatus::Unverified,
            };
            (criterion.id.clone(), status)
        })
        .collect()
}

/// 任务是否可能需要写工作区文件：能力标签或文档类交付物。只用于决定
/// 无法隔离后端是否按草稿受限处理，不用于放宽任何权限。
pub fn assessment_may_write(assessment: &super::contracts::TaskAssessment) -> bool {
    if assessment.task_type == super::contracts::TaskType::Document {
        return true;
    }
    assessment.required_capabilities.iter().any(|cap| {
        let cap = cap.to_ascii_lowercase();
        ["write", "edit", "modify", "save_file", "create_file", "workspace"]
            .iter()
            .any(|token| cap.contains(token))
    })
}

struct Run<'a> {
    deps: &'a Deps<'a>,
    task_id: String,
    run_id: String,
    session_id: String,
    revision: u64,
    // 规划、集成和审核沿用实际可用的只读渠道。
    review_backend: String,
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        // 在注册后、真正发出调用前取消，或因存储错误提早退出时也释放注册。
        for pid in self.deps.registry.cancel_run(&self.run_id) {
            crate::kill_process_tree(pid);
        }
    }
}

impl<'a> Run<'a> {
    fn emit(&self, kind: &str, payload: serde_json::Value, node: &str, invocation: &str) {
        if let Ok(seq) = self.deps.store.append_event(&self.run_id, kind, &payload, node, invocation) {
            if let Some(sink) = &self.deps.sink {
                if let Ok(events) = self.deps.store.events_after(&self.run_id, seq - 1) {
                    for event in events {
                        sink(event);
                    }
                }
            }
        }
    }

    fn transition(&mut self, state: RunState, message: &str, kind: &str, payload: serde_json::Value) -> Result<(), String> {
        let ok = self
            .deps
            .store
            .transition(&self.run_id, self.revision, state, message, kind, &payload, "", "")
            .map_err(|e| e.to_string())?;
        if !ok {
            return Err("状态 revision 过期或已终态".into());
        }
        self.revision += 1;
        if let Some(sink) = &self.deps.sink {
            if let Ok(Some(last)) = self.deps.store.latest_event(&self.run_id) {
                sink(last);
            }
        }
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.deps.cancel.is_cancelled()
    }

    fn finish_cancelled(&mut self) {
        if let Some((state, revision)) = self.deps.store.run_state(&self.run_id).ok().flatten() {
            self.revision = revision;
            if state.is_terminal() {
                return;
            }
            if state != RunState::Cancelling {
                let _ = self.transition(RunState::Cancelling, "停止中", "run.cancelling", serde_json::json!({}));
            }
            let _ = self.transition(RunState::Cancelled, "已取消", "run.cancelled", serde_json::json!({}));
        }
    }

    fn next_attempt(&self, node_id: &str) -> u32 {
        self.deps.store.next_attempt(&self.run_id, node_id).unwrap_or(1)
    }

    fn make_ctx(
        &self,
        role: NodeKind,
        node_id: &str,
        read_only: bool,
        backend: &str,
        attempt: u32,
        agent: Option<CandidateAgent>,
    ) -> InvocationContext {
        let invocation_id = new_id("inv");
        let entry = self.deps.registry.register_with_token(
            &invocation_id, &self.session_id, &self.run_id, node_id, self.deps.cancel.child_token(),
        );
        let resolved_backend = agent
            .as_ref()
            .map(|a| a.backend.clone())
            .unwrap_or_else(|| backend.to_string());
        let same_as_main_backend = resolved_backend == self.deps.routing.backend;
        let uses_custom_profile = agent
            .as_ref()
            .is_some_and(|a| !a.is_main && !a.api_profile_id.trim().is_empty());
        let inherit_session_tuning = same_as_main_backend && !uses_custom_profile;
        InvocationContext {
            session_id: self.session_id.clone(),
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(),
            node_id: node_id.to_string(),
            invocation_id,
            attempt,
            role,
            backend: resolved_backend,
            model: if inherit_session_tuning { self.deps.routing.model.clone() } else { None },
            effort: if inherit_session_tuning { self.deps.routing.effort.clone() } else { None },
            workspace: self.deps.routing.workspace.clone(),
            permission: if !read_only && same_as_main_backend {
                self.deps.routing.permission.clone()
            } else {
                String::new()
            },
            read_only,
            timeout_secs: 900,
            cancel: entry.cancel.clone(),
            entry: Some(entry),
            policy_version: super::policy::POLICY_VERSION,
            prompt_version: super::prompts::PROMPT_VERSION,
            agent,
        }
    }
}

// ===== 调用生命周期（第 9.3 / 13.2 节）：首调、重试、修复、备用、重审共用一套工厂 =====
//
// 每次调用都先登记开始再发请求；任何退出路径统一收尾。重试/修复/切换后端必须新建
// invocation_id、尝试号、注册项与取消令牌，不能只改 ID 复用已关闭的注册项。

fn invocation_config(ctx: &InvocationContext) -> serde_json::Value {
    serde_json::json!({
        "model": ctx.model, "effort": ctx.effort, "read_only": ctx.read_only,
        "permission": ctx.permission, "policy_version": ctx.policy_version,
        "prompt_version": ctx.prompt_version,
        "agent_id": ctx.agent.as_ref().map(|a| a.id.clone()),
        "agent_name": ctx.agent.as_ref().map(|a| a.name.clone()),
        "workspace": ctx.workspace,
        "build_tag": super::build_tag(),
    })
}

fn begin_record(deps: &Deps<'_>, ctx: &InvocationContext, limit: u32) -> Result<(), ExecError> {
    if ctx.cancel.is_cancelled() {
        return Err(ExecError::aborted("已停止"));
    }
    let registered = deps.store.try_begin_invocation(
        &ctx.invocation_id,
        &ctx.run_id,
        &ctx.node_id,
        ctx.attempt,
        ctx.role.as_str(),
        &ctx.backend,
        &invocation_config(ctx),
        limit,
    ).map_err(|_| ExecError::failed("无法登记调用，已停止派发"))?;
    if registered {
        return Ok(());
    }
    if matches!(deps.store.run_state(&ctx.run_id), Ok(Some((RunState::Cancelling | RunState::Cancelled, _)))) {
        return Err(ExecError::aborted("已停止"));
    }
    let mut error = ExecError::failed("剩余调用额度不足，已停止派发");
    error.budget_exhausted = true;
    Err(error)
}

/// 统一收尾：写结束时间/错误分类/尝试次数/工具执行标记，累计用量与证据，关闭注册项。
fn record(
    deps: &Deps<'_>,
    ctx: &InvocationContext,
    result: Option<&InvocationResult>,
    error: Option<&ExecError>,
) {
    let tools = result.map(|r| r.usage.tool_calls.max(r.evidence.len() as u64)).unwrap_or(0)
        .max(ctx.entry.as_ref().map_or(0, |entry| entry.tool_calls()));
    let mut usage = result
        .and_then(|r| serde_json::to_value(&r.usage).ok())
        .unwrap_or_else(|| serde_json::json!({"model_requests": error.and_then(|e| e.model_requests)}));
    usage["tool_calls"] = serde_json::json!(tools);
    let _ = deps.store.finish_invocation_ex(
        &ctx.invocation_id,
        &usage,
        error.map(|e| e.message.as_str()),
        error.map(|e| e.kind.as_str()),
        error.and_then(|e| e.status_code),
        error.map(|e| e.attempts_used.max(1)).unwrap_or(1),
        tools > 0 || error.is_some_and(|e| e.tool_execution_started),
        error.and_then(|e| e.retry_after_ms),
    );
    let _ = deps.store.add_usage_stats(&ctx.run_id, 0, tools);
    if let Some(result) = result {
        for record in &result.evidence {
            let _ = deps.store.insert_evidence(&ctx.run_id, record);
        }
    }
    deps.registry.finish(&ctx.invocation_id);
}

/// 调用 future 被丢弃时也要终结已登记的计时和取消令牌。
struct ActiveCall<'a> {
    deps: &'a Deps<'a>,
    ctx: &'a InvocationContext,
    finished: bool,
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        if !self.finished {
            for pid in self.deps.registry.cancel_invocation(&self.ctx.invocation_id) {
                crate::kill_process_tree(pid);
            }
            record(self.deps, self.ctx, None, Some(&ExecError::aborted("调用已中止")));
        }
    }
}

/// 单次真实调用：先扣额与登记，再发请求，所有退出路径统一收尾。
async fn invoke(
    deps: &Deps<'_>,
    ctx: &InvocationContext,
    contract: &TaskContract,
    limit: u32,
) -> Result<InvocationResult, ExecError> {
    if let Err(error) = begin_record(deps, ctx, limit) {
        deps.registry.finish(&ctx.invocation_id);
        return Err(error);
    }
    let mut guard = ActiveCall { deps, ctx, finished: false };
    let mut result = deps.executor.execute(ctx, contract).await;
    if deps.cancel.is_cancelled() || ctx.entry.as_ref().is_some_and(|entry| !entry.is_open()) {
        // 兄弟节点失败或用户取消后，迟到的超时也不能触发新调用。
        let mut aborted = ExecError::aborted("调用已中止");
        match &result {
            Ok(response) => {
                aborted.model_requests = response.usage.model_requests;
                aborted.tool_execution_started = response.usage.tool_calls > 0 || !response.evidence.is_empty();
            }
            Err(error) => {
                aborted.model_requests = error.model_requests;
                aborted.attempts_used = error.attempts_used;
                aborted.tool_execution_started = error.tool_execution_started;
            }
        }
        result = Err(aborted);
    } else if let Ok(response) = &mut result {
        // 丢弃与本次调用不匹配的证据，避免将旧证据持久化或交给审核者。
        response.evidence.retain(|record| record.source_invocation_id == ctx.invocation_id);
    }
    if let Err(error) = &mut result {
        error.message = super::diagnostics::safe_message(&error.message);
        error.tool_execution_started |= ctx.entry.as_ref().is_some_and(|entry| entry.tool_calls() > 0);
    }
    match &result {
        Ok(r) => record(deps, ctx, Some(r), None),
        Err(e) => record(deps, ctx, None, Some(e)),
    }
    guard.finished = true;
    result
}

/// 为下一次尝试创建新的调用身份、尝试号与注册项（取消令牌独立）。
fn renew_ctx(deps: &Deps<'_>, ctx: &InvocationContext) -> InvocationContext {
    let mut next = ctx.clone();
    next.invocation_id = new_id("inv");
    next.attempt = deps
        .store
        .next_attempt(&ctx.run_id, &ctx.node_id)
        .unwrap_or(ctx.attempt + 1);
    let entry = deps
        .registry
        .register_with_token(
            &next.invocation_id, &ctx.session_id, &ctx.run_id, &ctx.node_id, deps.cancel.child_token(),
        );
    next.cancel = entry.cancel.clone();
    next.entry = Some(entry);
    next
}

fn remaining_budget(deps: &Deps<'_>, run_id: &str, budget_total: u32) -> u32 {
    let used = deps.store.used_invocations(run_id).unwrap_or(budget_total);
    budget_total.saturating_sub(used)
}

/// 一批工作节点启动前的预算核算：本批工作调用 + 必需集成 + 必需独立审核必须都能覆盖。
/// 返回 (needed, remaining)，调度器据此在启动任何节点前受阻并保留现有成果。
pub fn batch_budget_check(
    remaining: u32,
    batch_work: u32,
    integrate_reserve: u32,
    review_reserve: u32,
) -> Result<(), (u32, u32)> {
    let needed = batch_work.saturating_add(integrate_reserve).saturating_add(review_reserve);
    if remaining < needed {
        Err((needed, remaining))
    } else {
        Ok(())
    }
}

/// 可取消的补救等待：遵守服务端 Retry-After 提示，超过上限按上限等待。
async fn wait_retry_window(
    deps: &Deps<'_>,
    attempt: u32,
    retry_after_ms: Option<u64>,
) -> Result<(), ExecError> {
    let delay_ms = retry_after_ms
        .unwrap_or_else(|| 500u64.saturating_mul(1u64 << attempt.min(5)))
        .min(30_000);
    if delay_ms == 0 {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = deps.cancel.cancelled() => Err(ExecError::aborted("已停止")),
        _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => Ok(()),
    }
}

/// 每个待执行节点先占一个首调名额。只有剩余的额外名额可供同批重试竞争。
struct BatchBudget {
    limit: u32,
    retries: AtomicU32,
}

impl BatchBudget {
    fn new(total: u32, remaining: u32, first_calls: u32, reserved: u32) -> Self {
        Self {
            limit: total.saturating_sub(reserved),
            retries: AtomicU32::new(remaining.saturating_sub(reserved).saturating_sub(first_calls)),
        }
    }

    fn take_retry(&self) -> bool {
        self.retries.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok()
    }
}

/// 工作/集成节点的同后端补救。可写 CLI 断流后可能已改变外部状态，不能自动重放。
async fn execute_with_retry(
    deps: &Deps<'_>,
    ctx: InvocationContext,
    contract: &TaskContract,
    batch: &BatchBudget,
) -> Result<InvocationResult, ExecError> {
    let mut error = match invoke(deps, &ctx, contract, batch.limit).await {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    if !error.is_retryable()
        || deps.policy_config.max_transient_retries == 0
        || deps.cancel.is_cancelled()
        || (ctx.cancel.is_cancelled() && error.kind != super::executor::TurnErrorKind::Timeout)
        || (!ctx.read_only && uses_cli_workspace(&ctx.backend))
    {
        return Err(error);
    }
    if !batch.take_retry() {
        error.budget_exhausted = true;
        return Err(error);
    }
    let next = renew_ctx(deps, &ctx);
    let wait = tokio::select! {
        biased;
        _ = next.cancel.cancelled() => Err(ExecError::aborted("已停止")),
        result = wait_retry_window(deps, next.attempt.saturating_sub(1), error.retry_after_ms) => result,
    };
    if let Err(error) = wait {
        deps.registry.finish(&next.invocation_id);
        return Err(error);
    }
    invoke(deps, &next, contract, batch.limit).await
}

fn assess_agent(backend: &str) -> CandidateAgent {
    CandidateAgent::synthetic("assessor", "任务评估", "🧭", backend, false)
}

/// 合规的只读备用后端：只从当前已配置/可用的候选中选，且必须是只读可强制的后端。
/// 不跨渠道、不使用未授权候选。
fn read_only_fallbacks(deps: &Deps<'_>, primary: &str) -> Vec<String> {
    if !deps.policy_config.allow_assessment_fallback {
        return Vec::new();
    }
    let mut out = Vec::new();
    let direct_ready = deps.routing.default_direct_available || deps.routing.backend == "direct_api"
        || deps.routing.candidates.iter().any(|c| {
            c.available && c.backend == "direct_api" && (c.is_main || c.id == agents::MAIN_AGENT_ID)
        });
    if primary != "direct_api" && direct_ready {
        out.push("direct_api".to_string());
    }
    let claude_available = deps
        .routing
        .candidates
        .iter()
        .any(|c| c.available && c.backend == "claude_code");
    if primary != "claude_code" && claude_available {
        out.push("claude_code".to_string());
    }
    out.retain(|backend| backend_supports_read_only(backend));
    out
}

struct AssessSuccess {
    assessment: super::contracts::TaskAssessment,
    used_backend: String,
    invocation_id: String,
    fallback_used: bool,
    repaired: bool,
    calls: u32,
}

struct AssessFailure {
    reason_code: &'static str,
    message: String,
    aborted: bool,
    error_kind: Option<String>,
    status_code: Option<u16>,
}

/// 评估调用状态机（第 4.2 节）：一次评估最多 3 次角色调用（首评、一次故障补救、一次格式修复）。
/// - 故障补救：确定性错误只在有合规只读备用后端时切换一次；暂时性错误同后端重试一次；
///   不切换后端去取得更宽权限，也不叠加请求层重试（请求层在调度路径已限 1 次）。
/// - 格式修复：只修 JSON，不重新评估；二次无效进入受阻。
async fn assess_with_remedies(
    run: &mut Run<'_>,
    request: &str,
    roster_context: &str,
    revision: u32,
) -> Result<AssessSuccess, AssessFailure> {
    let deps = run.deps;
    let primary = deps.routing.review_backend.clone();
    let fallbacks = read_only_fallbacks(deps, &primary);
    let mut ctx = run.make_ctx(
        NodeKind::Assess,
        "assess",
        true,
        &primary,
        run.next_attempt("assess"),
        Some(assess_agent(&primary)),
    );
    let mut calls: u32 = 0;
    let mut fault_used = false;
    let mut format_used = false;
    let mut repaired = false;
    let mut fallback_used = false;
    let mut pending_repair: Option<(InvocationResult, String)> = None;

    loop {
        if run.cancelled() {
            return Err(AssessFailure {
                reason_code: "run.cancelled",
                message: "已停止".into(),
                aborted: true,
                error_kind: None,
                status_code: None,
            });
        }
        let contract = match &pending_repair {
            Some((first, error)) => super::triage::assessment_repair_contract(first, error),
            None => super::triage::assessment_contract(request, roster_context, revision),
        };
        // 评估前难度未知。共用的调用计数稍后纳入实际难度对应的预算。
        let result = invoke(deps, &ctx, &contract, super::policy::invocation_budget(Difficulty::L3)).await;
        calls += 1;

        match result {
            Ok(res) => match super::triage::validate_assessment(&res, revision) {
                Ok(assessment) => {
                    return Ok(AssessSuccess {
                        assessment,
                        used_backend: ctx.backend.clone(),
                        invocation_id: ctx.invocation_id.clone(),
                        fallback_used,
                        repaired,
                        calls,
                    });
                }
                Err(parse_error) => {
                    if !format_used && calls < 3 {
                        format_used = true;
                        repaired = true;
                        pending_repair = Some((res, parse_error));
                        ctx = renew_ctx(deps, &ctx);
                        continue;
                    }
                    return Err(AssessFailure {
                        reason_code: "assessment_invalid",
                        message: format!("评估输出无效且修复失败：{parse_error}。请求已保存，尚未执行。"),
                        aborted: false,
                        error_kind: None,
                        status_code: None,
                    });
                }
            },
            Err(error) => {
                if error.aborted || run.cancelled() {
                    return Err(AssessFailure {
                        reason_code: "run.cancelled",
                        message: "已停止".into(),
                        aborted: true,
                        error_kind: Some(error.kind.as_str().into()),
                        status_code: error.status_code,
                    });
                }
                let last_kind = Some(error.kind.as_str().to_string());
                let last_status = error.status_code;
                if !fault_used && calls < 3 {
                    if error.is_deterministic() && error.allows_fallback() {
                        // 确定性错误原样重试无意义：只在允许的只读备用后端间切换一次。
                        if let Some(fallback) = fallbacks.first().cloned() {
                            fault_used = true;
                            let from_backend = ctx.backend.clone();
                            run.emit(
                                "assessment.backend_fallback",
                                serde_json::json!({
                                    "from_backend": from_backend,
                                    "to_backend": fallback,
                                    "error_kind": error.kind.as_str(),
                                    "status_code": error.status_code,
                                    "retry_after_ms": error.retry_after_ms,
                                    "message": truncate_utf8(&error.message, 300),
                                }),
                                "assess",
                                &ctx.invocation_id,
                            );
                            fallback_used = true;
                            let attempt = run.next_attempt("assess");
                            ctx = run.make_ctx(
                                NodeKind::Assess,
                                "assess",
                                true,
                                &fallback,
                                attempt,
                                Some(assess_agent(&fallback)),
                            );
                            continue;
                        }
                        return Err(AssessFailure {
                            reason_code: "assessment_unavailable",
                            message: format!(
                                "评估服务不可用（{}，状态码 {}）：{}。没有允许的备用只读评估服务，请检查配置后重新评估；请求已保存，尚未执行。",
                                error.kind.as_str(),
                                error.status_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                                truncate_utf8(&error.message, 300),
                            ),
                            aborted: false,
                            error_kind: last_kind,
                            status_code: last_status,
                        });
                    }
                    if error.is_retryable()
                        && !error.tool_execution_started
                        && deps.policy_config.max_transient_retries > 0
                    {
                        fault_used = true;
                        let failed_backend = ctx.backend.clone();
                        if let Err(aborted) = wait_retry_window(deps, calls, error.retry_after_ms).await {
                            return Err(AssessFailure {
                                reason_code: "run.cancelled",
                                message: aborted.message,
                                aborted: true,
                                error_kind: Some("aborted".into()),
                                status_code: None,
                            });
                        }
                        run.emit(
                            "assessment.retry",
                            serde_json::json!({
                                "backend": failed_backend,
                                "error_kind": error.kind.as_str(),
                                "status_code": error.status_code,
                                "retry_after_ms": error.retry_after_ms,
                                "attempt": calls + 1,
                            }),
                            "assess",
                            &ctx.invocation_id,
                        );
                        ctx = renew_ctx(deps, &ctx);
                        continue;
                    }
                }
                let reason_code = if error.is_deterministic() || error.tool_execution_started {
                    "assessment_unavailable"
                } else {
                    "assessment_failed"
                };
                return Err(AssessFailure {
                    reason_code,
                    message: format!(
                        "评估调用失败（{}，状态码 {}）：{}。请求已保存，尚未执行。",
                        error.kind.as_str(),
                        error.status_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                        truncate_utf8(&error.message, 300),
                    ),
                    aborted: false,
                    error_kind: last_kind,
                    status_code: last_status,
                });
            }
        }
    }
}

enum ReviewPhase {
    First,
    Repair { first: InvocationResult, error: super::review::ReviewEvalError },
    Fresh,
}

enum ReviewCallOutcome {
    Report(ReviewReport, InvocationContext),
    Failed {
        reason_code: &'static str,
        message: String,
        aborted: bool,
        error_kind: Option<String>,
        status_code: Option<u16>,
    },
}

/// 审核调用状态机（第 7.3 节）：首次解析失败与字段校验失败走同一次受限修复；旧哈希/版本
/// 一律拒收不修复；修复改变实质结论时重新独立审核一次；仍无效则受阻，不重跑工作节点。
#[allow(clippy::too_many_arguments)]
async fn review_with_repair(
    run: &mut Run<'_>,
    request: &str,
    criteria: &[AcceptanceCriterion],
    target: &ArtifactManifest,
    snapshot_items: &[(String, String)],
    evidence: &[super::contracts::EvidenceRecord],
    known_nodes: &[String],
    prior_issues: Option<&[ReviewIssue]>,
    budget_total: u32,
) -> ReviewCallOutcome {
    let deps = run.deps;
    let evidence_ids: Vec<String> = evidence.iter().map(|e| e.evidence_id.clone()).collect();
    let review_agent = CandidateAgent::synthetic(
        "reviewer",
        "独立审核",
        "🔍",
        &run.review_backend,
        false,
    );
    let mut ctx = run.make_ctx(
        NodeKind::Review,
        "review-final",
        true,
        &run.review_backend,
        run.next_attempt("review-final"),
        Some(review_agent),
    );
    let mut phase = ReviewPhase::First;
    let mut repair_used = false;
    let mut fresh_used = false;
    let mut transient_used = false;
    let mut calls: u32 = 0;

    loop {
        if run.cancelled() {
            return ReviewCallOutcome::Failed {
                reason_code: "run.cancelled",
                message: "已停止".into(),
                aborted: true,
                error_kind: None,
                status_code: None,
            };
        }
        if calls >= 6 {
            return ReviewCallOutcome::Failed {
                reason_code: "review_invalid",
                message: "审核调用次数异常达到上限，已保留成果并停止".into(),
                aborted: false,
                error_kind: None,
                status_code: None,
            };
        }
        let contract = match &phase {
            ReviewPhase::Repair { first, error } => super::review::review_repair_contract(
                &super::review::raw_report_text(first),
                &error.repair_hint,
                criteria,
                known_nodes,
                &evidence_ids,
            ),
            _ => super::review::review_contract(
                request,
                1,
                criteria,
                target,
                snapshot_items,
                evidence,
                known_nodes,
                prior_issues,
            ),
        };
        let result = invoke(deps, &ctx, &contract, budget_total).await;
        calls += 1;
        match result {
            Ok(res) => match super::review::evaluate_report(
                &res,
                1,
                criteria,
                target,
                known_nodes,
                &evidence_ids,
            ) {
                Ok(report) => {
                    if let ReviewPhase::Repair { first, .. } = &phase {
                        match super::review::ensure_repair_consistent(first, &report, known_nodes) {
                            Ok(()) => return ReviewCallOutcome::Report(report, ctx),
                            Err(error) if error.kind == super::review::ReviewEvalKind::NeedsFreshReview => {
                                if !fresh_used && remaining_budget(deps, &ctx.run_id, budget_total) > 0 {
                                    fresh_used = true;
                                    run.emit(
                                        "review.fresh_requested",
                                        serde_json::json!({
                                            "reason_code": "repair_changed_verdict",
                                            "message": truncate_utf8(&error.message, 300),
                                        }),
                                        "review-final",
                                        &ctx.invocation_id,
                                    );
                                    ctx = renew_ctx(deps, &ctx);
                                    phase = ReviewPhase::Fresh;
                                    continue;
                                }
                                return ReviewCallOutcome::Failed {
                                    reason_code: if fresh_used { "review_invalid" } else { "budget_exhausted" },
                                    message: format!(
                                        "审核修复改变了实质结论，不能采纳；{}",
                                        if fresh_used {
                                            "重新独立审核仍无法确认，成果已保存".to_string()
                                        } else {
                                            "剩余调用额度不足，无法重新独立审核；成果已保存".to_string()
                                        }
                                    ),
                                    aborted: false,
                                    error_kind: None,
                                    status_code: None,
                                };
                            }
                            Err(error) => {
                                return ReviewCallOutcome::Failed {
                                    reason_code: "review_invalid",
                                    message: format!("审核修复报告无效：{}。成果已保存。", error.message),
                                    aborted: false,
                                    error_kind: None,
                                    status_code: None,
                                };
                            }
                        }
                    }
                    return ReviewCallOutcome::Report(report, ctx);
                }
                Err(error) => {
                    if error.is_repairable() {
                        if !repair_used && remaining_budget(deps, &ctx.run_id, budget_total) > 0 {
                            repair_used = true;
                            run.emit(
                                "review.repair_requested",
                                serde_json::json!({
                                    "error_kind": error.kind.as_str(),
                                    "message": truncate_utf8(&error.message, 300),
                                    "retry_after_ms": serde_json::Value::Null,
                                }),
                                "review-final",
                                &ctx.invocation_id,
                            );
                            ctx = renew_ctx(deps, &ctx);
                            phase = ReviewPhase::Repair { first: res, error };
                            continue;
                        }
                        return ReviewCallOutcome::Failed {
                            reason_code: if repair_used { "review_invalid" } else { "budget_exhausted" },
                            message: if repair_used {
                                format!(
                                    "审核报告无效且已用完一次受限修复：{}。工作成果已保存，仅需重新审核。",
                                    truncate_utf8(&error.message, 300)
                                )
                            } else {
                                "审核报告格式无效，且剩余调用额度不足，无法修复或重审；成果已保存。".into()
                            },
                            aborted: false,
                            error_kind: Some(error.kind.as_str().into()),
                            status_code: None,
                        };
                    }
                    // Stale / NeedsFreshReview（直接返回时）：绝不改写哈希或让旧结论通过。
                    return ReviewCallOutcome::Failed {
                        reason_code: "review_invalid",
                        message: format!(
                            "审核报告无效（{}）：{}。工作成果已保存。",
                            error.kind.as_str(),
                            truncate_utf8(&error.message, 300)
                        ),
                        aborted: false,
                        error_kind: Some(error.kind.as_str().into()),
                        status_code: None,
                    };
                }
            },
            Err(error) => {
                if error.aborted || run.cancelled() {
                    return ReviewCallOutcome::Failed {
                        reason_code: "run.cancelled",
                        message: "已停止".into(),
                        aborted: true,
                        error_kind: Some(error.kind.as_str().into()),
                        status_code: error.status_code,
                    };
                }
                if error.is_retryable()
                    && !error.tool_execution_started
                    && deps.policy_config.max_transient_retries > 0
                    && !transient_used
                    && remaining_budget(deps, &ctx.run_id, budget_total) > 0
                {
                    transient_used = true;
                    let failed_ctx = ctx.clone();
                    if let Err(aborted) = wait_retry_window(deps, calls, error.retry_after_ms).await {
                        return ReviewCallOutcome::Failed {
                            reason_code: "run.cancelled",
                            message: aborted.message,
                            aborted: true,
                            error_kind: Some("aborted".into()),
                            status_code: None,
                        };
                    }
                    run.emit(
                        "review.retry",
                        serde_json::json!({
                            "backend": failed_ctx.backend,
                            "error_kind": error.kind.as_str(),
                            "status_code": error.status_code,
                            "retry_after_ms": error.retry_after_ms,
                        }),
                        "review-final",
                        &failed_ctx.invocation_id,
                    );
                    ctx = renew_ctx(deps, &ctx);
                    continue;
                }
                return ReviewCallOutcome::Failed {
                    reason_code: if error.budget_exhausted { "budget_exhausted" } else { "review_unavailable" },
                    message: format!(
                        "审核服务不可用（{}，状态码 {}）：{}。工作成果已保存。",
                        error.kind.as_str(),
                        error.status_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                        truncate_utf8(&error.message, 300),
                    ),
                    aborted: false,
                    error_kind: Some(error.kind.as_str().into()),
                    status_code: error.status_code,
                };
            }
        }
    }
}

/// 只传已声明的直接依赖，按清单验哈希。缺失或被修改时不能空手启动下游。
fn dependency_inputs(
    artifacts: &ArtifactStore,
    node: &TaskNode,
    manifests: &HashMap<String, ArtifactManifest>,
) -> Result<Vec<String>, ExecError> {
    let mut inputs = Vec::new();
    for id in node.dependencies.iter().filter(|id| *id != "assess") {
        let manifest = manifests.get(id)
            .ok_or_else(|| ExecError::failed(format!("缺少依赖节点 {id} 的已发布产物")))?;
        let items = artifacts.read_snapshot(manifest)
            .map_err(|e| ExecError::failed(format!("依赖节点 {id} 产物核验失败：{e}")))?;
        for (kind, body) in items {
            let content = truncate_utf8(&body, 8_000);
            inputs.push(serde_json::json!({
                "upstream_node": id, "revision": manifest.revision, "item": kind,
                "content": content, "truncated": content.len() < body.len(),
            }).to_string());
        }
    }
    Ok(inputs)
}

/// 组装节点上下文包；返工时附带审核缺陷与上一版产物，避免执行者盲目重跑。
fn build_work_context(
    deps: &Deps<'_>,
    node: &TaskNode,
    request: &str,
    round: u32,
    prior_issues: &[ReviewIssue],
    node_artifacts: &HashMap<String, ArtifactManifest>,
) -> String {
    let node_id = node.node_id.as_str();
    let scope = serde_json::json!({
        "node_id": node_id,
        "read_scopes": node.read_scopes,
        "write_scopes": node.write_scopes,
    });
    let mut pack = format!(
        "冻结需求（版本 1）\n{request}\n\n本节点分工\n{scope}\n只处理本节点目标。遵守已有权限，写入限于声明范围，未声明写范围时只提供分析或候选草稿。"
    );
    if round == 0 && prior_issues.is_empty() {
        return pack;
    }
    let issues: Vec<&ReviewIssue> = prior_issues
        .iter()
        .filter(|i| i.responsible_node_id == node_id)
        .collect();
    if issues.is_empty() {
        pack.push_str("\n\n上游产物已更新，请重新核对本节点的交付物，保留仍然有效的内容。");
    } else {
        let label = round.max(1);
        pack.push_str(&format!("\n\n## 第 {label} 轮返工缺陷单（请逐项修复）\n"));
        for issue in issues {
            pack.push_str(&format!(
                "- [{}]（{} / {}）{}\n  要求修复：{}\n  复测要求：{}\n",
                issue.id,
                issue.criterion_id,
                serde_json::to_string(&issue.severity).unwrap_or_default().trim_matches('"'),
                issue.description,
                issue.required_fix,
                issue.verification
            ));
        }
    }
    if let Some(prev) = node_artifacts.get(node_id) {
        if let Ok(items) = deps.artifacts.read_snapshot(prev) {
            if let Some((_, content)) = items.first() {
                pack.push_str(&format!(
                    "\n\n## 上一版产物参考（v{}）\n{}",
                    prev.revision,
                    truncate_utf8(content, 4000)
                ));
            }
        }
    }
    pack
}

struct WorktreeGuard {
    entries: HashMap<String, (PathBuf, workspace::Worktree)>,
    // 与本轮发布的节点产物一同冻结，局部返工只更新重跑节点。
    frozen: HashMap<String, workspace::WorktreeChanges>,
    /// 不可直接回写主工作区的候选节点（空写范围 / 非 Git / 后端不能隔离）。
    draft_nodes: HashSet<String>,
    /// 非 Git 场景下各节点独立的草稿输出目录。
    draft_dirs: HashMap<String, PathBuf>,
}

impl WorktreeGuard {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            frozen: HashMap::new(),
            draft_nodes: HashSet::new(),
            draft_dirs: HashMap::new(),
        }
    }

    fn mark_draft(&mut self, node_id: &str) {
        self.draft_nodes.insert(node_id.to_string());
    }

    fn mark_draft_dir(&mut self, node_id: &str, dir: PathBuf) {
        self.draft_nodes.insert(node_id.to_string());
        self.draft_dirs.insert(node_id.to_string(), dir);
    }

    fn verify_candidates(&self) -> Result<(), String> {
        for (node, (_, wt)) in &self.entries {
            let frozen = self.frozen.get(node).ok_or_else(|| format!("节点 {node} 缺少候选快照"))?;
            frozen.verify_current(wt)?;
        }
        Ok(())
    }

    fn cleanup_now(&mut self) {
        for (_, (base, wt)) in self.entries.drain() {
            workspace::cleanup(&base, &wt.root);
        }
    }

    // 暂停、审核不可用或合并受阻时，保留包含候选文件的工作树。
    // 无改动的工作树照常回收，无法核实内容时优先保留。
    fn retain_drafts(&mut self, run: &Run<'_>) -> bool {
        let mut paths = Vec::new();
        for (node, (base, wt)) in self.entries.drain() {
            let had_patch = self.frozen.get(&node).is_some_and(|snapshot| !snapshot.is_empty());
            if !had_patch && matches!(workspace::collect_changes(&wt, &node), Ok(changes) if changes.is_empty()) {
                workspace::cleanup(&base, &wt.root);
            } else {
                paths.push(serde_json::json!({"node_id": node, "path": wt.root}));
            }
        }
        for (node, dir) in &self.draft_dirs {
            if std::fs::read_dir(dir).map(|mut items| items.next().is_some()).unwrap_or(true) {
                paths.push(serde_json::json!({"node_id": node, "path": dir}));
            }
        }
        if !paths.is_empty() {
            paths.sort_by_key(|row| row["node_id"].as_str().unwrap_or_default().to_owned());
            run.emit("workspace.drafts_retained", serde_json::json!({"draft_paths": paths}), "", "");
        }
        !paths.is_empty()
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

/// 补证只访问原责任节点的候选和渠道。整批预检通过后才发起只读调用，
/// 没有安全的命令执行环境时保留现有成果，不把原任务交给可写执行者重做。
#[allow(clippy::too_many_arguments)]
async fn supplement_evidence(
    run: &Run<'_>,
    nodes: &[TaskNode],
    criteria: &[AcceptanceCriterion],
    issues: &[ReviewIssue],
    node_artifacts: &HashMap<String, ArtifactManifest>,
    isolated: &WorktreeGuard,
    supplements: &mut HashMap<String, InvocationResult>,
    batch: &BatchBudget,
) -> Result<(), ExecError> {
    let deps = run.deps;
    let mut checks = Vec::new();
    for node in nodes {
        let missing: Vec<_> = criteria.iter().filter(|c| {
            issues.iter().any(|i| i.responsible_node_id == node.node_id && i.criterion_id == c.id)
        }).cloned().collect();
        if missing.is_empty() {
            continue;
        }
        let agent = agents::resolve_assigned_agent(
            &deps.routing.candidates, node.assigned_agent_id.as_deref(),
            &deps.routing.mentioned_agent_ids, &deps.routing.backend,
        );
        if !(cfg!(test) && agent.backend == "fake") {
            if !backend_supports_read_only(&agent.backend) {
                return Err(ExecError::unsupported("原执行渠道无法强制只读，已停止补证"));
            }
            if missing.iter().any(|c| c.verification != VerificationKind::SourceCheck) {
                return Err(ExecError::unsupported("只读工具无法补跑验证命令，请核对原执行环境与命令记录"));
            }
        }
        let workspace = isolated.entries.get(&node.node_id).map(|(_, wt)| &wt.directory)
            .or_else(|| isolated.draft_dirs.get(&node.node_id))
            .unwrap_or(&deps.routing.workspace);
        let manifest = node_artifacts.get(&node.node_id)
            .ok_or_else(|| ExecError::failed("缺少待补证的原始成果"))?;
        let items = deps.artifacts.read_snapshot(manifest).map_err(ExecError::failed)?;
        let text = super::artifacts::delivery_text(&items).unwrap_or_default();
        let contract = TaskContract {
            objective: "只读核对下列缺证项，保留原成果，不重复执行原任务。".into(),
            context_pack: format!("待核对的节点成果（版本 {}）\n{}", manifest.revision, truncate_utf8(&text, 8000)),
            criteria: missing,
            inputs: vec![],
        };
        checks.push((&node.node_id, agent, workspace, contract));
    }
    if checks.is_empty() {
        return Err(ExecError::unsupported("无法定位需要补证的责任节点"));
    }
    for (id, agent, workspace, contract) in checks {
        if run.cancelled() {
            return Err(ExecError::aborted("已停止"));
        }
        let mut ctx = run.make_ctx(
            NodeKind::Validate, id, true, &agent.backend, run.next_attempt(id), Some(agent.clone()),
        );
        ctx.workspace = workspace.clone();
        let result = execute_with_retry(deps, ctx, &contract, batch).await?;
        run.emit("evidence.collected", serde_json::json!({
            "node_id": id, "evidence_refs": result.evidence.iter().map(|e| &e.evidence_id).collect::<Vec<_>>(),
        }), id, &result.invocation_id);
        supplements.insert(id.clone(), result);
    }
    Ok(())
}

/// DAG 并行执行：依赖完成 + 读写不冲突 + 资源锁空闲 + 并发上限才启动。
/// 写节点优先 worktree 隔离；隔离失败/后端不支持工作区覆盖时降为串行。
#[allow(clippy::too_many_arguments)]
async fn execute_work_dag(
    deps: &Deps<'_>,
    run: &mut Run<'_>,
    nodes: &[TaskNode],
    policy: &EffectivePolicy,
    budget_total: u32,
    retry_floor: u32,
    task_may_write: bool,
    round: u32,
    artifact_revision: u32,
    rerun: &HashSet<String>,
    request: &str,
    criteria: &[AcceptanceCriterion],
    prior_issues: &[ReviewIssue],
    node_artifacts: &mut HashMap<String, ArtifactManifest>,
    node_results: &mut HashMap<String, InvocationResult>,
    isolated: &mut WorktreeGuard,
) -> Result<(), ExecError> {
    // 纯集成返工复用已验证的工作节点产物与证据，不再准备工作区或启动节点。
    if rerun.is_empty() {
        return Ok(());
    }
    let to_run: Vec<TaskNode> = nodes
        .iter()
        .filter(|n| rerun.contains(&n.node_id))
        .cloned()
        .collect();
    let mut completed: HashSet<String> = nodes
        .iter()
        .map(|n| n.node_id.clone())
        .filter(|id| !to_run.iter().any(|n| &n.node_id == id))
        .collect();

    let base = deps.routing.workspace.clone();
    let run_dir = deps.artifacts.manifest_path_hint(&run.task_id, &run.run_id);
    let git_ok = workspace::is_git_repo(&base);
    let mut cap = policy.max_concurrency.max(1) as usize;
    let mut prepared: HashMap<String, PathBuf> = HashMap::new();
    let mut node_agents: HashMap<String, CandidateAgent> = HashMap::new();
    let mut read_only_nodes: HashMap<String, bool> = HashMap::new();
    for node in &to_run {
        let assigned = agents::resolve_assigned_agent(
            &deps.routing.candidates,
            node.assigned_agent_id.as_deref(),
            &deps.routing.mentioned_agent_ids,
            &deps.routing.backend,
        );
        let node_backend = assigned.backend.as_str();
        let declared_write = !node.write_scopes.is_empty();
        let is_cli = uses_cli_workspace(node_backend);
        if node_backend == "fake" {
            // 内存假执行器（仅测试）没有真实文件/外部副作用，沿用主工作区语义。
            prepared.insert(node.node_id.clone(), base.clone());
            node_agents.insert(node.node_id.clone(), assigned);
            continue;
        }
        if is_cli {
            if git_ok {
                let existing = isolated
                    .entries
                    .get(&node.node_id)
                    .map(|(_, wt)| wt.clone())
                    .filter(|wt| wt.directory.is_dir());
                let wt = match existing {
                    Some(wt) => Ok(wt),
                    None => workspace::prepare_isolated(&base, &run_dir, &node.node_id),
                };
                match wt {
                    Ok(wt) => {
                        isolated.entries.insert(node.node_id.clone(), (base.clone(), wt.clone()));
                        prepared.insert(node.node_id.clone(), wt.directory);
                        if !declared_write {
                            // 写范围未知：只允许在受控 worktree 生成候选，不自动回写主工作区。
                            isolated.mark_draft(&node.node_id);
                            run.emit(
                                "workspace.draft_only",
                                serde_json::json!({"node_id": node.node_id, "reason_code": "write_scope_missing"}),
                                &node.node_id,
                                "",
                            );
                        }
                    }
                    Err(reason) => {
                        // 隔离失败：不占用主工作区，降级到独立草稿目录并串行。
                        cap = 1;
                        let dir = workspace::scratch_dir(&run_dir, &node.node_id);
                        std::fs::create_dir_all(&dir).map_err(|e| ExecError::failed(format!("无法建立隔离草稿目录：{e}")))?;
                        prepared.insert(node.node_id.clone(), dir.clone());
                        isolated.mark_draft_dir(&node.node_id, dir);
                        run.emit(
                            "workspace.isolation_failed",
                            serde_json::json!({"node_id": node.node_id, "reason": reason, "fallback": "draft_scratch"}),
                            &node.node_id,
                            "",
                        );
                        run.emit(
                            "workspace.draft_only",
                            serde_json::json!({"node_id": node.node_id, "reason_code": "workspace_isolation_failed"}),
                            &node.node_id,
                            "",
                        );
                    }
                }
            } else {
                // 非 Git 项目：使用独立输出目录，只能作为未应用的候选草稿。
                cap = 1;
                let dir = workspace::scratch_dir(&run_dir, &node.node_id);
                std::fs::create_dir_all(&dir).map_err(|e| ExecError::failed(format!("无法建立隔离草稿目录：{e}")))?;
                prepared.insert(node.node_id.clone(), dir.clone());
                isolated.mark_draft_dir(&node.node_id, dir);
                run.emit(
                    "workspace.isolation_failed",
                    serde_json::json!({"node_id": node.node_id, "reason": "非 Git 仓库", "fallback": "draft_scratch"}),
                    &node.node_id,
                    "",
                );
                run.emit(
                    "workspace.draft_only",
                    serde_json::json!({"node_id": node.node_id, "reason_code": "non_git_workspace"}),
                    &node.node_id,
                    "",
                );
            }
        } else if node_backend == "direct_api" {
            // 直连 API 不能指定工作目录也无法隔离：永远只读执行，不写主工作区。
            cap = 1;
            prepared.insert(node.node_id.clone(), base.clone());
            read_only_nodes.insert(node.node_id.clone(), true);
            if declared_write || task_may_write {
                isolated.mark_draft(&node.node_id);
                run.emit(
                    "workspace.draft_only",
                    serde_json::json!({"node_id": node.node_id, "reason_code": "backend_cannot_isolate_workspace"}),
                    &node.node_id,
                    "",
                );
            }
        } else {
            // 未知/不支持工作区覆盖的后端：保守只读 + 草稿。
            cap = 1;
            prepared.insert(node.node_id.clone(), base.clone());
            read_only_nodes.insert(node.node_id.clone(), true);
            isolated.mark_draft(&node.node_id);
            run.emit(
                "workspace.draft_only",
                serde_json::json!({"node_id": node.node_id, "reason_code": "backend_cannot_isolate_workspace"}),
                &node.node_id,
                "",
            );
        }
        node_agents.insert(node.node_id.clone(), assigned);
    }

    let batch = BatchBudget::new(
        budget_total, remaining_budget(deps, &run.run_id, budget_total), to_run.len() as u32, retry_floor,
    );
    let mut pending = to_run;
    let mut running: Vec<TaskNode> = Vec::new();
    let mut inflight: FuturesUnordered<
        std::pin::Pin<Box<dyn std::future::Future<Output = (String, Result<InvocationResult, ExecError>)> + Send + '_>>,
    > = FuturesUnordered::new();

    let dispatch = 'dispatch: loop {
        if deps.cancel.is_cancelled() {
            break Err(ExecError::aborted("已停止"));
        }
        if pending.is_empty() && inflight.is_empty() {
            break Ok(());
        }
        while inflight.len() < cap {
            let Some(index) = pending.iter().position(|node| {
                node.dependencies
                    .iter()
                    .all(|dep| dep == "assess" || completed.contains(dep))
                    && !running.iter().any(|r| planner::conflicts(r, node))
            }) else {
                break;
            };
            let node = pending.remove(index);
            let inputs = match dependency_inputs(&deps.artifacts, &node, node_artifacts) {
                Ok(inputs) => inputs,
                Err(error) => {
                    let _ = deps.store.set_node_state(&run.run_id, &node.node_id, NodeState::Blocked);
                    break 'dispatch Err(error);
                }
            };
            running.push(node.clone());
            let _ = deps.store.set_node_state(&run.run_id, &node.node_id, NodeState::Running);
            if round > 0 {
                let _ = deps.store.set_rework_round(&run.run_id, &node.node_id, round);
            }
            let assigned = node_agents
                .get(&node.node_id)
                .cloned()
                .unwrap_or_else(|| {
                    agents::resolve_assigned_agent(
                        &deps.routing.candidates,
                        node.assigned_agent_id.as_deref(),
                        &deps.routing.mentioned_agent_ids,
                        &deps.routing.backend,
                    )
                });
            let mut ctx = run.make_ctx(
                NodeKind::Work,
                &node.node_id,
                *read_only_nodes.get(&node.node_id).unwrap_or(&false),
                &assigned.backend,
                run.next_attempt(&node.node_id),
                Some(assigned.clone()),
            );
            ctx.workspace = prepared[&node.node_id].clone();
            let node_criteria: Vec<AcceptanceCriterion> = criteria
                .iter()
                .filter(|c| node.criterion_ids.contains(&c.id))
                .cloned()
                .collect();
            let contract = TaskContract {
                objective: node.objective.clone(),
                context_pack: build_work_context(deps, &node, request, round, prior_issues, node_artifacts),
                criteria: node_criteria,
                inputs,
            };
            run.emit(
                "node.started",
                serde_json::json!({
                    "node_id": node.node_id,
                    "workspace": ctx.workspace,
                    "agent_id": assigned.id,
                    "agent_name": assigned.name,
                    "agent_avatar": assigned.avatar,
                    "backend": assigned.backend,
                }),
                &node.node_id,
                &ctx.invocation_id,
            );
            let batch = &batch;
            let node_id = node.node_id.clone();
            inflight.push(Box::pin(async move {
                let result = execute_with_retry(deps, ctx, &contract, batch).await;
                (node_id, result)
            }));
        }
        if inflight.is_empty() {
            break Err(ExecError::failed("DAG 依赖无法满足，存在环或外部依赖缺失"));
        }
        let next = tokio::select! {
            biased;
            _ = deps.cancel.cancelled() => break Err(ExecError::aborted("已停止")),
            next = inflight.next() => next,
        };
        let Some((node_id, result)) = next else { break Ok(()) };
        running.retain(|n| n.node_id != node_id);
        let published = result.and_then(|res| {
            let mut items = vec![("reply".into(), res.text.clone())];
            if let Some((_, wt)) = isolated.entries.get(&node_id) {
                let changes = workspace::collect_changes(wt, &node_id)
                    .map_err(|e| ExecError::failed(format!("无法冻结节点 {node_id} 的候选改动：{e}")))?;
                changes.save_candidate(&run_dir, artifact_revision).map_err(ExecError::failed)?;
                items.push(("workspace_diff".into(), changes.review_snapshot()));
                isolated.frozen.insert(node_id.clone(), changes);
            }
            let manifest = deps.artifacts.publish_text(
                deps.store,
                &run.task_id,
                &run.run_id,
                1,
                &format!("art-{}-{}", run.run_id, node_id),
                artifact_revision,
                &[res.invocation_id.clone()],
                &items,
                &[],
            ).map_err(|e| ExecError::failed(e.to_string()))?;
            Ok((res, manifest))
        });
        match published {
            Ok((res, manifest)) => {
                completed.insert(node_id.clone());
                let _ = deps.store.set_node_state(&run.run_id, &node_id, NodeState::Completed);
                run.emit("node.completed", serde_json::json!({"node_id": node_id}), &node_id, &res.invocation_id);
                run.emit(
                    "artifact.published",
                    serde_json::json!({"artifact_set_id": manifest.artifact_set_id, "revision": manifest.revision, "node_id": node_id}),
                    &node_id,
                    &res.invocation_id,
                );
                node_artifacts.insert(node_id.clone(), manifest);
                let mut res = res;
                if let Some(previous) = node_results.get(&node_id) {
                    super::validation::retain_unresolved_commands(previous, &mut res);
                }
                node_results.insert(node_id, res);
            }
            Err(error) => {
                let node_state = if error.aborted {
                    NodeState::Cancelled
                } else if error.budget_exhausted {
                    NodeState::Blocked
                } else {
                    NodeState::Failed
                };
                let _ = deps.store.set_node_state(&run.run_id, &node_id, node_state);
                break Err(error);
            }
        }
    };
    if dispatch.is_err() {
        // 先中止兄弟调用和重试等待，再等它们完成收尾，最后才允许上层清理工作树。
        for pid in deps.registry.cancel_run(&run.run_id) {
            crate::kill_process_tree(pid);
        }
        if !inflight.is_empty() && tokio::runtime::Handle::try_current().is_ok() {
            let drain = async { while inflight.next().await.is_some() {} };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), drain).await;
        }
        drop(inflight); // 不响应取消的执行器由 ActiveCall 兜底收尾。
        for node in running.iter().chain(pending.iter()) {
            let _ = deps.store.set_node_state(&run.run_id, &node.node_id, NodeState::Cancelled);
        }
    }
    dispatch
}

fn integrator_agent(backend: &str) -> CandidateAgent {
    CandidateAgent::synthetic("integrator", "只读集成", "🧩", backend, false)
}

/// 集成节点仅合并文本与差异摘要，不继承工作节点写权限。
async fn integrate(
    deps: &Deps<'_>,
    run: &mut Run<'_>,
    node_artifacts: &HashMap<String, ArtifactManifest>,
    node_ids: &[String],
    prior_issues: &[ReviewIssue],
    budget_total: u32,
    retry_floor: u32,
    artifact_revision: u32,
) -> Result<ArtifactManifest, ExecError> {
    let mut pack = String::from("合并以下执行者产物，输出集成后的完整交付物：\n");
    for issue in prior_issues.iter().filter(|issue| issue.responsible_node_id == "integrate") {
        pack.push_str(&format!(
            "\n集成返工 [{} / {}] {}：{}\n要求修复：{}\n复测要求：{}\n",
            issue.id, issue.criterion_id, issue.artifact_ref, issue.description,
            issue.required_fix, issue.verification
        ));
    }
    let mut candidate_items = Vec::new();
    for id in node_ids {
        let manifest = node_artifacts
            .get(id)
            .ok_or_else(|| ExecError::failed(format!("缺少节点 {id} 的产物")))?;
        let items = deps
            .artifacts
            .read_snapshot(manifest)
            .map_err(|e| ExecError::failed(format!("产物快照不可读：{e}")))?;
        for (item_id, content) in items {
            pack.push_str(&format!("--- {id}/{item_id} ---\n{content}\n"));
            if item_id == "workspace_diff" {
                candidate_items.push((format!("{id}-workspace_diff"), content));
            }
        }
    }
    let _ = deps.store.set_node_state(&run.run_id, "integrate", NodeState::Running);
    let run_dir = deps.artifacts.manifest_path_hint(&run.task_id, &run.run_id);
    let directory = workspace::scratch_dir(&run_dir, "integrate");
    std::fs::create_dir_all(&directory)
        .map_err(|e| ExecError::failed(format!("无法建立集成目录：{e}")))?;
    let mut ctx = run.make_ctx(
        NodeKind::Integrate,
        "integrate",
        true,
        &run.review_backend,
        run.next_attempt("integrate"),
        Some(integrator_agent(&run.review_backend)),
    );
    ctx.workspace = directory;
    let contract = TaskContract {
        objective: "输出集成后的完整交付物正文。".into(),
        context_pack: pack,
        criteria: vec![],
        inputs: vec![],
    };
    let batch = BatchBudget::new(budget_total, remaining_budget(deps, &run.run_id, budget_total), 1, retry_floor);
    let res = execute_with_retry(deps, ctx, &contract, &batch).await;
    let res = match res {
        Ok(res) => res,
        Err(error) => {
            let ns = if error.aborted {
                NodeState::Cancelled
            } else if error.budget_exhausted {
                NodeState::Blocked
            } else {
                NodeState::Failed
            };
            let _ = deps.store.set_node_state(&run.run_id, "integrate", ns);
            return Err(error);
        }
    };
    let _ = deps.store.set_node_state(&run.run_id, "integrate", NodeState::Completed);
    candidate_items.insert(0, ("integrated".into(), res.text.clone()));
    let manifest = deps
        .artifacts
        .publish_text(
            deps.store,
            &run.task_id,
            &run.run_id,
            1,
            &format!("art-{}-integrated", run.run_id),
            artifact_revision,
            &[res.invocation_id.clone()],
            &candidate_items,
            &[],
        )
        .map_err(|e| ExecError::failed(e.to_string()))?;
    run.emit("integration.completed", serde_json::json!({"revision": manifest.revision}), "integrate", &res.invocation_id);
    Ok(manifest)
}

/// 只有连续两轮的重大缺陷、各节点产物、集成结果和可核对证据都相同才停止。
/// 排除轮次、调用 ID、缺陷 ID 和采集时间。相同节点内部的命令顺序会影响复测结果。
fn rework_fingerprint(
    issues: &[ReviewIssue],
    target: &ArtifactManifest,
    artifacts: &HashMap<String, ArtifactManifest>,
    results: &HashMap<String, InvocationResult>,
    supplements: &HashMap<String, InvocationResult>,
) -> Option<String> {
    use super::contracts::IssueSeverity;
    if !issues.iter().any(|i| matches!(i.severity, IssueSeverity::Blocker | IssueSeverity::Major)) {
        return None;
    }
    let mut defects = issues.iter().map(|i| (
        &i.responsible_node_id, &i.criterion_id, &i.artifact_ref, i.severity as u8,
        i.description.trim(), i.required_fix.trim(), i.verification.trim(),
    )).collect::<Vec<_>>();
    defects.sort_unstable();
    let mut nodes = artifacts.keys().collect::<Vec<_>>();
    nodes.sort_unstable();
    let mut inputs = Vec::with_capacity(nodes.len());
    for id in nodes {
        let records = super::validation::node_evidence(id, results, supplements)
            .map(|e| (&e.kind, &e.command_key, &e.cwd, &e.summary, e.exit_code, e.inspection_only, &e.log_ref, &e.artifact_refs))
            .collect::<Vec<_>>();
        inputs.push((id, &artifacts[id].content_hash, records));
    }
    let bytes = serde_json::to_vec(&(&target.content_hash, defects, inputs)).ok()?;
    Some(super::artifacts::sha256_hex(&bytes))
}

pub async fn run_task(
    deps: &Deps<'_>,
    session_id: &str,
    request: &str,
    idempotency_key: &str,
) -> Result<super::persistence::RunSnapshot, String> {
    let (task_id, run_id, created) = deps
        .store
        .create_run(session_id, request, idempotency_key)
        .map_err(|e| e.to_string())?;
    if !created {
        return snapshot(deps, &run_id);
    }
    run_created_task(deps, session_id, &task_id, &run_id, request).await
}

/// 执行已经由服务层原子创建好的 run（避免再次 create_run 命中幂等键而直接退出）。
pub async fn run_created_task(
    deps: &Deps<'_>,
    session_id: &str,
    task_id: &str,
    run_id: &str,
    request: &str,
) -> Result<super::persistence::RunSnapshot, String> {
    let run_id = run_id.to_string();
    let mut run = Run {
        deps,
        review_backend: deps.routing.review_backend.clone(),
        task_id: task_id.to_string(),
        run_id: run_id.clone(),
        session_id: session_id.to_string(),
        revision: 1,
    };

    if run.cancelled() {
        run.finish_cancelled();
        return snapshot(deps, &run_id);
    }
    if !backend_supports_read_only(&deps.routing.review_backend) {
        run.transition(
            RunState::Blocked,
            "当前策略允许的只读评估服务不可用。请检查调度设置和相应后端配置后重新评估。",
            "run.blocked",
            serde_json::json!({"reason_code":"read_only_backend_unavailable"}),
        )?;
        return snapshot(deps, &run_id);
    }

    let mentioned = &deps.routing.mentioned_agent_ids;
    let team = mentioned.len() > 1;
    if mentioned.len() > planner::MAX_WORK_NODES {
        run.transition(
            RunState::Blocked,
            &format!("本次指定了 {} 个执行角色，单次计划最多支持 {} 个，请分批安排。", mentioned.len(), planner::MAX_WORK_NODES),
            "run.blocked",
            serde_json::json!({"reason_code":"too_many_mentioned_agents"}),
        )?;
        return snapshot(deps, &run_id);
    }

    // 用户显式指定的角色不可用时，显示原因与可选替代；不能因回退悄悄换成未指定角色。
    if !deps.routing.mentioned_agent_ids.is_empty() {
        let unavailable: Vec<&CandidateAgent> = deps
            .routing
            .mentioned_agent_ids
            .iter()
            .filter_map(|id| {
                deps.routing
                    .candidates
                    .iter()
                    .find(|candidate| &candidate.id == id && !candidate.available)
            })
            .collect();
        if !unavailable.is_empty() {
            let available_names: Vec<String> = deps
                .routing
                .candidates
                .iter()
                .filter(|candidate| candidate.available)
                .map(|candidate| candidate.name.clone())
                .collect();
            let reasons: Vec<String> = unavailable
                .iter()
                .map(|candidate| {
                    let why = candidate.unavailable_reason.trim();
                    if why.is_empty() {
                        format!("{}（当前不可用）", candidate.name)
                    } else {
                        format!("{}（{}）", candidate.name, why)
                    }
                })
                .collect();
            let alternatives = if available_names.is_empty() {
                "当前没有其他可用角色".to_string()
            } else {
                format!("可选替代：{}", available_names.join("、"))
            };
            let message = format!(
                "你指定的执行角色当前不可用：{}。{}。请求已保存，尚未执行；请等待角色就绪或改选后重新发送。",
                reasons.join("；"),
                alternatives
            );
            run.transition(
                RunState::Blocked,
                &message,
                "run.blocked",
                serde_json::json!({
                    "reason_code": "mentioned_agent_unavailable",
                    "unavailable_agent_ids": unavailable.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
                    "available_agent_names": available_names,
                }),
            )?;
            return snapshot(deps, &run_id);
        }
    }

    // ===== 必经独立评估 =====
    let assess_agent = CandidateAgent::synthetic(
        "assessor",
        "任务评估",
        "🧭",
        &run.review_backend,
        false,
    );
    let assess_spec = serde_json::json!({
        "node_id":"assess",
        "kind":"assess",
        "objective":"独立评估",
        "assigned_agent_id": assess_agent.id,
        "assigned_agent_name": assess_agent.name,
        "assigned_agent_avatar": assess_agent.avatar,
        "assigned_backend": assess_agent.backend,
    });
    let _ = deps.store.upsert_node(&run_id, &assess_spec, NodeState::Running);
    run.transition(RunState::Assessing, "", "run.assessing", serde_json::json!({}))?;
    let roster_context = agents::format_roster_for_prompt(
        &deps.routing.candidates,
        &deps.routing.mentioned_agent_ids,
    );
    let outcome = match assess_with_remedies(&mut run, request, &roster_context, 1).await {
        Ok(outcome) => outcome,
        Err(failure) => {
            if failure.aborted || run.cancelled() {
                let _ = deps.store.set_node_state(&run_id, "assess", NodeState::Cancelled);
                run.finish_cancelled();
                return snapshot(deps, &run_id);
            }
            let node_state = if failure.reason_code == "assessment_failed" {
                NodeState::Failed
            } else {
                NodeState::Blocked
            };
            let _ = deps.store.set_node_state(&run_id, "assess", node_state);
            let payload = serde_json::json!({
                "reason_code": failure.reason_code,
                "error_kind": failure.error_kind,
                "status_code": failure.status_code,
            });
            run.emit("assessment.failed", payload.clone(), "assess", "");
            run.transition(RunState::Blocked, &failure.message, "run.blocked", payload)?;
            return snapshot(deps, &run_id);
        }
    };
    if run.cancelled() {
        let _ = deps.store.set_node_state(&run_id, "assess", NodeState::Cancelled);
        run.finish_cancelled();
        return snapshot(deps, &run_id);
    }
    let _ = deps.store.set_node_state(&run_id, "assess", NodeState::Completed);
    run.review_backend = outcome.used_backend.clone();
    if outcome.fallback_used {
        let mut actual = assess_spec.clone();
        actual["assigned_backend"] = serde_json::json!(run.review_backend);
        deps.store.upsert_node(&run_id, &actual, NodeState::Completed).map_err(|e| e.to_string())?;
    }
    let assessment = outcome.assessment;
    let recommended_agent = agents::resolve_assigned_agent(
        &deps.routing.candidates,
        assessment.recommended_agent_id.as_deref(),
        &deps.routing.mentioned_agent_ids,
        &deps.routing.backend,
    );
    let mut policy = compute_effective_policy(&assessment, has_external_writes(&assessment), &deps.policy_config);
    if team {
        // L0 的四次调用容不下评估、规划、两名执行者和集成。沿用 L1 的八次总额和串行上限。
        if policy.difficulty == Difficulty::L0 {
            policy.difficulty = Difficulty::L1;
        }
        if !assessment.parallelizable {
            policy.max_concurrency = 1;
        }
        policy.rule_hits.push(format!("explicit_team: {} 名指定执行者，按角色规划", mentioned.len()));
    }
    let criteria = super::triage::freeze_criteria(&assessment);
    enforce_criteria_review(&mut policy, &criteria);
    deps.store.set_policy(&run_id, &serde_json::to_value(&policy).unwrap(), 1).map_err(|e| e.to_string())?;
    run.emit(
        "assessment.completed",
        serde_json::json!({
            "difficulty": policy.difficulty.as_str(),
            "risk": policy.risk.as_str(),
            "force_review": policy.force_review,
            "rule_hits": policy.rule_hits,
            "repaired": outcome.repaired,
            "fallback_used": outcome.fallback_used,
            "backend": outcome.used_backend,
            "calls": outcome.calls,
            "task_type": assessment.task_type,
            "rationale": assessment.rationale,
            "recommended_agent_id": recommended_agent.id,
            "recommended_agent_name": recommended_agent.name,
            "recommended_agent_avatar": recommended_agent.avatar,
            "recommended_backend": recommended_agent.backend,
            "recommended_reason": assessment.recommended_reason,
        }),
        "assess",
        &outcome.invocation_id,
    );

    // ===== 外部动作闸门（第 8.1 节；M1 只准备草稿）=====
    // 发送、发布、删除、桌面操作等可能改变外部状态的工具在 M1 尚无动作预审与回执核验。
    // 先保留需求、评估与策略，不执行任何可能改变外部状态的路径。
    if has_external_writes(&assessment) {
        let payload = serde_json::json!({
            "reason_code": "external_action_requires_review",
            "difficulty": policy.difficulty.as_str(),
            "risk": policy.risk.as_str(),
            "force_review": policy.force_review,
        });
        run.emit("action.gate_blocked", payload.clone(), "", "");
        run.transition(
            RunState::Blocked,
            "该任务包含外部写操作（发送/发布/删除/桌面操作等）。当前版本尚未支持动作预审与结果核验，已保留需求与评估，尚未执行任何外部操作。",
            "run.blocked",
            payload,
        )?;
        return snapshot(deps, &run_id);
    }
    // 调用预算：评估阶段已用调用计入对应等级（第 11.2 节）。
    let budget_total = super::policy::invocation_budget(policy.difficulty);

    // 共同点名即使需要串行交接，也必须先通过分工校验。
    let mut work_nodes;
    if team || (policy.difficulty == Difficulty::L3 && assessment.parallelizable) {
        run.transition(RunState::Planning, "", "run.planning", serde_json::json!({}))?;
        let plan_agent = CandidateAgent::synthetic(
            "planner",
            "任务规划",
            "🗺️",
            &run.review_backend,
            false,
        );
        let plan_spec = serde_json::json!({
            "node_id":"plan",
            "kind":"plan",
            "objective":"生成计划",
            "assigned_agent_id": plan_agent.id,
            "assigned_agent_name": plan_agent.name,
            "assigned_agent_avatar": plan_agent.avatar,
            "assigned_backend": plan_agent.backend,
        });
        let _ = deps.store.upsert_node(&run_id, &plan_spec, NodeState::Running);
        let mut plan_ctx = run.make_ctx(
            NodeKind::Plan,
            "plan",
            true,
            &run.review_backend,
            run.next_attempt("plan"),
            Some(plan_agent),
        );
        let mut repair_attempts: u32 = 0;
        let mut plan_transient_retry_used = false;
        let mut plan_contract = planner::plan_contract(request, &criteria, &roster_context);
        let mut plan_provider_error: Option<ExecError> = None;
        // 计划状态机：校验失败最多纠错一次（新 invocation）；仅结构问题 + 原合同。
        let plan_result: Result<Vec<TaskNode>, planner::PlanIssue> = loop {
            if run.cancelled() {
                let _ = deps.store.set_node_state(&run_id, "plan", NodeState::Cancelled);
                run.finish_cancelled();
                return snapshot(deps, &run_id);
            }
            let res = invoke(deps, &plan_ctx, &plan_contract, budget_total.saturating_sub(2)).await;
            match res {
                Ok(result) => match planner::parse_plan(&result, &criteria)
                    .and_then(|nodes| planner::require_mentioned_workers(nodes, mentioned)) {
                    Ok(nodes) => break Ok(nodes),
                    Err(issue) => {
                        let remaining = remaining_budget(deps, &run_id, budget_total);
                        // 纠错前为最坏情况预留：4 个工作节点 + 集成 + 强制审核。
                        let reserve_after = 4 + 1 + if policy.force_review { 1 } else { 0 };
                        if repair_attempts == 0 && remaining >= 1 + reserve_after {
                            repair_attempts = 1;
                            let raw = if result.text.trim().is_empty() {
                                result
                                    .structured
                                    .as_ref()
                                    .and_then(|value| serde_json::to_string_pretty(value).ok())
                                    .unwrap_or_default()
                            } else {
                                result.text.clone()
                            };
                            run.emit(
                                "plan.repair_requested",
                                serde_json::json!({
                                    "reason_code": issue.reason_code,
                                    "invalid_fields": issue.invalid_fields,
                                    "message": truncate_utf8(&issue.message, 300),
                                    "repair_attempt": repair_attempts,
                                    "invocation_id": plan_ctx.invocation_id,
                                }),
                                "plan",
                                &plan_ctx.invocation_id,
                            );
                            plan_contract = planner::plan_repair_contract(
                                request,
                                &criteria,
                                &roster_context,
                                &raw,
                                &issue,
                            );
                            plan_ctx = renew_ctx(deps, &plan_ctx);
                            continue;
                        }
                        break Err(issue);
                    }
                },
                Err(error) => {
                    if error.aborted || run.cancelled() {
                        let _ = deps.store.set_node_state(&run_id, "plan", NodeState::Cancelled);
                        run.finish_cancelled();
                        return snapshot(deps, &run_id);
                    }
                    if error.is_retryable()
                        && !error.tool_execution_started
                        && deps.policy_config.max_transient_retries > 0
                        && !plan_transient_retry_used
                    {
                        let remaining = remaining_budget(deps, &run_id, budget_total);
                        let reserve_after = 4 + 1 + if policy.force_review { 1 } else { 0 };
                        if remaining >= 2 + reserve_after {
                            plan_transient_retry_used = true;
                            if let Err(aborted) = wait_retry_window(deps, 1, error.retry_after_ms).await {
                                let _ = deps.store.set_node_state(&run_id, "plan", NodeState::Cancelled);
                                let _ = aborted;
                                run.finish_cancelled();
                                return snapshot(deps, &run_id);
                            }
                            run.emit(
                                "plan.retry",
                                serde_json::json!({
                                    "error_kind": error.kind.as_str(),
                                    "status_code": error.status_code,
                                    "retry_after_ms": error.retry_after_ms,
                                    "invocation_id": plan_ctx.invocation_id,
                                }),
                                "plan",
                                &plan_ctx.invocation_id,
                            );
                            plan_ctx = renew_ctx(deps, &plan_ctx);
                            continue;
                        }
                    }
                    plan_provider_error = Some(error.clone());
                    break Err(planner::PlanIssue::new(
                        "provider_error",
                        vec![],
                        truncate_utf8(&error.message, 300),
                    ));
                }
            }
        };
        let remaining_now = remaining_budget(deps, &run_id, budget_total);
        let meta = planner::PlanMeta {
            plan_version: 1,
            task_revision: assessment.task_revision.max(1),
            force_review: policy.force_review,
            remaining_invocations: remaining_now,
            repair_attempts,
        };
        let decision = match plan_result {
            Ok(nodes) => {
                let _ = deps.store.set_node_state(&run_id, "plan", NodeState::Completed);
                let decision = planner::PlanDecision::accepted(nodes, meta);
                work_nodes = decision.work_nodes.clone();
                decision
            }
            Err(issue) => {
                let _ = deps.store.set_node_state(
                    &run_id,
                    "plan",
                    if plan_provider_error.is_some() { NodeState::Failed } else { NodeState::Completed },
                );
                let single_needed = 1 + if policy.force_review { 1 } else { 0 };
                let (decision, blocked_message): (planner::PlanDecision, Option<String>) =
                    if remaining_now < single_needed {
                        let decision = planner::PlanDecision::blocked(Some(&issue), meta)
                            .with_reason("budget_exhausted", issue.invalid_fields.clone());
                        (
                            decision,
                            Some(format!(
                                "计划未通过校验，且剩余调用额度不足（需要 {single_needed} 次，剩余 {remaining_now} 次）。已保留计划诊断与预算快照，暂停等待处理。"
                            )),
                        )
                    } else {
                        match planner::fallback_single_allowed(
                            &assessment,
                            &deps.routing.candidates,
                            &deps.routing.mentioned_agent_ids,
                            &deps.routing.backend,
                        ) {
                            Ok(qualified_id) => {
                                let mut worker = planner::work_node("work-1", request, &criteria, vec![]);
                                worker.assigned_agent_id = Some(qualified_id);
                                let single = vec![worker];
                                let decision = planner::PlanDecision::fallback_single(single, Some(&issue), meta);
                                (decision, None)
                            }
                            Err((code, why)) => {
                                let decision = planner::PlanDecision::blocked(Some(&issue), meta)
                                    .with_reason(code, issue.invalid_fields.clone());
                                let message = format!(
                                    "计划未通过校验（{}：{}），且无法安全回退为单执行者：{}。已保留计划诊断，暂停等待处理。",
                                    issue.reason_code, issue.message, why
                                );
                                (decision, Some(message))
                            }
                        }
                    };
                if let Some(message) = blocked_message {
                    let mut payload = serde_json::to_value(&decision).unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("message".into(), serde_json::json!(truncate_utf8(&message, 500)));
                        object.insert("plan_issue_message".into(), serde_json::json!(truncate_utf8(&issue.message, 300)));
                        if let Some(error) = &plan_provider_error {
                            object.insert("error_kind".into(), serde_json::json!(error.kind.as_str()));
                            object.insert("status_code".into(), serde_json::json!(error.status_code));
                        }
                    }
                    run.emit("plan.completed", payload.clone(), "plan", &plan_ctx.invocation_id);
                    run.transition(RunState::Blocked, &message, "run.blocked", payload)?;
                    return snapshot(deps, &run_id);
                }
                work_nodes = decision.work_nodes.clone();
                decision
            }
        };
        let mut payload = serde_json::to_value(&decision).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(object) = payload.as_object_mut() {
            if let Some(error) = &plan_provider_error {
                object.insert("error_kind".into(), serde_json::json!(error.kind.as_str()));
                object.insert("status_code".into(), serde_json::json!(error.status_code));
                object.insert("message".into(), serde_json::json!(truncate_utf8(&error.message, 300)));
            }
        }
        run.emit("plan.completed", payload, "plan", &plan_ctx.invocation_id);
        if decision.decision == "fallback_single" {
            run.emit(
                "plan.fallback_single",
                serde_json::json!({
                    "reason_code": decision.reason_code,
                    "assigned_agent_id": work_nodes.first().and_then(|node| node.assigned_agent_id.as_ref()),
                    "invalid_fields": decision.invalid_fields,
                    "force_review": policy.force_review,
                }),
                "plan",
                &plan_ctx.invocation_id,
            );
        }
    } else {
        work_nodes = vec![planner::work_node("work-1", request, &criteria, vec![])];
        let remaining_now = remaining_budget(deps, &run_id, budget_total);
        let needed = 1 + if policy.force_review { 1 } else { 0 };
        if remaining_now < needed {
            let message = format!(
                "剩余调用额度不足：需要 {needed} 次，剩余 {remaining_now} 次。请求与评估已保存，尚未执行。"
            );
            run.transition(
                RunState::Blocked,
                &message,
                "run.blocked",
                serde_json::json!({"reason_code": "budget_exhausted", "needed": needed, "remaining": remaining_now}),
            )?;
            return snapshot(deps, &run_id);
        }
        // 未调用规划器：把策略选择写入 routing.decided，不伪造 plan.completed。
        run.emit(
            "routing.decided",
            serde_json::json!({
                "decision": "single_by_policy",
                "planned": false,
                "nodes": ["work-1"],
                "reason_code": "single_by_policy",
                "difficulty": policy.difficulty.as_str(),
                "task_type": assessment.task_type,
                "force_review": policy.force_review,
                "remaining_invocations": remaining_now,
                "recommended_agent_id": recommended_agent.id,
                "recommended_agent_name": recommended_agent.name,
            }),
            "assess",
            &outcome.invocation_id,
        );
    }
    for node in &mut work_nodes {
        let preferred = node
            .assigned_agent_id
            .as_deref()
            .or(Some(recommended_agent.id.as_str()));
        let assigned = agents::resolve_assigned_agent(
            &deps.routing.candidates,
            preferred,
            &deps.routing.mentioned_agent_ids,
            &deps.routing.backend,
        );
        node.assigned_agent_id = Some(assigned.id);
        node.assigned_agent_name = Some(assigned.name);
        node.assigned_agent_avatar = Some(assigned.avatar);
        node.assigned_backend = Some(assigned.backend);
        let _ = deps.store.upsert_node(&run_id, &serde_json::to_value(&node).unwrap(), NodeState::Pending);
    }
    let multi = work_nodes.len() > 1;
    let work_ids: Vec<String> = work_nodes.iter().map(|n| n.node_id.clone()).collect();
    if multi {
        let integrator_agent = integrator_agent(&run.review_backend);
        let integrate_node = TaskNode {
            node_id: "integrate".into(),
            kind: NodeKind::Integrate,
            dependencies: work_ids.clone(),
            assigned_agent_id: Some(integrator_agent.id),
            assigned_agent_name: Some(integrator_agent.name),
            assigned_agent_avatar: Some(integrator_agent.avatar),
            assigned_backend: Some(integrator_agent.backend),
            objective: "集成多份产物".into(),
            criterion_ids: criteria.iter().map(|c| c.id.clone()).collect(),
            ..planner::work_node("integrate", "", &criteria, vec![])
        };
        let _ = deps.store.upsert_node(&run_id, &serde_json::to_value(&integrate_node).unwrap(), NodeState::Pending);
    }
    if policy.force_review {
        let review_node = TaskNode {
            node_id: "review-final".into(),
            kind: NodeKind::Review,
            dependencies: if multi { vec!["integrate".into()] } else { work_ids.clone() },
            assigned_agent_id: Some("reviewer".into()),
            assigned_agent_name: Some("独立审核".into()),
            assigned_agent_avatar: Some("🔍".into()),
            assigned_backend: Some(run.review_backend.clone()),
            objective: "独立验收".into(),
            write_scopes: vec![],
            ..planner::work_node("review-final", "", &criteria, vec![])
        };
        let _ = deps.store.upsert_node(&run_id, &serde_json::to_value(&review_node).unwrap(), NodeState::Pending);
    }

    run.transition(RunState::Executing, "", "run.executing", serde_json::json!({}))?;
    let mut node_artifacts: HashMap<String, ArtifactManifest> = HashMap::new();
    let mut node_results: HashMap<String, InvocationResult> = HashMap::new();
    let mut isolated = WorktreeGuard::new();
    let mut prior_issues: Vec<ReviewIssue> = Vec::new();
    let mut round: u32 = 0;
    let mut evidence_rounds: u32 = 0;
    let mut previous_rework = None;
    let mut evidence_target: Option<ArtifactManifest> = None;
    let mut supplements = HashMap::new();
    let task_may_write = assessment_may_write(&assessment);

    loop {
        if run.cancelled() {
            isolated.cleanup_now();
            run.finish_cancelled();
            return snapshot(deps, &run_id);
        }
        // 首轮执行全部节点。纯集成缺陷只重做集成与独立审核，混合缺陷仅追加相关工作节点。
        let frozen_target = evidence_target.take();
        let integration_only = multi && !prior_issues.is_empty()
            && prior_issues.iter().all(|issue| issue.responsible_node_id == "integrate");
        let mut rerun: HashSet<String> = prior_issues
            .iter()
            .map(|i| i.responsible_node_id.clone())
            .filter(|id| work_ids.contains(id))
            .collect();
        if !integration_only && rerun.is_empty() {
            rerun = work_ids.iter().cloned().collect();
        } else if frozen_target.is_none() {
            // 工作节点已按拓扑排序。上游返工后沿依赖传播，禁止拼接依赖旧版本的下游答复。
            // 只读补证不改版本，也不重放下游工作。
            for node in &work_nodes {
                if node.dependencies.iter().any(|id| rerun.contains(id)) {
                    rerun.insert(node.node_id.clone());
                }
            }
        }
        // 调用预算预留（第 11.2 节）：启动一批节点前先核算本批 + 必需集成/审核所需额度。
        let batch_work = rerun.len() as u32;
        let integrate_reserve = u32::from(multi && frozen_target.is_none());
        let review_reserve = if policy.force_review { 1 } else { 0 };
        let remaining_now = remaining_budget(deps, &run_id, budget_total);
        if let Err((batch_needed, remaining_now)) =
            batch_budget_check(remaining_now, batch_work, integrate_reserve, review_reserve)
        {
            isolated.retain_drafts(&run);
            let message = format!(
                "剩余调用额度不足：本轮需要 {batch_needed} 次（含必需集成/审核预留），剩余 {remaining_now} 次。已保留现有成果与缺陷清单，未启动本轮返工。"
            );
            run.transition(
                RunState::Blocked,
                &message,
                "run.blocked",
                serde_json::json!({
                    "reason_code": "budget_exhausted",
                    "needed": batch_needed,
                    "remaining": remaining_now,
                    "round": round,
                    "evidence_round": evidence_rounds,
                }),
            )?;
            return snapshot(deps, &run_id);
        }
        let work_retry_floor = integrate_reserve + review_reserve;
        // 只有质量返工产生新版本。补证不发布新产物，也不重做写入或集成。
        let artifact_revision = round + 1;
        let execution = if frozen_target.is_some() {
            let batch = BatchBudget::new(budget_total, remaining_now, batch_work, work_retry_floor);
            supplement_evidence(
                &run, &work_nodes, &criteria, &prior_issues, &node_artifacts,
                &isolated, &mut supplements, &batch,
            ).await
        } else {
            let result = execute_work_dag(
                deps, &mut run, &work_nodes, &policy, budget_total, work_retry_floor,
                task_may_write, round, artifact_revision, &rerun, request, &criteria, &prior_issues,
                &mut node_artifacts, &mut node_results, &mut isolated,
            ).await;
            // 重写的节点不能沿用旧版成功证据。未解决的失败仍需要同一命令复测。
            for id in &rerun {
                if let (Some(extra), Some(work)) = (supplements.remove(id), node_results.get_mut(id)) {
                    super::validation::retain_unresolved_commands(&extra, work);
                }
            }
            result
        };
        if let Err(error) = execution {
            isolated.retain_drafts(&run);
            if error.aborted || run.cancelled() {
                run.finish_cancelled();
            } else if error.budget_exhausted {
                run.transition(
                    RunState::Blocked,
                    "剩余额度不足以重试并完成后续步骤，已保留现有成果",
                    "run.blocked",
                    serde_json::json!({"reason_code": "budget_exhausted", "error": truncate_utf8(&error.message, 300), "error_kind": error.kind.as_str(), "status_code": error.status_code}),
                )?;
            } else if let Some(target) = &frozen_target {
                run.transition(
                    RunState::Blocked,
                    &format!("{}。已保留原成果，未重新执行任务。", error.message),
                    "run.blocked",
                    serde_json::json!({
                        "reason_code": "evidence_insufficient",
                        "criteria": prior_issues.iter().map(|i| &i.criterion_id).collect::<Vec<_>>(),
                        "error_kind": error.kind.as_str(), "status_code": error.status_code,
                        "artifact_set_id": target.artifact_set_id, "revision": target.revision,
                    }),
                )?;
            } else {
                // 不支持/未配置（0 次真实请求）属于能力缺口 → 受阻；其余执行失败 → failed。
                let state = if error.kind == super::executor::TurnErrorKind::Request && error.attempts_used == 0 {
                    RunState::Blocked
                } else {
                    RunState::Failed
                };
                let reason_code = if state == RunState::Blocked { "executor_unavailable" } else { "execution_failed" };
                run.transition(
                    state,
                    &format!("{}（{}）", error.message, error.kind.as_str()),
                    "run.failed",
                    serde_json::json!({"reason_code": reason_code, "error_kind": error.kind.as_str(), "status_code": error.status_code}),
                )?;
            }
            return snapshot(deps, &run_id);
        }

        // ===== 集成（多执行者）=====
        let target = if let Some(frozen) = frozen_target {
            frozen
        } else if multi {
            run.transition(RunState::Integrating, "", "run.integrating", serde_json::json!({}))?;
            if round > 0 {
                let _ = deps.store.set_rework_round(&run_id, "integrate", round);
            }
            match integrate(
                deps, &mut run, &node_artifacts, &work_ids, &prior_issues,
                budget_total, review_reserve, artifact_revision,
            ).await {
                Ok(manifest) => manifest,
                Err(error) => {
                    isolated.retain_drafts(&run);
                    if error.aborted || run.cancelled() {
                        run.finish_cancelled();
                    } else if error.budget_exhausted {
                        run.transition(
                            RunState::Blocked,
                            "剩余额度不足以重试集成并完成审核，已保留各节点成果",
                            "run.blocked",
                            serde_json::json!({"reason_code": "budget_exhausted", "node": "integrate", "error": truncate_utf8(&error.message, 300)}),
                        )?;
                    } else {
                        let state = if error.kind == super::executor::TurnErrorKind::Request && error.attempts_used == 0 {
                            RunState::Blocked
                        } else {
                            RunState::Failed
                        };
                        let reason_code = if state == RunState::Blocked { "executor_unavailable" } else { "integration_failed" };
                        run.transition(
                            state,
                            &format!("{}（{}）", error.message, error.kind.as_str()),
                            "run.failed",
                            serde_json::json!({"node": "integrate", "reason_code": reason_code, "error_kind": error.kind.as_str(), "status_code": error.status_code}),
                        )?;
                    }
                    return snapshot(deps, &run_id);
                }
            }
        } else {
            let primary = work_ids.first().map(String::as_str).unwrap_or("work-1");
            node_artifacts
                .get(primary)
                .cloned()
                .ok_or_else(|| format!("缺少 {primary} 产物"))?
        };

        // ===== 必要验证 =====
        run.transition(RunState::Validating, "", "run.validating", serde_json::json!({}))?;
        let snapshot_items = match deps.artifacts.read_snapshot(&target) {
            Ok(items) => items,
            Err(error) => {
                isolated.retain_drafts(&run);
                run.transition(
                    RunState::Blocked, &format!("产物快照不可读：{error}"), "run.blocked",
                    serde_json::json!({"reason_code":"workspace_snapshot_changed", "artifact_set_id":target.artifact_set_id}),
                )?;
                return snapshot(deps, &run_id);
            }
        };
        let evidence: Vec<_> = work_ids.iter()
            .flat_map(|id| super::validation::node_evidence(id, &node_results, &supplements))
            .cloned().collect();
        let outcome_validation = validate_work_results(
            &criteria, &work_nodes, &node_results, &supplements, &snapshot_items,
        );
        run.emit(
            "validation.completed",
            serde_json::json!(outcome_validation
                .checks
                .iter()
                .map(|c| serde_json::json!({
                    "criterion_id": c.criterion_id, "status": c.status,
                    "responsible_node_ids": c.responsible_node_ids, "evidence_refs": c.evidence_refs,
                }))
                .collect::<Vec<_>>()),
            "work-1",
            "",
        );
        let failures = outcome_validation.required_failures(&criteria);
        let unverified = outcome_validation.required_unverified(&criteria);

        if outcome_validation.environment_blocked {
            isolated.retain_drafts(&run);
            run.transition(RunState::Blocked, "环境/权限/依赖缺失", "run.blocked", serde_json::json!({}))?;
            return snapshot(deps, &run_id);
        }

        // 编码、调研等合同可能只包含命令或来源检查，也必须有可展示、可确认的正文。
        if super::artifacts::delivery_text(&snapshot_items).is_none() {
            isolated.retain_drafts(&run);
            run.transition(
                RunState::Blocked,
                "交付正文缺失，已保留现有成果，请查看详情",
                "run.blocked",
                serde_json::json!({
                    "reason_code": "delivery_text_missing",
                    "artifact_set_id": target.artifact_set_id, "revision": target.revision,
                }),
            )?;
            return snapshot(deps, &run_id);
        }

        let mut review_report: Option<ReviewReport> = None;
        if policy.force_review {
            // ===== 独立审核（审集成结果）=====
            run.transition(RunState::Reviewing, "", "run.reviewing", serde_json::json!({}))?;
            let _ = deps.store.set_node_state(&run_id, "review-final", NodeState::Running);
            let mut known_nodes = work_ids.clone();
            if multi {
                known_nodes.push("integrate".into());
            }
            let review_outcome = review_with_repair(
                &mut run,
                request,
                &criteria,
                &target,
                &snapshot_items,
                &evidence,
                &known_nodes,
                if prior_issues.is_empty() { None } else { Some(&prior_issues) },
                budget_total,
            )
            .await;
            match review_outcome {
                ReviewCallOutcome::Report(report, ctx) => {
                    let review_id = new_id("review");
                    deps.store.insert_review(
                        &review_id,
                        &run_id,
                        &ctx.invocation_id,
                        &report,
                        target.revision,
                    ).map_err(|e| e.to_string())?;
                    run.emit(
                        "review.completed",
                        serde_json::json!({
                            "review_id": review_id,
                            "artifact_revision": target.revision,
                            "verdict": serde_json::to_value(&report.verdict).unwrap(),
                            "backend": ctx.backend,
                            "reviewer_invocation_id": ctx.invocation_id,
                        }),
                        "review-final",
                        &ctx.invocation_id,
                    );
                    review_report = Some(report);
                }
                ReviewCallOutcome::Failed {
                    aborted,
                    reason_code,
                    message,
                    error_kind,
                    status_code,
                } if aborted || run.cancelled() => {
                    let _ = (reason_code, message, error_kind, status_code);
                    let _ = deps.store.set_node_state(&run_id, "review-final", NodeState::Cancelled);
                    isolated.cleanup_now();
                    run.finish_cancelled();
                    return snapshot(deps, &run_id);
                }
                ReviewCallOutcome::Failed {
                    reason_code,
                    message,
                    error_kind,
                    status_code,
                    ..
                } => {
                    let _ = deps.store.set_node_state(&run_id, "review-final", NodeState::Blocked);
                    isolated.retain_drafts(&run);
                    run.transition(
                        RunState::Blocked,
                        &message,
                        "run.blocked",
                        serde_json::json!({
                            "reason_code": reason_code,
                            "error_kind": error_kind,
                            "status_code": status_code,
                            "artifact_set_id": target.artifact_set_id,
                            "revision": target.revision,
                        }),
                    )?;
                    return snapshot(deps, &run_id);
                }
            }
            let _ = deps.store.set_node_state(&run_id, "review-final", NodeState::Completed);
        }

        // 审核批准的是含完整补丁摘要的快照，内容变化会使当前结论失效。
        let verified = isolated.verify_candidates().and_then(|_| {
            deps.artifacts.read_snapshot(&target).map(|_| ())
        });
        if let Err(error) = verified {
            isolated.retain_drafts(&run);
            run.transition(
                RunState::Blocked,
                &format!("{error}。已保留候选改动，未回写工作区，请重新核验。"),
                "run.blocked",
                serde_json::json!({
                    "reason_code": "workspace_snapshot_changed",
                    "artifact_set_id": target.artifact_set_id,
                    "revision": target.revision,
                }),
            )?;
            return snapshot(deps, &run_id);
        }

        // ===== 完成判定 / 返工 =====
        let required_checks = resolve_required_checks(&criteria, &outcome_validation, review_report.as_ref());

        let verdict = review_report.as_ref().map(|r| r.verdict);
        let rework_issues: Vec<ReviewIssue> = match verdict {
            Some(ReviewVerdict::Rework) => review_report.as_ref().unwrap().issues.clone(),
            Some(ReviewVerdict::Blocked) => {
                isolated.retain_drafts(&run);
                run.transition(RunState::Blocked, "审核判定受阻", "run.blocked", serde_json::json!({}))?;
                return snapshot(deps, &run_id);
            }
            _ => Vec::new(),
        };

        // 草稿目录没有不可变文件摘要，不能仅凭文字相同推断文件没有变化。
        let current_rework = if isolated.draft_dirs.is_empty() {
            rework_fingerprint(&rework_issues, &target, &node_artifacts, &node_results, &supplements)
        } else {
            None
        };
        if current_rework.is_some() && current_rework == previous_rework {
            isolated.retain_drafts(&run);
            run.transition(
                RunState::ReviewFailed,
                "连续两次审核发现相同的重大问题，产物和证据均未变化，已停止返工",
                "run.review_failed",
                serde_json::json!({
                    "reason_code": "rework_unchanged", "round": round,
                    "artifact_set_id": target.artifact_set_id, "revision": target.revision,
                    "remaining_issues": rework_issues.iter().map(|i| &i.id).collect::<Vec<_>>(),
                }),
            )?;
            return snapshot(deps, &run_id);
        }
        previous_rework = current_rework;

        // 程序验证（命令/来源/结构）缺失证据时单独“补采证据”，不消耗质量返工轮次。
        let mut evidence_issues = Vec::new();
        for check in &outcome_validation.checks {
            if !criteria.iter().any(|c| c.required && c.id == check.criterion_id
                && c.verification != VerificationKind::User)
                || !required_checks.iter().any(|(id, status)| id == &check.criterion_id && *status == CheckStatus::Unverified)
            {
                continue;
            }
            for node_id in &check.responsible_node_ids {
                evidence_issues.push(ReviewIssue {
                    id: new_id("issue"),
                    severity: super::contracts::IssueSeverity::Major,
                    criterion_id: check.criterion_id.clone(),
                    artifact_ref: target.artifact_set_id.clone(),
                    responsible_node_id: node_id.clone(),
                    description: format!("必需验收项 {} 缺少可核验证据：{}", check.criterion_id, check.explanation),
                    required_fix: "仅补齐缺失检查的真实工具证据，保留已有成果，不重复执行原写入动作".into(),
                    verification: "重跑相关检查并提供退出码/日志；不得只靠文字自述".into(),
                });
            }
        }
        let user_unverified: Vec<String> = criteria
            .iter()
            .filter(|c| c.required && c.verification == VerificationKind::User)
            .filter(|c| {
                required_checks
                    .iter()
                    .any(|(id, status)| id == &c.id && *status == CheckStatus::Unverified)
            })
            .map(|c| c.id.clone())
            .collect();
        let needs_evidence = !evidence_issues.is_empty();
        let needs_quality = verdict == Some(ReviewVerdict::Rework) || !failures.is_empty();

        if !needs_quality && !needs_evidence {
            // 先核对其余必需项与独立审核。用户项只能由后续的版本化确认满足。
            let automated_checks: Vec<_> = required_checks.iter()
                .filter(|(id, _)| !user_unverified.contains(id)).cloned().collect();
            let ok = success_predicate(
                &automated_checks,
                policy.force_review,
                review_report.as_ref(),
                true,
                !run.cancelled(),
            );
            if ok {
                // 无法安全回写的候选：只保留草稿，不合并、不报成功。
                let mut draft_ids: Vec<String> = Vec::new();
                for id in &work_ids {
                    if !isolated.draft_nodes.contains(id) {
                        continue;
                    }
                    if let Some(changes) = isolated.frozen.get(id) {
                        if !changes.is_empty() {
                            draft_ids.push(id.clone());
                        }
                    } else if let Some(dir) = isolated.draft_dirs.get(id) {
                        let non_empty = std::fs::read_dir(dir).map(|mut it| it.next().is_some()).unwrap_or(true);
                        if non_empty {
                            draft_ids.push(id.clone());
                        }
                    } else {
                        // direct_api / 未知后端：工作区不可隔离，结果只能是未应用的草稿。
                        draft_ids.push(id.clone());
                    }
                }
                if !draft_ids.is_empty() {
                    isolated.retain_drafts(&run);
                    run.transition(
                        RunState::Blocked,
                        "已生成候选草稿，尚未应用到工作区；当前版本仅对可隔离的已声明写范围自动回写",
                        "run.blocked",
                        serde_json::json!({
                            "reason_code": "draft_only_not_applied",
                            "draft_nodes": draft_ids,
                            "artifact_set_id": target.artifact_set_id,
                            "revision": target.revision,
                        }),
                    )?;
                    return snapshot(deps, &run_id);
                }
                if !user_unverified.is_empty() {
                    if isolated.retain_drafts(&run) {
                        run.transition(
                            RunState::Blocked,
                            "存在尚未应用的文件改动，请先核对保留的草稿。确认文本不能授权回写文件。",
                            "run.blocked",
                            serde_json::json!({"reason_code": "draft_only_not_applied", "artifact_set_id": target.artifact_set_id}),
                        )?;
                    } else {
                        let review_hash = review_report.as_ref().map(|report| {
                            super::artifacts::sha256_hex(&serde_json::to_vec(report).unwrap())
                        });
                        let requirements: Vec<_> = criteria.iter()
                            .filter(|c| user_unverified.contains(&c.id)).map(|c| &c.requirement).collect();
                        run.transition(
                            RunState::WaitingInput,
                            "请在任务详情中核对文本并确认验收",
                            "run.waiting_input",
                            serde_json::json!({
                                "reason_code": "user_confirmation_required", "criteria": user_unverified,
                                "requirements": requirements, "text_only": true, "review_hash": review_hash,
                                "artifact_set_id": target.artifact_set_id, "artifact_revision": target.revision,
                                "artifact_hash": target.content_hash, "task_revision": target.task_revision,
                            }),
                        )?;
                    }
                    return snapshot(deps, &run_id);
                }
                if !isolated.entries.is_empty() {
                    let run_dir = deps.artifacts.manifest_path_hint(&run.task_id, &run.run_id);
                    // 只应用本轮审核绑定的内存补丁，回写时不再生成新补丁。
                    let collected: Vec<_> = work_nodes.iter().filter_map(|node| {
                        isolated.frozen.remove(&node.node_id)
                            .map(|patch| (patch, node.write_scopes.as_slice()))
                    }).collect();
                    if run.cancelled() {
                        isolated.retain_drafts(&run);
                        run.finish_cancelled();
                        return snapshot(deps, &run_id);
                    }
                    match workspace::apply_changes_to_base(
                        &deps.routing.workspace, &run_dir, &collected, deps.policy_config.allow_workspace_apply,
                    ) {
                        Ok(applied) if applied > 0 => {
                            run.emit("workspace.merged", serde_json::json!({"nodes_applied": applied}), "", "");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            isolated.retain_drafts(&run);
                            run.emit(
                                "workspace.merge_failed",
                                serde_json::json!({"reason_code": err.reason, "error": err.message}),
                                "",
                                "",
                            );
                            run.transition(
                                RunState::Blocked,
                                &format!("工作区改动合并受阻：{}", err.message),
                                "run.blocked",
                                serde_json::json!({"reason_code": err.reason, "artifact_set_id": target.artifact_set_id, "revision": target.revision}),
                            )?;
                            return snapshot(deps, &run_id);
                        }
                    }
                }
                isolated.cleanup_now();
                run.transition(
                    RunState::Succeeded,
                    "验收通过",
                    "run.succeeded",
                    serde_json::json!({"artifact_set_id": target.artifact_set_id, "revision": target.revision}),
                )?;
                return snapshot(deps, &run_id);
            }
            isolated.retain_drafts(&run);
            run.transition(
                RunState::Blocked,
                "成功谓词不满足（必需项/审核/版本）",
                "run.blocked",
                serde_json::json!({"reason_code": "success_predicate_unmet", "required_checks": required_checks}),
            )?;
            return snapshot(deps, &run_id);
        }

        // 只缺程序证据：补采一轮（单独记账），仍缺失则受阻，不消耗质量返工轮次。
        if !needs_quality && needs_evidence {
            if evidence_rounds == 0 {
                evidence_rounds += 1;
                let criteria_missing: Vec<String> =
                    evidence_issues.iter().map(|i| i.criterion_id.clone()).collect();
                prior_issues = evidence_issues;
                evidence_target = Some(target);
                run.emit(
                    "evidence.required",
                    serde_json::json!({"round": evidence_rounds, "criteria": criteria_missing}),
                    "",
                    "",
                );
                run.transition(
                    RunState::ReworkRequired,
                    "只读补采必需证据（1/1）",
                    "run.evidence_required",
                    serde_json::json!({"round": evidence_rounds, "criteria": criteria_missing}),
                )?;
                run.transition(RunState::Executing, "", "run.executing", serde_json::json!({"evidence_round": evidence_rounds}))?;
                continue;
            }
            isolated.retain_drafts(&run);
            let missing: Vec<String> = evidence_issues.iter().map(|i| i.criterion_id.clone()).collect();
            run.transition(
                RunState::Blocked,
                "必需验收项仍缺少可核验证据，尚不能交付（已保留成果）",
                "run.blocked",
                serde_json::json!({
                    "reason_code": "evidence_insufficient",
                    "criteria": missing,
                    "artifact_set_id": target.artifact_set_id,
                    "revision": target.revision,
                }),
            )?;
            return snapshot(deps, &run_id);
        }

        if round >= policy.max_rework {
            isolated.retain_drafts(&run);
            let state = if policy.force_review { RunState::ReviewFailed } else { RunState::Blocked };
            let message = if policy.force_review {
                "达到返工上限，仍未通过独立审核"
            } else {
                "无法验证必需项，且已达返工上限"
            };
            run.transition(
                state,
                message,
                "run.review_failed",
                serde_json::json!({"remaining_issues": rework_issues.iter().map(|i| &i.id).collect::<Vec<_>>(), "failures": failures, "unverified": unverified}),
            )?;
            return snapshot(deps, &run_id);
        }

        prior_issues = rework_issues;
        for check in &outcome_validation.checks {
            if !failures.contains(&check.criterion_id) {
                continue;
            }
            for node_id in &check.responsible_node_ids {
                if prior_issues.iter().any(|i| i.criterion_id == check.criterion_id && &i.responsible_node_id == node_id) {
                    continue;
                }
                prior_issues.push(ReviewIssue {
                    id: new_id("issue"),
                    severity: super::contracts::IssueSeverity::Major,
                    criterion_id: check.criterion_id.clone(),
                    artifact_ref: target.artifact_set_id.clone(),
                    responsible_node_id: node_id.clone(),
                    description: format!("必需验收项 {} 程序验证未通过", check.criterion_id),
                    required_fix: "按验收项修正产物并重新运行相关检查".into(),
                    verification: "重跑相关检查并提供退出码/日志".into(),
                });
            }
        }
        round += 1;
        run.transition(
            RunState::ReworkRequired,
            &format!("返工 {round}/{}", policy.max_rework),
            "run.rework",
            serde_json::json!({"round": round, "issues": prior_issues.iter().map(|i| &i.id).collect::<Vec<_>>()}),
        )?;
        run.transition(RunState::Executing, "", "run.executing", serde_json::json!({"round": round}))?;
    }
}

fn snapshot(deps: &Deps<'_>, run_id: &str) -> Result<super::persistence::RunSnapshot, String> {
    deps.store.snapshot(run_id).ok().flatten().ok_or_else(|| "run 不存在".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::contracts::{EvidenceRecord, Usage};
    use super::super::executor::FakeExecutor;
    use super::super::persistence::ensure_schema;
    use std::sync::{Arc, Mutex};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("orch-sched-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (TempDir, Store, ArtifactStore, InvocationRegistry) {
        let dir = TempDir::new();
        let store = Store::new(dir.0.join("pet.db"));
        ensure_schema(store.path()).unwrap();
        let artifacts = ArtifactStore::new(dir.0.join("files"));
        (dir, store, artifacts, InvocationRegistry::new())
    }

    fn routing() -> Routing {
        Routing {
            backend: "fake".into(),
            review_backend: "direct_api".into(),
            default_direct_available: false,
            model: None,
            effort: None,
            workspace: PathBuf::from("."),
            permission: String::new(),
            candidates: Vec::new(),
            mentioned_agent_ids: Vec::new(),
        }
    }

    fn deps<'a>(
        executor: &'a FakeExecutor,
        store: &'a Store,
        registry: &'a InvocationRegistry,
        artifacts: &'a ArtifactStore,
        cancel: CancellationToken,
    ) -> Deps<'a> {
        Deps {
            executor,
            store,
            registry,
            artifacts,
            routing: routing(),
            policy_config: PolicyConfig::default(),
            cancel,
            sink: None,
        }
    }

    fn assessment_json(task_type: &str, each: u8, risk: &str) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1, "task_revision": 1, "task_type": task_type, "tags": [],
            "scores": {"scope":each,"uncertainty":each,"reasoning":each,"dependencies":each,"verification":each,"effort":each},
            "suggested_difficulty": "L0", "suggested_risk": risk, "confidence": 0.9,
            "rationale": [], "missing_information": [], "required_capabilities": [],
            "acceptance_criteria": [], "parallelizable": false
        })
    }

    fn l3_assess(executor: &FakeExecutor) {
        let mut value = assessment_json("coding", 2, "R1");
        value["suggested_difficulty"] = serde_json::json!("L3");
        value["parallelizable"] = serde_json::json!(true);
        let mut res = work_result("", false);
        res.structured = Some(value);
        executor.push(Some(NodeKind::Assess), Ok(res));
    }

    fn work_result(text: &str, with_command_evidence: bool) -> InvocationResult {
        InvocationResult {
            invocation_id: String::new(),
            node_id: String::new(),
            attempt: 1,
            text: text.into(),
            structured: None,
            usage: Usage::default(),
            evidence: if with_command_evidence {
                vec![EvidenceRecord {
                    evidence_id: "ev-cmd".into(),
                    source_invocation_id: String::new(),
                    kind: "command".into(),
                    summary: "cargo test".into(),
                    command_key: "test-fixture".into(),
                    inspection_only: false,
                    cwd: String::new(),
                    exit_code: Some(0),
                    artifact_refs: vec![],
                    log_ref: "ok".into(),
                    created_at: 0,
                }]
            } else if text.contains("来源") {
                vec![EvidenceRecord {
                    evidence_id: "ev-src".into(),
                    source_invocation_id: String::new(),
                    kind: "tool".into(),
                    summary: "read_file src/lib.rs".into(),
                    command_key: String::new(),
                    inspection_only: false,
                    cwd: String::new(),
                    exit_code: None,
                    artifact_refs: vec![],
                    log_ref: "原文".into(),
                    created_at: 0,
                }]
            } else {
                vec![]
            },
            error: None,
            aborted: false,
        }
    }

    fn extract_between(pack: &str, start: &str, end: &str) -> String {
        let Some(i) = pack.find(start) else { return String::new() };
        let rest = &pack[i + start.len()..];
        let Some(j) = rest.find(end) else { return String::new() };
        rest[..j].to_string()
    }

    fn empty_result() -> InvocationResult {
        work_result("", false)
    }

    /// 模拟真实审核模型：从上下文包读取 set_id/hash，按脚本给结论。
    fn generative_review(executor: &FakeExecutor, verdicts: Vec<&'static str>, wrong_hash: bool) {
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            if ctx.role != NodeKind::Review {
                return None;
            }
            let pack = &contract.context_pack;
            let set_id = extract_between(pack, "artifact_set_id=", "，");
            let hash = extract_between(pack, "content_hash=", "）");
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as usize;
            let verdict = verdicts[n.min(verdicts.len() - 1)];
            let required: Vec<&AcceptanceCriterion> = contract.criteria.iter().filter(|c| c.required).collect();
            let checks: Vec<serde_json::Value> = required
                .iter()
                .map(|c| serde_json::json!({"criterion_id": c.id, "status": "pass", "evidence_refs": ["ev-cmd"], "explanation": "退出码0"}))
                .collect();
            let issues = if verdict == "rework" {
                serde_json::json!([{
                    "id": format!("issue-{n}"), "severity": "major",
                    "criterion_id": required.first().map(|c| c.id.clone()).unwrap_or_default(),
                    "artifact_ref": "reply", "responsible_node_id": "work-1",
                    "description": "边界未覆盖", "required_fix": "补边界测试", "verification": "cargo test"
                }])
            } else {
                serde_json::json!([])
            };
            let report = serde_json::json!({
                "schema_version": 1, "task_revision": 1,
                "artifact_set_id": set_id,
                "artifact_hash": if wrong_hash { "stale-hash".to_string() } else { hash },
                "verdict": verdict, "checks": checks, "issues": issues
            });
            let mut result = empty_result();
            result.structured = Some(report);
            Some(Ok(result))
        }));
    }

    fn coding_l2_assess(executor: &FakeExecutor) {
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("coding", 1, "R1")); // 6 分 L2 必审
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
    }

    #[test]
    fn l0_fast_path_one_assess_one_work_no_review() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("writing", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Work), Ok(work_result("改写结果，来源已核对", false)));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "改写这段话", "key-l0",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let roles: Vec<NodeKind> = executor.calls.lock().unwrap().iter().map(|(r, _)| *r).collect();
        assert_eq!(roles, vec![NodeKind::Assess, NodeKind::Work]);
        assert!(snapshot.nodes.iter().all(|n| n["node_id"] != "review-final"));
    }

    #[test]
    fn forced_review_pass_delivers_with_review_record() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", true)));
        generative_review(&executor, vec!["pass"], false);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "修个 bug", "key-review",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(snapshot.reviews.len(), 1);
        assert!(snapshot.nodes.iter().any(|n| n["node_id"] == "review-final"));
        assert!(snapshot.final_artifact_set_id.is_some());
    }

    #[test]
    fn rework_requires_the_failed_command_even_after_an_unrelated_success() {
        for recover in [false, true] {
            let (_dir, store, artifacts, registry) = setup();
            let executor = FakeExecutor::new();
            coding_l2_assess(&executor);
            for attempt in 1..=3 {
                let mut result = work_result("修复结果", true);
                let record = &mut result.evidence[0];
                record.evidence_id = format!("ev-{attempt}");
                if attempt == 1 {
                    record.exit_code = Some(1);
                } else if attempt == 2 || !recover {
                    record.command_key = "status-fixture".into();
                    record.summary = "git status".into();
                }
                executor.push(Some(NodeKind::Work), Ok(result));
            }
            generative_review_pass_without_evidence_refs(&executor, Arc::new(Default::default()));
            let result = futures_util::FutureExt::now_or_never(run_task(
                &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
                "s1", "修复并重新测试", "key-retest",
            )).unwrap().unwrap();
            assert_eq!(calls_of_role(&executor, NodeKind::Work), 3);
            assert_eq!(result.state, if recover { RunState::Succeeded } else { RunState::ReviewFailed });
            let statuses: Vec<_> = store.events_after(&result.run_id, 0).unwrap().into_iter()
                .filter(|e| e.kind == "validation.completed")
                .map(|e| e.payload[0].clone())
                .collect();
            assert_eq!(statuses[1]["status"], "fail");
            assert_eq!(statuses[1]["evidence_refs"], serde_json::json!(["ev-1", "ev-2"]));
            if recover {
                assert_eq!(statuses[2]["evidence_refs"], serde_json::json!(["ev-3"]));
            }
        }
    }

    #[test]
    fn rework_then_pass_delivers_revision_two() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复 v1", true)));
        executor.push(Some(NodeKind::Work), Ok(work_result("修复 v2", true)));
        generative_review(&executor, vec!["rework", "pass"], false);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "修个 bug", "key-rework",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(snapshot.artifacts.len(), 2, "返工必须生成新产物版本");
        assert_eq!(snapshot.reviews.len(), 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "run.rework"));
    }

    #[test]
    fn unchanged_review_stops_only_when_issues_artifacts_and_evidence_repeat() {
        for change in ["none", "text", "evidence", "issue"] {
            let (_dir, store, artifacts, registry) = setup();
            let executor = FakeExecutor::new();
            coding_l2_assess(&executor);
            generative_review(&executor, vec!["rework", "rework", "pass"], false);
            let reviewer = executor.generative.lock().unwrap().take().unwrap();
            *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
                let mut report = reviewer(ctx, contract)?.unwrap();
                if change == "issue" && ctx.attempt == 2 {
                    report.structured.as_mut().unwrap()["issues"][0]["required_fix"] =
                        serde_json::json!("改为增加并发回归测试");
                }
                Some(Ok(report))
            }));
            for n in 1..=3 {
                let mut work = work_result(if change == "text" && n == 2 { "更新结果" } else { "结果" }, true);
                work.evidence[0].created_at = n;
                if change == "evidence" && n == 2 {
                    work.evidence[0].log_ref = "新增一个测试，全部通过".into();
                }
                executor.push(Some(NodeKind::Work), Ok(work));
            }
            let result = probe_run(&deps(&executor, &store, &registry, &artifacts, CancellationToken::new()));
            if change == "none" {
                assert_eq!(result.state, RunState::ReviewFailed, "{}", result.status_message);
                assert_eq!(result.reason_code.as_deref(), Some("rework_unchanged"));
                assert_eq!(result.artifacts.len(), 2);
                assert_eq!(result.reviews.len(), 2);
                assert_eq!(calls_of_role(&executor, NodeKind::Work), 2);
            } else {
                assert_eq!(result.state, RunState::Succeeded, "{change}: {}", result.status_message);
                assert_eq!(result.reviews.len(), 3);
            }
        }
    }

    #[test]
    fn metadata_only_cannot_be_delivered_even_with_passing_commands_and_review() {
        for confirmation in [false, true] {
            let (_dir, store, artifacts, registry) = setup();
            let executor = FakeExecutor::new();
            let mut assessment = assessment_json("coding", 1, "R1");
            if confirmation {
                assessment["acceptance_criteria"] = serde_json::json!([{
                    "id": "approval", "required": true, "verification": "user", "requirement": "核对文本"
                }]);
            }
            executor.push_text(NodeKind::Assess, "", Some(assessment));
            let text = if confirmation { "```json\n{\"summary\":\"完成\",\"artifacts\":[]}\n```" } else { "{\"ok\":true}" };
            executor.push(Some(NodeKind::Work), Ok(work_result(text, true)));
            generative_review(&executor, vec!["pass"], false);
            let result = probe_run(&deps(&executor, &store, &registry, &artifacts, CancellationToken::new()));
            assert_eq!(result.state, RunState::Blocked, "{}", result.status_message);
            assert_eq!(result.reason_code.as_deref(), Some("delivery_text_missing"));
            assert!(result.final_artifact_set_id.is_none());
            assert_eq!(calls_of_role(&executor, NodeKind::Work), 1);
        }
    }

    #[test]
    fn three_strikes_review_failed() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        for text in ["v1", "v2", "v3"] {
            executor.push(Some(NodeKind::Work), Ok(work_result(text, true)));
        }
        generative_review(&executor, vec!["rework"], false);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "修个 bug", "key-strikes",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::ReviewFailed);
        assert_eq!(snapshot.artifacts.len(), 3);
    }

    #[test]
    fn forged_pass_without_evidence_never_succeeds() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("coding", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        for role in [NodeKind::Work, NodeKind::Validate] {
            executor.push(Some(role), Ok(work_result("全部测试通过 PASS", false)));
        }
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "改代码", "key-forged",
        ))
        .unwrap()
        .unwrap();
        assert_ne!(snapshot.state, RunState::Succeeded);
        assert_eq!(snapshot.state, RunState::Blocked);
    }

    #[test]
    fn cancel_before_start_yields_cancelled() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, cancel),
            "s1", "t", "key-cancel",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Cancelled);
    }

    #[test]
    fn reviewer_unavailable_blocks_not_completed() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", true)));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "修个 bug", "key-noreview",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("review_unavailable"));
        // 审核服务不可用只尝试首调一次，不重跑工作节点。
        let review_calls = executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(role, _)| *role == NodeKind::Review)
            .count();
        assert_eq!(review_calls, 1);
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 1);
    }

    #[test]
    fn stale_hash_review_cannot_approve() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", true)));
        generative_review(&executor, vec!["pass"], true);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1", "修个 bug", "key-stale",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("review_invalid"));
        // 旧哈希审核一律拒收且不触发修复调用：只允许首调一次审核。
        let review_calls = executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(role, _)| *role == NodeKind::Review)
            .count();
        assert_eq!(review_calls, 1, "旧哈希不得通过修复改写哈希让旧审核通过");
    }

    #[test]
    fn success_predicate_requires_independent_review_when_forced() {
        let checks = vec![("c1".to_string(), CheckStatus::Pass)];
        assert!(!success_predicate(&checks, true, None, true, true), "执行者自称完成不能算成功");
        assert!(success_predicate(&checks, false, None, true, true));
        assert!(!success_predicate(&checks, false, None, false, true), "版本不当前不能成功");
        assert!(!success_predicate(&checks, false, None, true, false), "取消/阻塞不能成功");
    }

    // ===== P3：并行 / 资源锁 / 隔离 / 集成 =====

    fn plan_two_nodes(executor: &FakeExecutor, same_scope: bool) {
        let scope_b = if same_scope { "a.txt" } else { "b.txt" };
        let nodes = serde_json::json!({"nodes": [
            {"node_id":"work-1","kind":"work","objective":"子任务一","dependencies":[],
             "criterion_ids":["checks-pass"],"read_scopes":[],"write_scopes":["a.txt"],"resource_locks":[]},
            {"node_id":"work-2","kind":"work","objective":"子任务二","dependencies":[],
             "criterion_ids":["checks-pass"],"read_scopes":[],"write_scopes":[scope_b],"resource_locks":[]}
        ]});
        let mut res = empty_result();
        res.structured = Some(nodes);
        executor.push(Some(NodeKind::Plan), Ok(res));
    }

    type Intervals = Arc<Mutex<Vec<(String, u64, u64)>>>;

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// work 节点异步耗时 120ms 并记录区间；integrate 输出 merged。
    fn timed_work_hooks(executor: &FakeExecutor, intervals: Intervals, counts: Arc<Mutex<HashMap<String, u32>>>) {
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            let intervals = intervals.clone();
            let counts = counts.clone();
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        *counts.lock().unwrap().entry(ctx.node_id.clone()).or_insert(0) += 1;
                        let start = now_ms();
                        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                        intervals.lock().unwrap().push((ctx.node_id.clone(), start, now_ms()));
                        let mut res = work_result(&format!("part-{}", ctx.node_id), true);
                        res.invocation_id = ctx.invocation_id.clone();
                        Some(Ok(res))
                    }
                    NodeKind::Integrate => {
                        let mut res = work_result("merged", true);
                        res.invocation_id = ctx.invocation_id.clone();
                        Some(Ok(res))
                    }
                    _ => None,
                }
            })
        }));
    }

    fn overlaps(intervals: &[(String, u64, u64)]) -> bool {
        for i in 0..intervals.len() {
            for j in i + 1..intervals.len() {
                let a = &intervals[i];
                let b = &intervals[j];
                if a.0 != b.0 && a.1 < b.2 && b.1 < a.2 {
                    return true;
                }
            }
        }
        false
    }

    fn p3_deps<'a>(
        executor: &'a FakeExecutor,
        store: &'a Store,
        registry: &'a InvocationRegistry,
        artifacts: &'a ArtifactStore,
        dir: &TempDir,
        backend: &str,
    ) -> Deps<'a> {
        let mut d = deps(executor, store, registry, artifacts, CancellationToken::new());
        d.routing.backend = backend.into();
        d.routing.workspace = dir.0.clone();
        d.policy_config.serial_mvp = false;
        d.policy_config.allow_workspace_apply = true;
        d
    }

    #[test]
    fn independent_nodes_run_concurrently_then_integrate_and_review() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        plan_two_nodes(&executor, false);
        let intervals: Intervals = Arc::new(Mutex::new(Vec::new()));
        let counts = Arc::new(Mutex::new(HashMap::new()));
        timed_work_hooks(&executor, intervals.clone(), counts.clone());
        generative_review(&executor, vec!["pass"], false);
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &p3_deps(&executor, &store, &registry, &artifacts, &dir, "fake"),
                "s1", "大任务", "key-par",
            ))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert!(overlaps(&intervals.lock().unwrap()), "独立写范围应并行");
        assert!(snapshot.nodes.iter().any(|n| n["node_id"] == "integrate"));
        assert_eq!(snapshot.reviews.len(), 1, "最终审的是集成结果");
        assert!(snapshot.final_artifact_set_id.unwrap().ends_with("-integrated"));
    }

    #[test]
    fn conflicting_write_scopes_serialize() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        plan_two_nodes(&executor, true);
        let intervals: Intervals = Arc::new(Mutex::new(Vec::new()));
        let counts = Arc::new(Mutex::new(HashMap::new()));
        timed_work_hooks(&executor, intervals.clone(), counts.clone());
        generative_review(&executor, vec!["pass"], false);
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &p3_deps(&executor, &store, &registry, &artifacts, &dir, "fake"),
                "s1", "大任务", "key-conflict",
            ))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert!(!overlaps(&intervals.lock().unwrap()), "同写范围必须串行，不能静默覆盖");
    }

    #[test]
    fn isolation_failure_degrades_to_serial() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        plan_two_nodes(&executor, false);
        let intervals: Intervals = Arc::new(Mutex::new(Vec::new()));
        let counts = Arc::new(Mutex::new(HashMap::new()));
        timed_work_hooks(&executor, intervals.clone(), counts.clone());
        generative_review(&executor, vec!["pass"], false);
        // claude_code 后端 + 非 Git 工作区 ⇒ worktree 隔离失败 ⇒ 降串行。
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &p3_deps(&executor, &store, &registry, &artifacts, &dir, "claude_code"),
                "s1", "大任务", "key-iso",
            ))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert!(!overlaps(&intervals.lock().unwrap()), "隔离失败降串行");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "workspace.isolation_failed"));
    }

    #[test]
    fn integration_rework_reuses_workers_and_budgets_only_the_affected_roles() {
        for mixed in [false, true] {
            let (dir, store, artifacts, registry) = setup();
            let (task, run, _) = store.create_run("s", "fixture", "integration-rework").unwrap();
            // 初轮六次调用后，余量刚好够重新集成、审核，以及混合缺陷中的一个责任节点。
            store.add_usage_stats(&run, if mixed { 23 } else { 24 }, 0).unwrap();
            let executor = FakeExecutor::new();
            l3_assess(&executor);
            plan_two_nodes(&executor, false);
            generative_review(&executor, vec!["rework", "pass"], false);
            let reviewer = executor.generative.lock().unwrap().take().unwrap();
            *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
                match ctx.role {
                    NodeKind::Work => {
                        let body = format!("{}-v{}", ctx.node_id, ctx.attempt);
                        Some(Ok(work_result(&body, true)))
                    }
                    NodeKind::Integrate => {
                        assert!(ctx.read_only);
                        let pack = &contract.context_pack;
                        assert!(pack.contains("work-2-v1"));
                        if ctx.attempt == 1 {
                            assert!(!pack.contains("结论遗漏"));
                            return Some(Ok(work_result("初次集成", false)));
                        }
                        assert!(pack.contains(if mixed { "work-1-v2" } else { "work-1-v1" }));
                        for needle in ["结论遗漏", "补齐两个分支的结论", "逐项比对", "checks-pass"] {
                            assert!(pack.contains(needle), "集成者未收到 {needle}");
                        }
                        assert!(!pack.contains("补边界测试"), "其他节点的返工指令不应混入");
                        Some(Ok(work_result("修订集成", false)))
                    }
                    NodeKind::Review => {
                        let mut report = reviewer(ctx, contract)?.unwrap();
                        let json = report.structured.as_mut().unwrap();
                        if json["verdict"] == "rework" {
                            let issues = json["issues"].as_array_mut().unwrap();
                            if !mixed {
                                issues.clear();
                            }
                            issues.push(serde_json::json!({
                                "id": "merge-issue", "severity": "major", "criterion_id": "checks-pass",
                                "artifact_ref": "integrated", "responsible_node_id": "integrate",
                                "description": "结论遗漏", "required_fix": "补齐两个分支的结论",
                                "verification": "逐项比对"
                            }));
                        }
                        Some(Ok(report))
                    }
                    _ => None,
                }
            }));
            let d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "fake");
            let snapshot = tokio::runtime::Runtime::new().unwrap()
                .block_on(run_created_task(&d, "s", &task, &run, "fixture")).unwrap();
            assert_eq!(snapshot.state, RunState::Succeeded, "{}", snapshot.status_message);
            assert_eq!(calls_of_role(&executor, NodeKind::Work), if mixed { 3 } else { 2 });
            assert_eq!(calls_of_role(&executor, NodeKind::Integrate), 2);
            assert_eq!(snapshot.reviews.len(), 2);
            assert_ne!(snapshot.reviews[0]["artifact_hash"], snapshot.reviews[1]["artifact_hash"]);
            assert_eq!(snapshot.usage_stats["agent_invocations"], 32);
            let integrator = snapshot.nodes.iter().find(|n| n["node_id"] == "integrate").unwrap();
            assert_eq!(integrator["rework_round"], 1);
        }
    }

    #[test]
    fn rework_refreshes_dependent_inputs_and_reuses_unrelated_nodes() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        let mut plan = empty_result();
        plan.structured = Some(serde_json::json!({"nodes":[
            {"node_id":"work-1","kind":"work","objective":"实现","dependencies":[],"criterion_ids":["checks-pass"]},
            {"node_id":"work-2","kind":"work","objective":"独立分析","dependencies":[],"criterion_ids":["checks-pass"]},
            {"node_id":"work-3","kind":"work","objective":"核对答复","dependencies":["work-1"],"criterion_ids":["checks-pass"]}
        ]}));
        executor.push(Some(NodeKind::Plan), Ok(plan));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let rows = seen.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            let rows = rows.clone();
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        rows.lock().unwrap().push((ctx.node_id.clone(), contract.inputs, contract.context_pack));
                        Some(Ok(work_result(&format!("{}-v{}", ctx.node_id, ctx.attempt), true)))
                    }
                    NodeKind::Integrate => Some(Ok(work_result("合并完成", true))),
                    _ => None,
                }
            })
        }));
        generative_review(&executor, vec!["rework", "pass"], false);
        let snapshot = tokio::runtime::Runtime::new().unwrap().block_on(run_task(
            &p3_deps(&executor, &store, &registry, &artifacts, &dir, "fake"),
            "s1", "复核实现", "deps-rework",
        )).unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "{}", snapshot.status_message);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.iter().filter(|(id, ..)| id == "work-2").count(), 1);
        let inputs = calls.iter().filter(|(id, ..)| id == "work-3")
            .map(|(_, items, _)| items.join("")).collect::<Vec<_>>();
        let (_, _, pack) = calls.iter().rev().find(|(id, ..)| id == "work-3").unwrap();
        assert!(pack.contains("write_scopes") && pack.contains("上游产物已更新"));
        assert!(!pack.contains("返工缺陷单"));
        assert_eq!(inputs.len(), 2);
        assert!(inputs[0].contains("work-1-v1"));
        assert!(inputs[1].contains("work-1-v2") && !inputs[1].contains("work-1-v1"));
    }

    #[test]
    fn rework_reruns_only_responsible_node_and_reintegrates() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        plan_two_nodes(&executor, false);
        let intervals: Intervals = Arc::new(Mutex::new(Vec::new()));
        let counts = Arc::new(Mutex::new(HashMap::new()));
        timed_work_hooks(&executor, intervals.clone(), counts.clone());
        generative_review(&executor, vec!["rework", "pass"], false);
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &p3_deps(&executor, &store, &registry, &artifacts, &dir, "fake"),
                "s1", "大任务", "key-targeted",
            ))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let counts = counts.lock().unwrap();
        assert_eq!(counts["work-1"], 2, "责任节点返工重跑");
        assert_eq!(counts["work-2"], 1, "已通过节点不重跑");
        assert_eq!(snapshot.reviews.len(), 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert_eq!(events.iter().filter(|e| e.kind == "integration.completed").count(), 2, "返工后重新集成");
        let work1 = snapshot.nodes.iter().find(|n| n["node_id"] == "work-1").unwrap();
        assert_eq!(work1["state"], "completed");
        assert_eq!(work1["rework_round"], 1);
    }

    #[test]
    fn service_precreated_run_executes_and_pure_qa_succeeds_without_tools() {
        let (_dir, store, artifacts, registry) = setup();
        let (task_id, run_id, created) = store.create_run("s1", "帮我找两个适合旅游的国家", "send-1").unwrap();
        assert!(created);
        let executor = FakeExecutor::new();
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("qa", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(
            Some(NodeKind::Work),
            Ok(work_result("推荐日本和泰国。\n```json\n{\"summary\":\"推荐两个旅游国家\",\"artifacts\":[]}\n```", false)),
        );
        let snapshot = futures_util::FutureExt::now_or_never(run_created_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            &task_id,
            &run_id,
            "帮我找两个适合旅游的国家",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let work1 = snapshot.nodes.iter().find(|n| n["node_id"] == "work-1").unwrap();
        assert_eq!(work1["state"], "completed");
    }

    #[test]
    fn mid_run_cancel_with_bumped_revision_still_reaches_cancelled() {
        let (_dir, store, artifacts, registry) = setup();
        let (task_id, run_id, _) = store.create_run("s1", "t", "key-bump").unwrap();
        let executor = FakeExecutor::new();
        let cancel = CancellationToken::new();
        let store_ref = store.path().to_path_buf();
        let cancel_clone = cancel.clone();
        let run_clone = run_id.clone();
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            if ctx.role == NodeKind::Assess {
                // 模拟 Service::cancel 在运行中把数据库推进到 Cancelling（revision+1）后才取消令牌。
                let s = Store::new(store_ref.clone());
                let _ = s.transition(&run_clone, 2, RunState::Cancelling, "停止中", "run.cancelling", &serde_json::json!({}), "", "");
                cancel_clone.cancel();
                Some(Err(ExecError::aborted("已停止")))
            } else {
                None
            }
        }));
        let snapshot = futures_util::FutureExt::now_or_never(run_created_task(
            &deps(&executor, &store, &registry, &artifacts, cancel),
            "s1",
            &task_id,
            &run_id,
            "t",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Cancelled);
    }

    #[test]
    fn rework_passes_prior_issues_to_worker_contract() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        let seen_packs = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = seen_packs.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            let seen_clone = seen_clone.clone();
            Box::pin(async move {
                if ctx.role == NodeKind::Work {
                    seen_clone.lock().unwrap().push(contract.context_pack);
                    Some(Ok(work_result("修复后代码", true)))
                } else {
                    None
                }
            })
        }));
        generative_review(&executor, vec!["rework", "pass"], false);
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
                "s1",
                "修个 bug",
                "key-rework-pack",
            ))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded);
        let packs = seen_packs.lock().unwrap();
        assert_eq!(packs.len(), 2);
        assert!(packs[1].contains("返工缺陷单") && packs[1].contains("补边界测试"));
    }

    #[test]
    fn assessor_recommendation_routes_work_node_to_codex_and_dsh() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess_json = assessment_json("coding", 1, "R1");
        assess_json["recommended_agent_id"] = serde_json::json!("builtin-codex");
        assess_json["recommended_reason"] = serde_json::json!("代码实现交由 Codex");
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assess_json);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        let seen_backends = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_clone = seen_backends.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            let seen_clone = seen_clone.clone();
            Box::pin(async move {
                if ctx.role == NodeKind::Work {
                    seen_clone
                        .lock()
                        .unwrap()
                        .push((ctx.backend.clone(), ctx.agent.as_ref().map(|a| a.id.clone())));
                    Some(Ok(work_result("Codex 已实现并测试通过。", true)))
                } else {
                    None
                }
            })
        }));
        generative_review(&executor, vec!["pass"], false);
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "codex", "⌘", "codex", false),
            CandidateAgent::synthetic("builtin-dsh", "dsh", "⌘", "dsh", false),
        ];
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "实现排序函数", "key-route-codex"))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(
            seen_backends.lock().unwrap().as_slice(),
            &[("codex".to_string(), Some("builtin-codex".to_string()))]
        );
        let work1 = snapshot.nodes.iter().find(|n| n["node_id"] == "work-1").unwrap();
        assert_eq!(work1["assigned_agent_id"], "builtin-codex");
        assert_eq!(work1["assigned_backend"], "codex");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        let assess_evt = events.iter().find(|e| e.kind == "assessment.completed").unwrap();
        assert_eq!(assess_evt.payload["recommended_agent_id"], "builtin-codex");
    }

    #[test]
    fn dependency_fan_in_checks_each_snapshot_before_truncating() {
        let (_dir, store, artifacts, _) = setup();
        let work = planner::work_node("work-3", "复核", &[], vec!["work-1".into(), "work-2".into()]);
        let mut manifests = HashMap::new();
        let publish = |id: &str, text: String| {
            artifacts.publish_text(
                &store, "task", "run", 1, id, 2, &[], &[("reply".into(), text)], &[],
            ).unwrap()
        };
        manifests.insert("work-1".into(), publish("work-1", "你".repeat(3000)));
        assert!(dependency_inputs(&artifacts, &work, &manifests).is_err());
        manifests.insert("work-2".into(), publish("work-2", "另一份报告".into()));

        let inputs = dependency_inputs(&artifacts, &work, &manifests).unwrap();
        assert_eq!(inputs.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&inputs[0]).unwrap();
        assert_eq!(first["content"], "你".repeat(8000 / 3));
        assert_eq!(first["truncated"], true);
        assert_eq!(first["revision"], 2);
        assert!(inputs[1].contains("另一份报告"));

        // A change beyond the excerpt boundary invalidates the entire input.
        let path = &manifests["work-1"].items[0].uri;
        std::fs::write(path, format!("{}已改动", "你".repeat(3000))).unwrap();
        assert!(dependency_inputs(&artifacts, &work, &manifests).is_err());
    }

    #[test]
    fn five_requested_workers_block_before_assessment() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.mentioned_agent_ids = (1..=5).map(|i| format!("role-{i}")).collect();
        let snapshot = tokio::runtime::Runtime::new().unwrap().block_on(run_task(
            &d, "s1", "五人分工", "excess-workers",
        )).unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert!(snapshot.status_message.contains("最多支持 4"));
        assert!(executor.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_role_after_repair_blocks_before_any_work() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        plan_two_nodes(&executor, false);
        plan_two_nodes(&executor, false);
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("builtin-claude", "claude", "", "claude_code", false),
            CandidateAgent::synthetic("builtin-opencode", "opencode", "", "opencode", false),
        ];
        d.routing.mentioned_agent_ids = vec!["builtin-claude".into(), "builtin-opencode".into()];
        let snapshot = tokio::runtime::Runtime::new().unwrap().block_on(run_task(
            &d, "s1", "@claude @opencode 分工", "missing-role",
        )).unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert!(snapshot.status_message.contains("builtin-opencode"), "{}", snapshot.status_message);
        assert!(!executor.calls.lock().unwrap().iter().any(|(kind,_)| *kind == NodeKind::Work));
    }

    #[test]
    fn explicit_four_cli_roles_plan_and_pass_only_declared_inputs() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess = work_result("", false);
        assess.structured = Some(assessment_json("qa", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess));
        let builtins = crate::collaboration::builtin_agents();
        assert_eq!(builtins.len(), 4);
        let nodes = builtins.iter().enumerate().map(|(idx, agent)| {
            let deps = if idx == 0 { vec![] } else { vec![format!("work-{idx}")] };
            serde_json::json!({"node_id":format!("work-{}", idx+1),"kind":"work",
                "assigned_agent_id":agent.id,"objective":format!("分析步骤 {}", idx+1),
                "dependencies":deps,"criterion_ids":["cover-request"]})
        }).collect::<Vec<_>>();
        let mut plan = work_result("", false);
        plan.structured = Some(serde_json::json!({"nodes":nodes}));
        let mut missed = plan.clone();
        missed.structured.as_mut().unwrap()["nodes"][3]["assigned_agent_id"] = serde_json::json!("builtin-dsh");
        executor.push(Some(NodeKind::Plan), Ok(missed));
        executor.push(Some(NodeKind::Plan), Ok(plan));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let observed = seen.clone();
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            if ctx.role == NodeKind::Work {
                observed.lock().unwrap().push((ctx.backend.clone(), contract.message(), ctx.workspace.clone()));
                Some(Ok(work_result(&format!("结论来自-{}", ctx.backend), false)))
            } else if ctx.role == NodeKind::Integrate {
                Some(Ok(work_result("已汇总四个分析结果。", false)))
            } else { None }
        }));
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.candidates = builtins.iter().map(|a|
            CandidateAgent::synthetic(&a.id, &a.name, "", &a.backend, false)).collect();
        d.routing.mentioned_agent_ids = builtins.iter().map(|a| a.id.clone()).collect();
        let snapshot = tokio::runtime::Runtime::new().unwrap().block_on(run_task(
            &d, "s1", "@claude @codex @dsh @opencode 依次分析", "four-cli")).unwrap();
        let rows = seen.lock().unwrap();
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["claude_code", "codex", "dsh", "opencode"], "{}", snapshot.status_message);
        assert!(rows[3].1.contains("结论来自-dsh"));
        assert!(!rows[3].1.contains("结论来自-codex"));
        assert!(rows.iter().all(|r| r.2 != dir.0));
        assert_eq!(snapshot.state, RunState::Succeeded, "{}", snapshot.status_message);
    }

    #[test]
    fn explicit_mention_overrides_assessor_and_routes_to_dsh() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess_json = assessment_json("research", 0, "R0");
        assess_json["recommended_agent_id"] = serde_json::json!("main");
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assess_json);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_clone = seen.clone();
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            if ctx.role == NodeKind::Work {
                seen_clone
                    .lock()
                    .unwrap()
                    .push((ctx.backend.clone(), ctx.agent.as_ref().map(|a| a.id.clone())));
                Some(Ok(work_result("DSH 分析完成（来源：已核对）。", false)))
            } else {
                None
            }
        }));
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "codex", "⌘", "codex", false),
            CandidateAgent::synthetic("builtin-dsh", "dsh", "⌘", "dsh", false),
        ];
        d.routing.mentioned_agent_ids = vec!["builtin-dsh".into()];
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "@dsh 分析这个方案", "key-mention-dsh"))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("dsh".to_string(), Some("builtin-dsh".to_string()))]
        );
    }

    #[test]
    fn cross_backend_routing_does_not_leak_main_model_effort_or_permission() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut assess_json = assessment_json("coding", 1, "R1");
        assess_json["recommended_agent_id"] = serde_json::json!("builtin-codex");
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assess_json);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));

        let seen = Arc::new(Mutex::new(Vec::<(NodeKind, String, Option<String>, Option<String>, String)>::new()));
        let seen_clone = seen.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            let seen_clone = seen_clone.clone();
            Box::pin(async move {
                seen_clone.lock().unwrap().push((
                    ctx.role,
                    ctx.backend.clone(),
                    ctx.model.clone(),
                    ctx.effort.clone(),
                    ctx.permission.clone(),
                ));
                match ctx.role {
                    NodeKind::Work => Some(Ok(work_result("已实现", true))),
                    NodeKind::Review => {
                        let pack = &contract.context_pack;
                        let set_id = extract_between(pack, "artifact_set_id=", "，");
                        let hash = extract_between(pack, "content_hash=", "）");
                        let mut res = empty_result();
                        res.structured = Some(serde_json::json!({
                            "schema_version": 1, "task_revision": 1,
                            "artifact_set_id": set_id, "artifact_hash": hash,
                            "verdict": "pass",
                            "checks": [{"criterion_id": "checks-pass", "status": "pass", "evidence_refs": ["ev-cmd"], "explanation": "ok"}],
                            "issues": []
                        }));
                        Some(Ok(res))
                    }
                    _ => None,
                }
            })
        }));

        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        d.routing.model = Some("deepseek-chat".into());
        d.routing.effort = Some("high".into());
        d.routing.permission = "acceptEdits".into();
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "codex", "⌘", "codex", false),
        ];

        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "写个排序", "key-cross-leak"))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let calls = seen.lock().unwrap();
        let work_call = calls.iter().find(|c| c.0 == NodeKind::Work).unwrap();
        assert_eq!(work_call.1, "codex");
        assert_eq!(work_call.2, None, "不得把 direct_api 的 model 透传给 codex");
        assert_eq!(work_call.3, None, "不得把主会话 effort 透传给不同后端");
        assert_eq!(work_call.4, "", "不得把主会话 permission 透传给不同后端");

        let review_call = calls.iter().find(|c| c.0 == NodeKind::Review).unwrap();
        assert_eq!(review_call.1, "direct_api");
        assert_eq!(review_call.2.as_deref(), Some("deepseek-chat"));
        assert_eq!(review_call.4, "", "只读审核节点不得继承写入 permission");
    }

    fn init_git_repo(dir: &PathBuf, files: &[(&str, &str)]) {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "qa@test"]);
        run(&["config", "user.name", "qa"]);
        for (name, content) in files {
            let path = dir.join(name);
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(path, content).unwrap();
            run(&["add", name]);
        }
        run(&["commit", "-q", "-m", "init"]);
    }

    #[test]
    fn parallel_git_worktrees_merge_changes_on_success_and_preserve_on_rework() {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(&dir.0, &[("a.txt", "a0\n"), ("b.txt", "b0\n")]);

        let executor = FakeExecutor::new();
        l3_assess(&executor);
        let plan = serde_json::json!({"nodes": [
            {"node_id":"work-1","kind":"work","assigned_agent_id":"builtin-codex","objective":"改 a 并保存返工记录","dependencies":[],
             "criterion_ids":["checks-pass"],"read_scopes":[],"write_scopes":["a.txt","round1-keep.txt"],"resource_locks":[]},
            {"node_id":"work-2","kind":"work","assigned_agent_id":"builtin-codex","objective":"改 b","dependencies":[],
             "criterion_ids":["checks-pass"],"read_scopes":[],"write_scopes":["b.txt"],"resource_locks":[]}
        ]});
        let mut plan_res = empty_result();
        plan_res.structured = Some(plan);
        executor.push(Some(NodeKind::Plan), Ok(plan_res));

        let work1_runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let integrate_packs = Arc::new(Mutex::new(Vec::<String>::new()));
        let w1_ref = work1_runs.clone();
        let int_ref = integrate_packs.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            let w1_ref = w1_ref.clone();
            let int_ref = int_ref.clone();
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work if ctx.node_id == "work-1" => {
                        let n = w1_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            std::fs::write(ctx.workspace.join("a.txt"), "a-round1\n").unwrap();
                            std::fs::write(ctx.workspace.join("round1-keep.txt"), "keep").unwrap();
                        } else {
                            assert_eq!(
                                std::fs::read_to_string(ctx.workspace.join("round1-keep.txt")).unwrap(),
                                "keep",
                                "返工必须保留上一轮 worktree 改动"
                            );
                            std::fs::write(ctx.workspace.join("a.txt"), "a-round2\n").unwrap();
                        }
                        Some(Ok(work_result("work-1 done", true)))
                    }
                    NodeKind::Work if ctx.node_id == "work-2" => {
                        std::fs::write(ctx.workspace.join("b.txt"), "b-done\n").unwrap();
                        Some(Ok(work_result("work-2 done", true)))
                    }
                    NodeKind::Integrate => {
                        int_ref.lock().unwrap().push(contract.context_pack);
                        Some(Ok(work_result("merged", true)))
                    }
                    _ => None,
                }
            })
        }));
        generative_review(&executor, vec!["rework", "pass"], false);

        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "codex");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "codex", "⌘", "codex", false),
        ];

        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "并行改造", "key-wt-merge"))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(std::fs::read_to_string(dir.0.join("a.txt")).unwrap().replace("\r\n", "\n"), "a-round2\n");
        assert_eq!(std::fs::read_to_string(dir.0.join("round1-keep.txt")).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(dir.0.join("b.txt")).unwrap().replace("\r\n", "\n"), "b-done\n");
        assert!(integrate_packs.lock().unwrap().last().unwrap().contains("workspace_diff"));
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "workspace.merged"));
    }

    fn l3_assess_for(executor: &FakeExecutor, agent_id: &str) {
        let mut value = assessment_json("coding", 2, "R1");
        value["suggested_difficulty"] = serde_json::json!("L3");
        value["parallelizable"] = serde_json::json!(true);
        value["recommended_agent_id"] = serde_json::json!(agent_id);
        let mut res = work_result("", false);
        res.structured = Some(value);
        executor.push(Some(NodeKind::Assess), Ok(res));
    }

    #[test]
    fn worktree_merge_conflict_blocks_without_deleting_worktrees() {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(&dir.0, &[("shared.txt", "orig\n")]);

        let executor = FakeExecutor::new();
        l3_assess_for(&executor, "builtin-codex");
        plan_two_nodes(&executor, false);
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        // 两个节点越界修改同一个文件 shared.txt，制造合并冲突
                        std::fs::write(ctx.workspace.join("shared.txt"), format!("{}-edit\n", ctx.node_id)).unwrap();
                        Some(Ok(work_result("done", true)))
                    }
                    NodeKind::Integrate => Some(Ok(work_result("merged", true))),
                    _ => None,
                }
            })
        }));
        generative_review(&executor, vec!["pass"], false);

        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "codex");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "codex", "⌘", "codex", false),
        ];

        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "冲突合并", "key-wt-conflict"))
            .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert!(snapshot.status_message.contains("合并受阻"));
        assert_eq!(snapshot.reason_code.as_deref(), Some("workspace_scope_violation"));
        assert_eq!(std::fs::read_to_string(dir.0.join("shared.txt")).unwrap().replace("\r\n", "\n"), "orig\n");
        let run_dir = artifacts.manifest_path_hint(&snapshot.task_id, &snapshot.run_id);
        assert!(workspace::worktree_path(&run_dir, "work-1").exists(), "冲突时必须保留隔离区");
        assert!(run_dir.join("patches").join("work-1.patch").is_file(), "冲突时必须保留补丁");
    }

    #[test]
    fn dsh_backend_uses_worktree_isolation_in_git_repo() {
        verify_dsh_workspace_policy(true, false);
    }

    #[test]
    fn disabled_auto_apply_keeps_verified_drafts_without_changing_the_base() {
        verify_dsh_workspace_policy(false, false);
    }

    #[test]
    fn review_bound_to_binary_patch_blocks_same_scope_content_drift() {
        verify_dsh_workspace_policy(true, true);
    }

    fn verify_dsh_workspace_policy(allow_apply: bool, drift: bool) {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(&dir.0, &[("a.txt", "base\n"), ("b.txt", "base\n")]);

        let executor = FakeExecutor::new();
        l3_assess_for(&executor, "builtin-dsh");
        plan_two_nodes(&executor, false);
        let workspaces = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let ws_ref = workspaces.clone();
        let files = dir.0.join("files");
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            let ws_ref = ws_ref.clone();
            let run_dir = files.join(&ctx.task_id).join(&ctx.run_id);
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        ws_ref.lock().unwrap().push(ctx.workspace.clone());
                        let file = if ctx.node_id == "work-1" { "a.txt" } else { "b.txt" };
                        std::fs::write(ctx.workspace.join(file), "dsh-updated\n").unwrap();
                        Some(Ok(work_result("ok", true)))
                    }
                    NodeKind::Integrate => Some(Ok(work_result("merged", true))),
                    NodeKind::Review => {
                        for node in ["work-1", "work-2"] {
                            let patch = std::fs::read(run_dir.join(format!("patches/v1-{node}.patch"))).unwrap();
                            let hash = super::super::artifacts::sha256_hex(&patch);
                            assert!(contract.context_pack.contains(&format!("{node} patch_sha256={hash}")));
                        }
                        if drift {
                            // 同一文件、同字节数、相同增删行数。仅内容变化也必须拦截。
                            let wt = workspace::worktree_path(&run_dir, "work-1");
                            std::fs::write(wt.join("a.txt"), "dsh-mutated\n").unwrap();
                        }
                        None
                    }
                    _ => None,
                }
            })
        }));
        generative_review(&executor, vec!["pass"], false);

        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "dsh");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-dsh", "dsh", "⌘", "dsh", false),
        ];

        d.policy_config.allow_workspace_apply = allow_apply;
        let snapshot = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s1", "dsh 并行", "key-dsh-wt"))
            .unwrap();
        if !allow_apply || drift {
            assert_eq!(snapshot.state, RunState::Blocked);
            let reason = if drift { "workspace_snapshot_changed" } else { "workspace_apply_disabled" };
            assert_eq!(snapshot.reason_code.as_deref(), Some(reason));
            assert_eq!(snapshot.reviews.len(), 1);
            for file in ["a.txt", "b.txt"] {
                assert_eq!(std::fs::read_to_string(dir.0.join(file)).unwrap().trim(), "base");
            }
            let events = store.events_after(&snapshot.run_id, 0).unwrap();
            let notice = events.iter().find(|e| e.kind == "workspace.drafts_retained").unwrap();
            assert_eq!(notice.payload["draft_paths"].as_array().unwrap().len(), 2);
            if drift {
                let folder = PathBuf::from(notice.payload["draft_paths"][0]["path"].as_str().unwrap());
                assert_eq!(std::fs::read_to_string(folder.join("a.txt")).unwrap().trim(), "dsh-mutated");
            }
            assert!(!events.iter().any(|e| e.kind == "workspace.merged"));
            return;
        }
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let used = workspaces.lock().unwrap();
        assert_eq!(used.len(), 2);
        assert!(used.iter().all(|p| p != &dir.0), "DSH 写节点必须进入隔离 worktree");
        assert_eq!(std::fs::read_to_string(dir.0.join("a.txt")).unwrap().replace("\r\n", "\n"), "dsh-updated\n");
        assert_eq!(std::fs::read_to_string(dir.0.join("b.txt")).unwrap().replace("\r\n", "\n"), "dsh-updated\n");
    }

    // ===== M0–M1：结构化错误补救 / 计划决策 / 审核修复 / 证据优先级 / 写入限制 / 预算 =====

    fn provider_error(
        kind: super::super::executor::TurnErrorKind,
        status: Option<u16>,
        retry_after: Option<u64>,
        message: &str,
    ) -> ExecError {
        let error = crate::agent_turn::TurnError::classified(message, "", kind, status, retry_after);
        ExecError::from_turn_error(&error)
    }

    fn calls_of_role(executor: &FakeExecutor, role: NodeKind) -> usize {
        executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| *r == role)
            .count()
    }

    /// 独立审核用：生成引用当前快照的 pass 报告；证据引用留空（用于验证程序证据优先级）。
    fn generative_review_pass_without_evidence_refs(
        executor: &FakeExecutor,
        counter: Arc<std::sync::atomic::AtomicU32>,
    ) {
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            if ctx.role != NodeKind::Review {
                return None;
            }
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let pack = &contract.context_pack;
            let set_id = extract_between(pack, "artifact_set_id=", "，");
            let hash = extract_between(pack, "content_hash=", "）");
            let required: Vec<&AcceptanceCriterion> =
                contract.criteria.iter().filter(|c| c.required).collect();
            let checks: Vec<serde_json::Value> = required
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "criterion_id": c.id, "status": "pass",
                        "evidence_refs": [], "explanation": "模型认为通过"
                    })
                })
                .collect();
            let mut res = empty_result();
            res.structured = Some(serde_json::json!({
                "schema_version": 1, "task_revision": 1,
                "artifact_set_id": set_id, "artifact_hash": hash,
                "verdict": "pass", "checks": checks, "issues": []
            }));
            Some(Ok(res))
        }));
    }

    #[test]
    fn assessment_permanent_error_switches_to_allowed_readonly_fallback_once() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        executor.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                super::super::executor::TurnErrorKind::Account,
                Some(402),
                None,
                "API 返回错误 402",
            )),
        );
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("writing", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Work), Ok(work_result("改写结果", false)));

        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        d.policy_config.allow_assessment_fallback = true;
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-claude", "Claude Code", "✳", "claude_code", false),
        ];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "改写这段话",
            "key-assess-fallback-ok",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        let fallback = events
            .iter()
            .find(|e| e.kind == "assessment.backend_fallback")
            .expect("应广播备用后端切换事件");
        assert_eq!(fallback.payload["to_backend"], "claude_code");
        assert_eq!(fallback.payload["status_code"], 402);
        let completed = events
            .iter()
            .find(|e| e.kind == "assessment.completed")
            .expect("评估完成事件");
        assert_eq!(completed.payload["backend"], "claude_code");
        assert_eq!(completed.payload["fallback_used"], true);
        // 每次调用都有独立 invocation id / 尝试号，错误元数据落库，注册项全部关闭。
        let assess_invocations: Vec<&serde_json::Value> = snapshot
            .invocations
            .iter()
            .filter(|v| v["role_kind"] == "assess")
            .collect();
        assert_eq!(assess_invocations.len(), 2);
        assert_ne!(assess_invocations[0]["invocation_id"], assess_invocations[1]["invocation_id"]);
        assert_eq!(assess_invocations[0]["backend"], "direct_api");
        assert_eq!(assess_invocations[0]["error_kind"], "account");
        assert_eq!(assess_invocations[0]["status_code"], 402);
        assert_eq!(assess_invocations[1]["backend"], "claude_code");
        assert_eq!(assess_invocations[1]["attempt"], 2);
        assert!(registry.open_invocations(&snapshot.run_id).is_empty());
    }

    #[test]
    fn assessment_permanent_error_without_fallback_blocks_and_never_replays_original_request() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        executor.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                super::super::executor::TurnErrorKind::Account,
                Some(402),
                None,
                "API 返回错误 402",
            )),
        );
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "分析一下这个方案",
            "key-assess-no-fallback",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("assessment_unavailable"));
        assert!(snapshot.status_message.contains("检查配置"), "应提示用户检查配置: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 1, "确定性错误不得原样重试");
        assert_eq!(snapshot.invocations.len(), 1);
        assert_eq!(snapshot.invocations[0]["error_kind"], "account");
        assert_eq!(snapshot.invocations[0]["status_code"], 402);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "assessment.failed"));
        assert!(!events.iter().any(|e| e.kind == "assessment.completed"));
    }

    #[test]
    fn assessment_rate_limited_gets_one_same_backend_retry_then_blocks() {
        // 第一次 429 → 同后端重试一次成功。
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        executor.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                super::super::executor::TurnErrorKind::RateLimited,
                Some(429),
                Some(0),
                "API 返回错误 429",
            )),
        );
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("writing", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Work), Ok(work_result("改写结果", false)));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "改写这段话",
            "key-assess-429-ok",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "assessment.retry"));
        assert!(events
            .iter()
            .find(|e| e.kind == "assessment.completed")
            .is_some_and(|e| e.payload["fallback_used"] == false));
        assert_eq!(snapshot.invocations[0]["error_kind"], "rate_limited");

        // 连续两次 429 → 只补救一次后受阻，不再叠加第三/第四次。
        let (_dir2, store2, artifacts2, registry2) = setup();
        let executor2 = FakeExecutor::new();
        for _ in 0..4 {
            executor2.push(
                Some(NodeKind::Assess),
                Err(provider_error(
                    super::super::executor::TurnErrorKind::RateLimited,
                    Some(429),
                    Some(0),
                    "API 返回错误 429",
                )),
            );
        }
        let snapshot2 = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor2, &store2, &registry2, &artifacts2, CancellationToken::new()),
            "s1",
            "改写这段话",
            "key-assess-429-fail",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot2.state, RunState::Blocked);
        assert_eq!(snapshot2.reason_code.as_deref(), Some("assessment_failed"));
        assert_eq!(calls_of_role(&executor2, NodeKind::Assess), 2, "暂时错误只用一次补救额度");
        assert!(registry2.open_invocations(&snapshot2.run_id).is_empty());
    }

    #[test]
    fn assessment_invalid_json_gets_one_repair_with_fresh_invocation_and_attempt() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        executor.push(Some(NodeKind::Assess), Ok(work_result("我觉得很简单 PASS", false)));
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("writing", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Work), Ok(work_result("改写结果", false)));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "改写这段话",
            "key-assess-repair",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 2);
        let assess_invocations: Vec<&serde_json::Value> = snapshot
            .invocations
            .iter()
            .filter(|v| v["role_kind"] == "assess")
            .collect();
        assert_eq!(assess_invocations.len(), 2);
        assert_ne!(assess_invocations[0]["invocation_id"], assess_invocations[1]["invocation_id"]);
        assert_eq!(assess_invocations[0]["attempt"], 1);
        assert_eq!(assess_invocations[1]["attempt"], 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events
            .iter()
            .find(|e| e.kind == "assessment.completed")
            .is_some_and(|e| e.payload["repaired"] == true));
        assert!(registry.open_invocations(&snapshot.run_id).is_empty());
    }

    fn bad_plan_result() -> InvocationResult {
        let bad = serde_json::json!({"nodes": [
            {"node_id":"work-1","kind":"work","objective":"子任务一","dependencies":[],
             "criterion_ids":["checks-pass"]},
            {"node_id":"work-2","kind":"work","objective":"子任务二","dependencies":["work-9"],
             "criterion_ids":["checks-pass"]}
        ]});
        let mut res = empty_result();
        res.structured = Some(bad);
        res
    }

    fn good_plan_result() -> InvocationResult {
        let good = serde_json::json!({"nodes": [
            {"node_id":"work-1","kind":"work","objective":"子任务一","dependencies":[],
             "criterion_ids":["checks-pass"]},
            {"node_id":"work-2","kind":"work","objective":"子任务二","dependencies":["work-1"],
             "criterion_ids":["checks-pass"]}
        ]});
        let mut res = empty_result();
        res.structured = Some(good);
        res
    }

    #[test]
    fn plan_invalid_is_repaired_once_and_accepted_without_starting_nodes_before_validation() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        executor.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        executor.push(Some(NodeKind::Plan), Ok(good_plan_result()));
        executor.push(Some(NodeKind::Work), Ok(work_result("part-1", true)));
        executor.push(Some(NodeKind::Work), Ok(work_result("part-2", true)));
        executor.push(Some(NodeKind::Integrate), Ok(work_result("merged", true)));
        generative_review(&executor, vec!["pass"], false);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "大任务",
            "key-plan-repair",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Plan), 2);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        let repair = events
            .iter()
            .find(|e| e.kind == "plan.repair_requested")
            .expect("结构错误应请求一次纠错");
        assert_eq!(repair.payload["reason_code"], "unknown_dependency");
        assert_eq!(repair.payload["invalid_fields"][0], "nodes[1].dependencies[0]");
        let completed = events
            .iter()
            .find(|e| e.kind == "plan.completed")
            .expect("plan.completed 事件");
        assert_eq!(completed.payload["decision"], "accepted");
        assert_eq!(completed.payload["planned"], true);
        assert_eq!(completed.payload["repair_attempts"], 1);
        assert_eq!(completed.payload["nodes"], serde_json::json!(["work-1", "work-2"]));
        assert_eq!(completed.payload["force_review"], true);
        assert!(completed.payload.get("work_nodes").is_none(), "原始模型输出不得广播");
        assert_eq!(snapshot.plan.as_ref().unwrap()["decision"], "accepted");
        let plan_invocations: Vec<&serde_json::Value> = snapshot
            .invocations
            .iter()
            .filter(|v| v["role_kind"] == "plan")
            .collect();
        assert_eq!(plan_invocations.len(), 2);
        assert_ne!(plan_invocations[0]["invocation_id"], plan_invocations[1]["invocation_id"]);
        // 校验通过前没有启动任何 work 节点：前两个 plan 调用之间 work 调用数为 0。
        let calls = executor.calls.lock().unwrap().clone();
        let plan_positions: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, (r, _))| *r == NodeKind::Plan)
            .map(|(i, _)| i)
            .collect();
        assert!(calls[..plan_positions[1]].iter().all(|(r, _)| *r != NodeKind::Work));
    }

    #[test]
    fn plan_invalid_after_repair_falls_back_single_and_keeps_forced_review() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        l3_assess(&executor);
        executor.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        executor.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", true)));
        generative_review(&executor, vec!["pass"], false);
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "大任务",
            "key-plan-fallback",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Plan), 2, "最多纠错一次");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        let completed = events
            .iter()
            .find(|e| e.kind == "plan.completed")
            .expect("plan.completed 事件");
        assert_eq!(completed.payload["decision"], "fallback_single");
        assert_eq!(completed.payload["planned"], false);
        assert_eq!(completed.payload["reason_code"], "unknown_dependency");
        assert_eq!(completed.payload["invalid_fields"][0], "nodes[1].dependencies[0]");
        assert_eq!(completed.payload["repair_attempts"], 1);
        assert_eq!(completed.payload["force_review"], true);
        assert_eq!(completed.payload["nodes"], serde_json::json!(["work-1"]));
        assert!(events.iter().any(|e| e.kind == "plan.fallback_single"));
        assert!(events.iter().any(|e| e.kind == "review.completed"), "回退后仍必须独立审核");
        assert_eq!(snapshot.reviews.len(), 1);
        assert_eq!(snapshot.nodes.iter().filter(|n| n["kind"] == "work").count(), 1);
        assert_eq!(snapshot.plan.as_ref().unwrap()["decision"], "fallback_single");
    }

    #[test]
    fn plan_invalid_without_capable_single_candidate_blocks_with_diagnosis() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut value = assessment_json("coding", 2, "R1");
        value["suggested_difficulty"] = serde_json::json!("L3");
        value["parallelizable"] = serde_json::json!(true);
        value["required_capabilities"] = serde_json::json!(["vision"]);
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(value);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        executor.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        d.routing.candidates = vec![CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true)];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "需要视觉核验的大任务",
            "key-plan-no-fallback",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("no_single_capable_candidate"));
        assert_eq!(calls_of_role(&executor, NodeKind::Plan), 2);
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 0, "无法回退时不得启动工作节点");
        let plan = snapshot.plan.as_ref().expect("保留计划诊断");
        assert_eq!(plan["decision"], "blocked");
        assert_eq!(plan["reason_code"], "no_single_capable_candidate");
        assert_eq!(plan["invalid_fields"][0], "nodes[1].dependencies[0]");
        assert!(snapshot.status_message.contains("无法安全回退"), "{}", snapshot.status_message);
    }

    #[test]
    fn review_missing_judgment_requires_fresh_review_without_rerunning_work_nodes() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", true)));
        let review_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = review_calls.clone();
        let bound = Arc::new(Mutex::new((String::new(), String::new())));
        let bound_c = bound.clone();
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            if ctx.role != NodeKind::Review {
                return None;
            }
            // 修复合同时不含“交付物快照”段，首次调用时先把绑定值记下供修复输出原样照抄。
            let pack = &contract.context_pack;
            let first_set = extract_between(pack, "artifact_set_id=", "，");
            let first_hash = extract_between(pack, "content_hash=", "）");
            if !first_set.is_empty() && !first_hash.is_empty() {
                *bound_c.lock().unwrap() = (first_set, first_hash);
            }
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut res = empty_result();
            if n == 0 {
                res.text = "审核结果：看起来没问题，直接通过".into();
                return Some(Ok(res));
            }
            let (set_id, hash) = bound_c.lock().unwrap().clone();
            res.structured = Some(serde_json::json!({
                "schema_version": 1, "task_revision": 1,
                "artifact_set_id": set_id, "artifact_hash": hash,
                "verdict": "pass",
                "checks": [{"criterion_id": "checks-pass", "status": "pass",
                            "evidence_refs": ["ev-cmd"], "explanation": "退出码 0"}],
                "issues": []
            }));
            Some(Ok(res))
        }));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "修个 bug",
            "key-review-repair",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 1, "审核格式错误不得重跑工作节点");
        assert_eq!(review_calls.load(std::sync::atomic::Ordering::SeqCst), 3, "首调缺少实质判断，修复不能替代独立重审");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "review.repair_requested"));
        assert!(events.iter().any(|e| e.kind == "review.completed"));
        let review_invocations: Vec<&serde_json::Value> = snapshot
            .invocations
            .iter()
            .filter(|v| v["role_kind"] == "review")
            .collect();
        assert_eq!(review_invocations.len(), 3);
        assert_eq!(events.iter().filter(|e| e.kind == "review.fresh_requested").count(), 1);
        assert_ne!(review_invocations[1]["invocation_id"], review_invocations[2]["invocation_id"]);
        assert_ne!(review_invocations[0]["invocation_id"], review_invocations[1]["invocation_id"]);
        assert_eq!(snapshot.reviews.len(), 1);
    }

    #[test]
    fn evidence_only_rechecks_keep_original_text_commands_and_review_binding() {
        for backend in ["fake", "direct_api", "claude_code"] {
            let (dir, store, artifacts, registry) = setup();
            let ex = FakeExecutor::new();
            let mut a = assessment_json("coding", 1, "R1");
            a["acceptance_criteria"] = serde_json::json!([{
                "id":"doc-source", "required":true, "verification":"source_check", "requirement":"核对接口文档"
            }]);
            ex.push_text(NodeKind::Assess, "", Some(a));
            ex.push(Some(NodeKind::Work), Ok(work_result("原始交付正文", true)));
            *ex.generative_async.lock().unwrap() = Some(Box::new(move |ctx, contract| Box::pin(async move {
                if ctx.role != NodeKind::Validate {
                    return None;
                }
                assert!(ctx.read_only && ctx.permission.is_empty());
                assert_eq!(ctx.backend, backend);
                assert_eq!(ctx.node_id, "work-1");
                assert_eq!(contract.criteria.len(), 1);
                assert_eq!(contract.criteria[0].id, "doc-source");
                assert!(contract.message().contains("原始交付正文"));
                Some(Ok(work_result("来源已补", false)))
            })));
            generative_review(&ex, vec!["pass"], false);
            let mut d = p3_deps(&ex, &store, &registry, &artifacts, &dir, backend);
            d.routing.permission = "full".into();
            let s = probe_run(&d);
            assert_eq!(s.state, RunState::Succeeded, "{}", s.status_message);
            assert_eq!(calls_of_role(&ex, NodeKind::Work), 1);
            assert_eq!(calls_of_role(&ex, NodeKind::Validate), 1);
            assert_eq!(calls_of_role(&ex, NodeKind::Review), 2);
            assert_eq!(s.artifacts.len(), 1);
            let item = &s.artifacts[0];
            assert_eq!(item["revision"], 1);
            assert_eq!(item["artifact_set_id"].as_str(), s.final_artifact_set_id.as_deref());
            assert_eq!(std::fs::read_to_string(item["items"][0]["uri"].as_str().unwrap()).unwrap(), "原始交付正文");
            let events = store.events_after(&s.run_id, 0).unwrap();
            let final_checks = events.iter().rev().find(|e| e.kind == "validation.completed").unwrap();
            let checks = final_checks.payload.as_array().unwrap();
            for evidence in ["ev-cmd", "ev-src"] {
                assert!(checks.iter().any(|check| check["evidence_refs"] == serde_json::json!([evidence])));
            }
            assert!(events.iter().all(|e| e.kind != "review.completed" || e.payload["artifact_revision"] == 1));
        }
    }

    #[test]
    fn evidence_only_rechecks_never_replay_workers_or_escalate_to_a_shell() {
        for backend in ["codex", "dsh", "claude_code", "direct_api"] {
            let (dir, store, artifacts, registry) = setup();
            let ex = FakeExecutor::new();
            coding_l2_assess(&ex);
            ex.push(Some(NodeKind::Work), Ok(work_result("待验证的成果", false)));
            generative_review_pass_without_evidence_refs(&ex, Arc::new(Default::default()));
            let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, backend);
            let s = probe_run(&d);
            assert_eq!(s.state, RunState::Blocked);
            assert_eq!(s.reason_code.as_deref(), Some("evidence_insufficient"));
            assert_eq!(calls_of_role(&ex, NodeKind::Work), 1);
            assert_eq!(calls_of_role(&ex, NodeKind::Validate), 0);
            assert_eq!(calls_of_role(&ex, NodeKind::Review), 1);
            assert_eq!(s.artifacts.len(), 1);
            assert_eq!(s.usage_stats["agent_invocations"], 3);
            assert!(registry.open_invocations(&s.run_id).is_empty());
        }
    }

    #[test]
    fn model_pass_cannot_override_missing_command_evidence_and_enters_evidence_round() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        executor.push(Some(NodeKind::Work), Ok(work_result("修复代码", false)));
        executor.push(Some(NodeKind::Validate), Ok(work_result("没有新证据", false)));
        let review_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        generative_review_pass_without_evidence_refs(&executor, review_calls.clone());
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "修复排序 bug",
            "key-evidence-priority",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("evidence_insufficient"));
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 1, "缺证据不能重做写动作");
        assert_eq!(calls_of_role(&executor, NodeKind::Validate), 1, "缺证据只补采一轮");
        assert_eq!(review_calls.load(std::sync::atomic::Ordering::SeqCst), 2, "重采后须重新审核");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "evidence.required"));
        assert!(!events.iter().any(|e| e.kind == "run.succeeded"));
        assert!(!snapshot.artifacts.is_empty(), "补采轮仍保留成果");
    }

    #[test]
    fn external_action_tasks_are_blocked_before_any_work_execution() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut value = assessment_json("computer_operation", 0, "R2");
        value["required_capabilities"] = serde_json::json!(["external_write"]);
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(value);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &deps(&executor, &store, &registry, &artifacts, CancellationToken::new()),
            "s1",
            "把这条消息发给张三",
            "key-external-gate",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("external_action_requires_review"));
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 0, "外部写操作不得进入执行");
        assert_eq!(calls_of_role(&executor, NodeKind::Review), 0);
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "action.gate_blocked"));
        assert!(snapshot.status_message.contains("尚未执行"));
    }

    #[test]
    fn direct_api_work_node_is_readonly_and_document_output_is_draft_only() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut value = assessment_json("document", 1, "R1");
        value["required_capabilities"] = serde_json::json!(["write_file"]);
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(value);
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(Some(NodeKind::Work), Ok(work_result("文档草稿正文", false)));
        let review_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::new(Mutex::new(Vec::<(NodeKind, bool)>::new()));
        let seen_c = seen.clone();
        let counter = review_calls.clone();
        *executor.generative.lock().unwrap() = Some(Box::new(move |ctx, contract| {
            if ctx.role == NodeKind::Work {
                seen_c.lock().unwrap().push((ctx.role, ctx.read_only));
                return None;
            }
            if ctx.role != NodeKind::Review {
                return None;
            }
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let pack = &contract.context_pack;
            let set_id = extract_between(pack, "artifact_set_id=", "，");
            let hash = extract_between(pack, "content_hash=", "）");
            let checks: Vec<serde_json::Value> = contract
                .criteria
                .iter()
                .filter(|c| c.required)
                .map(|c| serde_json::json!({"criterion_id": c.id, "status": "pass", "evidence_refs": [], "explanation": "ok"}))
                .collect();
            let mut res = empty_result();
            res.structured = Some(serde_json::json!({
                "schema_version": 1, "task_revision": 1,
                "artifact_set_id": set_id, "artifact_hash": hash,
                "verdict": "pass", "checks": checks, "issues": []
            }));
            Some(Ok(res))
        }));
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.review_backend = "direct_api".into();
        d.routing.candidates =
            vec![CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true)];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "生成一份报告文档",
            "key-direct-draft",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("draft_only_not_applied"));
        assert!(snapshot.status_message.contains("尚未应用"), "{}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 1);
        let seen = seen.lock().unwrap();
        let work_call = seen.iter().find(|(role, _)| *role == NodeKind::Work).expect("work 调用");
        assert!(work_call.1, "直连 API 工作节点不能带写权限运行，必须只读");
        // 同目录没有产生任何真实文件写入（FakeExecutor 不写盘；只验证未宣告成功）。
        assert!(!dir.0.join("文档草稿正文").exists());
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "workspace.draft_only"));
        assert!(snapshot.final_artifact_set_id.is_none(), "草稿不得标记为已交付");
    }

    #[test]
    fn non_git_cli_write_stays_in_draft_scratch_and_never_touches_base() {
        let (dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        let workspaces = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let ws_ref = workspaces.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            let ws_ref = ws_ref.clone();
            Box::pin(async move {
                if ctx.role != NodeKind::Work {
                    return None;
                }
                ws_ref.lock().unwrap().push(ctx.workspace.clone());
                std::fs::write(ctx.workspace.join("draft.txt"), "draft only\n").unwrap();
                Some(Ok(work_result("修复完成", true)))
            })
        }));
        generative_review(&executor, vec!["pass"], false);
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "claude_code");
        d.routing.review_backend = "claude_code".into();
        // 只留 CLI 候选，确保单节点实际由 claude_code 承载（否则主助理会接管 work 节点）。
        d.routing.candidates = vec![CandidateAgent::synthetic(
            "builtin-claude",
            "Claude Code",
            "✳",
            "claude_code",
            false,
        )];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "修复代码",
            "key-nongit-draft",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("draft_only_not_applied"));
        assert!(!dir.0.join("draft.txt").exists(), "非 Git 工作区不得被直接写入");
        let workspaces = workspaces.lock().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_ne!(workspaces[0], dir.0, "CLI 写节点必须进入独立草稿目录");
        let run_dir = artifacts.manifest_path_hint(&snapshot.task_id, &snapshot.run_id);
        let scratch_file = run_dir.join("scratch").join("work-1").join("draft.txt");
        assert!(scratch_file.is_file(), "候选草稿必须保留以便查看");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "workspace.isolation_failed"));
        assert!(events.iter().any(|e| e.kind == "workspace.draft_only"));
    }

    #[test]
    fn started_tool_keeps_evidence_of_timeout_and_prevents_replay() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        ex.push_text(NodeKind::Assess, "", Some(assessment_json("writing", 0, "R0")));
        *ex.generative.lock().unwrap() = Some(Box::new(|ctx, _| {
            if ctx.role != NodeKind::Work {
                return None;
            }
            let entry = ctx.entry.as_ref().unwrap();
            entry.mark_tool_started("running");
            entry.mark_tool_started("running");
            Some(Err(ExecError::timeout("工具尚未返回").with_retry_after_ms(Some(0))))
        }));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        assert_eq!(calls_of_role(&ex, NodeKind::Work), 1);
        let inv = s.invocations.iter().find(|x| x["role_kind"] == "work").unwrap();
        assert_eq!(inv["error_kind"], "timeout");
        assert_eq!(inv["tool_execution_started"], true);
        assert_eq!(s.usage_stats["tool_calls"], 1);
        assert_eq!(s.usage_stats["agent_invocations"], 2);
        assert!(registry.open_invocations(&s.run_id).is_empty());
    }

    #[test]
    fn successful_tool_call_sets_started_and_closed_flags() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        ex.push_text(NodeKind::Assess, "", Some(assessment_json("writing", 0, "R0")));
        let mut task = work_result("完成草案", false);
        task.usage.tool_calls = 1;
        ex.push(Some(NodeKind::Work), Ok(task));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        assert_eq!(s.state, RunState::Succeeded);
        let inv = s.invocations.iter().find(|x| x["role_kind"] == "work").unwrap();
        assert_eq!(inv["tool_execution_started"], true);
        assert!(inv["finished_at_ms"].is_number());
        assert!(registry.get(inv["invocation_id"].as_str().unwrap()).is_none());
    }

    #[test]
    fn parallel_failure_cancels_sibling_in_backoff_before_retry() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        plan_two_nodes(&ex, false);
        *ex.generative_async.lock().unwrap() = Some(Box::new(|ctx, _| Box::pin(async move {
            if ctx.role != NodeKind::Work {
                return None;
            }
            if ctx.node_id == "work-1" {
                return Some(Err(ExecError::transient("等待重试").with_retry_after_ms(Some(30_000))));
            }
            tokio::task::yield_now().await;
            Some(Err(ExecError::failed("终止本批")))
        })));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = tokio::runtime::Runtime::new().unwrap().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                run_task(&d, "s", "test", "parallel-retry-cancel"),
            ).await.unwrap().unwrap()
        });
        assert_eq!(s.state, RunState::Failed);
        assert_eq!(calls_of_role(&ex, NodeKind::Work), 2);
        assert_eq!(s.usage_stats["agent_invocations"], s.invocations.len());
        assert!(s.invocations.iter().all(|inv| inv["finished_at_ms"].is_number()));
        assert!(registry.open_invocations(&s.run_id).is_empty());
    }

    #[test]
    fn budget_shortfall_is_detected_before_batch_and_retry_cannot_overdraw() {
        assert!(batch_budget_check(5, 2, 1, 1).is_ok());
        assert_eq!(batch_budget_check(3, 2, 1, 1), Err((4, 3)));
        assert_eq!(batch_budget_check(1, 1, 0, 1), Err((2, 1)));

        // L0 预算 4：评估用满 3 次补救额度（402→备用、非法 JSON→格式修复），仅剩 1 次；
        // 工作调用遇 429 时不得再重试（否则 5 次超发），应受阻并保留状态。
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        executor.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                super::super::executor::TurnErrorKind::Account,
                Some(402),
                None,
                "API 返回错误 402",
            )),
        );
        executor.push(Some(NodeKind::Assess), Ok(work_result("不是 JSON", false)));
        let mut assess_res = work_result("", false);
        assess_res.structured = Some(assessment_json("writing", 0, "R0"));
        executor.push(Some(NodeKind::Assess), Ok(assess_res));
        executor.push(
            Some(NodeKind::Work),
            Err(provider_error(
                super::super::executor::TurnErrorKind::RateLimited,
                Some(429),
                Some(0),
                "API 返回错误 429",
            )),
        );
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.policy_config.allow_assessment_fallback = true;
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            CandidateAgent::synthetic("builtin-claude", "Claude Code", "✳", "claude_code", false),
        ];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "改写这段话",
            "key-budget-exhausted",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("budget_exhausted"));
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 3);
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 1, "剩余额度为 0 时不得再重试工作调用");
        assert_eq!(snapshot.invocations.len(), 4);
        assert_eq!(snapshot.remaining_invocations, Some(0));
        assert!(registry.open_invocations(&snapshot.run_id).is_empty());
    }

    #[test]
    fn mentioned_agent_offline_blocks_with_reason_and_alternatives() {
        let (_dir, store, artifacts, registry) = setup();
        let executor = FakeExecutor::new();
        let mut offline = CandidateAgent::synthetic("builtin-dsh", "dsh", "⌘", "dsh", false);
        offline.available = false;
        offline.unavailable_reason = "本机未检测到 DeepSeek Harness CLI".into();
        let mut d = deps(&executor, &store, &registry, &artifacts, CancellationToken::new());
        d.routing.backend = "direct_api".into();
        d.routing.review_backend = "direct_api".into();
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "主助理", "🐾", "direct_api", true),
            offline,
        ];
        d.routing.mentioned_agent_ids = vec!["builtin-dsh".into()];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "@dsh 分析这个方案",
            "key-mention-offline",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Blocked);
        assert_eq!(snapshot.reason_code.as_deref(), Some("mentioned_agent_unavailable"));
        assert!(snapshot.status_message.contains("不可用"), "{}", snapshot.status_message);
        assert!(snapshot.status_message.contains("主助理"), "应给出可选替代：{}", snapshot.status_message);
        assert_eq!(calls_of_role(&executor, NodeKind::Assess), 0, "离线指定角色不得静默改派");
        assert_eq!(calls_of_role(&executor, NodeKind::Work), 0);
    }

    #[test]
    fn cli_worktree_without_actual_changes_can_succeed_as_readonly_analysis() {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(&dir.0, &[("a.txt", "base\n")]);
        let executor = FakeExecutor::new();
        coding_l2_assess(&executor);
        let used = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let used_ref = used.clone();
        *executor.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _contract| {
            let used_ref = used_ref.clone();
            Box::pin(async move {
                if ctx.role != NodeKind::Work {
                    return None;
                }
                used_ref.lock().unwrap().push(ctx.workspace.clone());
                // 仅在隔离 worktree 内阅读与分析，不产生任何文件改动。
                Some(Ok(work_result("分析完成，未改动文件", true)))
            })
        }));
        generative_review(&executor, vec!["pass"], false);
        let mut d = p3_deps(&executor, &store, &registry, &artifacts, &dir, "claude_code");
        d.routing.review_backend = "claude_code".into();
        d.routing.candidates = vec![CandidateAgent::synthetic(
            "builtin-claude",
            "Claude Code",
            "✳",
            "claude_code",
            false,
        )];
        let snapshot = futures_util::FutureExt::now_or_never(run_task(
            &d,
            "s1",
            "分析代码",
            "key-wt-nochange",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.state, RunState::Succeeded, "status: {}", snapshot.status_message);
        let workspaces = used.lock().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_ne!(workspaces[0], dir.0, "空写范围的 CLI 节点仍只能在隔离 worktree 内运行");
        assert_eq!(std::fs::read_to_string(dir.0.join("a.txt")).unwrap().replace("\r\n", "\n"), "base\n");
        let events = store.events_after(&snapshot.run_id, 0).unwrap();
        assert!(events.iter().any(|e| e.kind == "workspace.draft_only"));
    }

    // M0–M1 verification fixtures. All model and process responses are synthetic.
    use super::super::executor::TurnErrorKind as ProbeKind;
    fn probe_run(d: &Deps<'_>) -> super::super::persistence::RunSnapshot {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(d, "test-session", "verify fixture", "verify-id"))
            .unwrap()
    }
    #[test]
    fn probe_repair_cannot_flip_rework_to_pass() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        coding_l2_assess(&ex);
        ex.push(Some(NodeKind::Work), Ok(work_result("content", true)));
        let key = Arc::new(Mutex::new(None));
        *ex.generative.lock().unwrap() = Some(Box::new(move |ctx, c| {
            if ctx.role != NodeKind::Review {
                return None;
            }
            let mut r = empty_result();
            let mut k = key.lock().unwrap();
            let first = k.is_none();
            let (id, hash) = k
                .get_or_insert_with(|| {
                    (
                        extract_between(&c.context_pack, "artifact_set_id=", "，"),
                        extract_between(&c.context_pack, "content_hash=", "）"),
                    )
                })
                .clone();
            let mut report = serde_json::json!({"schema_version":1,"task_revision":1,"artifact_set_id":id,"artifact_hash":hash,"verdict":"pass","checks":[{"criterion_id":"checks-pass","status":"pass","evidence_refs":["ev-cmd"],"explanation":"ok"}],"issues":[]});
            if first {
                report["verdict"] = serde_json::json!("rework");
                report["checks"][0]["status"] = serde_json::json!("fail");
                report["checks"][0]["explanation"] = serde_json::json!("missing tests");
                report["issues"] = serde_json::json!([{"id":"bug1","severity":"major","criterion_id":"checks-pass","artifact_ref":"reply","responsible_node_id":"work-1","description":"missing tests","required_fix":"add tests","verification":"run tests"}]);
                report.as_object_mut().unwrap().remove("schema_version");
            }
            r.structured = Some(report);
            Some(Ok(r))
        }));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        let fresh = store
            .events_after(&s.run_id, 0)
            .unwrap()
            .iter()
            .any(|e| e.kind == "review.fresh_requested");
        println!(
            "review {:?}, review_calls={} fresh={} status={}",
            s.state,
            calls_of_role(&ex, NodeKind::Review),
            fresh,
            s.status_message
        );
        assert!(s.state != RunState::Succeeded || fresh);
    }
    #[test]
    fn probe_fallback_binds_the_qualified_agent() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        let mut a = assessment_json("coding", 2, "R0");
        a["suggested_difficulty"] = serde_json::json!("L3");
        a["parallelizable"] = serde_json::json!(true);
        a["recommended_agent_id"] = serde_json::json!("main");
        a["required_capabilities"] = serde_json::json!(["vision"]);
        ex.push_text(NodeKind::Assess, "", Some(a));
        for _ in 0..2 {
            ex.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        }
        ex.push(Some(NodeKind::Work), Ok(work_result("fixture", true)));
        generative_review(&ex, vec!["pass"], false);
        let mut d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "main", "", "direct_api", true),
            CandidateAgent::synthetic("vision-role", "vision", "", "direct_api", false),
        ];
        assert!(!planner::candidate_covers_capability(
            &d.routing.candidates[0],
            "vision"
        ));
        assert!(planner::candidate_covers_capability(
            &d.routing.candidates[1],
            "vision"
        ));
        let s = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s", "需要视觉核验的大任务", "vision"))
            .unwrap();
        let w = s.nodes.iter().find(|n| n["node_id"] == "work-1").unwrap();
        println!(
            "assignment {:?}, decision={}, worker={}",
            s.state,
            s.plan.as_ref().unwrap()["decision"],
            w["assigned_agent_id"]
        );
        assert_eq!(w["assigned_agent_id"], "vision-role");
    }
    #[test]
    fn late_timeout_on_cancelled_sibling_is_never_retried() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        plan_two_nodes(&ex, false);
        *ex.generative_async.lock().unwrap() = Some(Box::new(|ctx, _| Box::pin(async move {
            if ctx.role != NodeKind::Work {
                return None;
            }
            if ctx.node_id == "work-1" {
                tokio::task::yield_now().await;
                return Some(Err(ExecError::failed("终止本批")));
            }
            if ctx.attempt == 1 {
                ctx.cancel.cancelled().await;
            }
            let mut error = ExecError::timeout("迟到的超时").with_retry_after_ms(Some(0));
            error.model_requests = Some(1);
            Some(Err(error))
        })));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        assert_eq!(s.state, RunState::Failed);
        assert_eq!(calls_of_role(&ex, NodeKind::Work), 2);
        let late = s.invocations.iter().find(|inv| inv["node_id"] == "work-2").unwrap();
        assert_eq!(late["error_kind"], "aborted");
        assert_eq!(late["model_requests"], 1);
        assert!(registry.open_invocations(&s.run_id).is_empty());
    }

    #[test]
    fn shared_command_only_retries_the_missing_or_failed_owner() {
        for missing in [true, false] {
            let (dir, store, artifacts, registry) = setup();
            let ex = FakeExecutor::new();
            l3_assess(&ex);
            plan_two_nodes(&ex, false);
            *ex.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _| Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        let mut result = work_result("工作成果", true);
                        if ctx.node_id == "work-2" && ctx.attempt == 1 {
                            if missing {
                                result.evidence[0].source_invocation_id = "earlier-call".into();
                            } else {
                                result.evidence[0].exit_code = Some(1);
                            }
                        }
                        Some(Ok(result))
                    }
                    NodeKind::Validate => {
                        assert!(missing && ctx.read_only && ctx.node_id == "work-2");
                        let mut result = work_result("补采命令记录", true);
                        result.evidence[0].evidence_id = "ev-recheck".into();
                        Some(Ok(result))
                    }
                    NodeKind::Integrate => Some(Ok(work_result("合并结果", false))),
                    _ => None,
                }
            })));
            generative_review(&ex, vec!["pass"], false);
            let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
            let s = probe_run(&d);
            assert_eq!(s.state, RunState::Succeeded, "{}", s.status_message);
            assert_eq!(s.invocations.iter().filter(|inv| inv["node_id"] == "work-1").count(), 1);
            assert_eq!(s.invocations.iter().filter(|inv| inv["node_id"] == "work-2").count(), 2);
            assert_eq!(calls_of_role(&ex, NodeKind::Integrate), if missing { 1 } else { 2 });
            assert_eq!(calls_of_role(&ex, NodeKind::Validate), usize::from(missing));
            assert_eq!(calls_of_role(&ex, NodeKind::Review), 2);
            let events = store.events_after(&s.run_id, 0).unwrap();
            assert_eq!(events.iter().any(|e| e.kind == "evidence.required"), missing);
        }
    }

    #[test]
    fn probe_parallel_error_closes_other_call() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        plan_two_nodes(&ex, false);
        *ex.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _| {
            Box::pin(async move {
                if ctx.role != NodeKind::Work {
                    return None;
                }
                if ctx.node_id == "work-1" {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    return Some(Err(ExecError::failed("fixture failed")));
                }
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                Some(Ok(work_result("ok", true)))
            })
        }));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        let active = registry.open_invocations(&s.run_id);
        println!(
            "parallel {:?}, active={} work={} usage={} invocations={}",
            s.state,
            active.len(),
            calls_of_role(&ex, NodeKind::Work),
            s.usage_stats,
            s.invocations.len()
        );
        assert_eq!(calls_of_role(&ex, NodeKind::Work), 2);
        assert!(active.is_empty());
        assert_eq!(s.state, RunState::Failed);
        assert_eq!(s.usage_stats["agent_invocations"], s.invocations.len());
        assert!(s.invocations.iter().all(|inv| inv["finished_at_ms"].is_number()));
        assert!(s.invocations.iter().any(|inv| inv["error_kind"] == "aborted"));
    }
    #[test]
    fn probe_budget_reserves_pending_work() {
        let (dir, store, artifacts, registry) = setup();
        let (task, run, _) = store.create_run("s", "fixture", "probe-budget").unwrap();
        // Also covered by probe_natural_budget_from_zero without a preloaded counter.
        store.add_usage_stats(&run, 26, 0).unwrap();
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        ex.push(Some(NodeKind::Plan), Ok(good_plan_result()));
        ex.push(
            Some(NodeKind::Work),
            Err(provider_error(
                ProbeKind::RateLimited,
                Some(429),
                Some(0),
                "slow",
            )),
        );
        for _ in 0..2 {
            ex.push(Some(NodeKind::Work), Ok(work_result("fixture", true)));
        }
        ex.push(Some(NodeKind::Integrate), Ok(work_result("merge", false)));
        generative_review(&ex, vec!["pass"], false);
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_created_task(&d, "s", &task, &run, "fixture"))
            .unwrap();
        println!(
            "budget {:?}, usage={} invocations={}",
            s.state,
            s.usage_stats,
            s.invocations.len()
        );
        assert!(s.usage_stats["agent_invocations"].as_u64().unwrap() <= 32);
        assert_eq!(s.state, RunState::Blocked);
        assert_eq!(s.reason_code.as_deref(), Some("budget_exhausted"));
        assert_eq!(calls_of_role(&ex, NodeKind::Work), 1, "后续工作、集成与审核预留不能用于重试");
    }
    #[test]
    fn probe_registry_closed_pid_not_returned() {
        let reg = InvocationRegistry::new();
        let e = reg.register("old", "s", "r", "n");
        e.add_pid(12345);
        reg.finish("old");
        let p = reg.cancel_run("r");
        println!(
            "closed returned {:?} retained={}",
            p,
            reg.get("old").is_some()
        );
        assert!(p.is_empty());
    }
    #[test]
    fn probe_user_criterion_wait() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        let mut a = assessment_json("coding", 1, "R1");
        a["acceptance_criteria"] = serde_json::json!([{"id":"approval","required":true,"verification":"user","requirement":"confirm"}]);
        ex.push_text(NodeKind::Assess, "", Some(a));
        ex.push(Some(NodeKind::Work), Ok(work_result("fixture", true)));
        generative_review(&ex, vec!["pass"], false);
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let result = tokio::runtime::Runtime::new().unwrap().block_on(run_task(
            &d,
            "s",
            "fixture",
            "probe-wait",
        ));
        let snap = result.unwrap();
        assert_eq!(snap.state, RunState::WaitingInput, "{}", snap.status_message);
        assert!(snap.final_artifact_set_id.is_none());
        let evt = store.latest_event(&snap.run_id).unwrap().unwrap();
        assert_eq!(evt.payload["requirements"], serde_json::json!(["confirm"]));
        let item = &snap.artifacts[0];
        let set = item["artifact_set_id"].as_str().unwrap();
        let hash = item["content_hash"].as_str().unwrap();
        let rev = snap.state_revision;
        let confirm = |revision, id: &str, version, digest: &str| {
            store.confirm_text(&artifacts, &snap.run_id, revision, id, version, digest)
        };
        assert!(confirm(rev - 1, set, 1, hash).is_err());
        assert!(confirm(rev, "wrong", 1, hash).is_err());
        assert!(confirm(rev, set, 2, hash).is_err());
        assert!(confirm(rev, set, 1, "wrong").is_err());
        let path = item["items"][0]["uri"].as_str().unwrap();
        std::fs::write(path, "changed").unwrap();
        assert!(confirm(rev, set, 1, hash).is_err());
        std::fs::write(path, "fixture").unwrap();
        let sql = super::super::persistence::open(store.path()).unwrap();
        let original: String = sql.query_row("SELECT report_json FROM orchestration_reviews", [], |r| r.get(0)).unwrap();
        sql.execute("UPDATE orchestration_reviews SET report_json = '{}'", []).unwrap();
        assert!(confirm(rev, set, 1, hash).is_err());
        sql.execute("UPDATE orchestration_reviews SET report_json = ?1", [&original]).unwrap();
        assert_eq!(store.run_state(&snap.run_id).unwrap(), Some((RunState::WaitingInput, rev)));
        assert_eq!(store.mark_interrupted_on_startup().unwrap(), 0);
        let barrier = std::sync::Barrier::new(2);
        let wins = std::thread::scope(|scope| {
            let callers = [0, 1].map(|_| scope.spawn(|| {
                barrier.wait();
                confirm(rev, set, 1, hash)
            }));
            callers.into_iter().filter_map(|call| call.join().unwrap().ok()).collect::<Vec<_>>()
        });
        assert_eq!(wins, ["fixture"]);
        assert!(confirm(rev, set, 1, hash).is_err());
        let done = store.snapshot(&snap.run_id).unwrap().unwrap();
        assert_eq!(done.state, RunState::Succeeded);
        assert_eq!(done.state_revision, rev + 1);
        assert_eq!(done.final_artifact_set_id.as_deref(), Some(set));
        assert_eq!(done.usage_stats, snap.usage_stats);
        let events = store.events_after(&snap.run_id, evt.seq).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "run.succeeded");
        assert_eq!(events[0].payload["confirmed_criteria"], serde_json::json!(["approval"]));
    }

    #[test]
    fn changed_task_invalidates_text_confirmation_even_before_cancellation() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        let mut a = assessment_json("writing", 0, "R0");
        a["acceptance_criteria"] = serde_json::json!([{"id":"tone","required":true,"verification":"user","requirement":"核对语气"}]);
        ex.push_text(NodeKind::Assess, "", Some(a));
        ex.push(Some(NodeKind::Work), Ok(work_result("请核对原文", false)));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let snap = probe_run(&d);
        assert_eq!(snap.state, RunState::WaitingInput, "{}", snap.status_message);
        store.amend_task(&snap.task_id, 1, "修改要求").unwrap();
        let item = &snap.artifacts[0];
        assert!(store.confirm_text(&artifacts, &snap.run_id, snap.state_revision,
            item["artifact_set_id"].as_str().unwrap(), 1, item["content_hash"].as_str().unwrap()).is_err());
        assert!(store.snapshot(&snap.run_id).unwrap().unwrap().final_artifact_set_id.is_none());
    }

    #[test]
    fn probe_natural_budget_from_zero() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        let nodes=(1..=4).map(|i|serde_json::json!({"node_id":format!("work-{i}"),"kind":"work","objective":format!("work {i}"),"dependencies":[],"criterion_ids":["checks-pass"],"write_scopes":[format!("part-{i}")]})).collect::<Vec<_>>();
        ex.push_text(NodeKind::Plan, "", Some(serde_json::json!({"nodes":nodes})));
        *ex.generative.lock().unwrap() = Some(Box::new(move |ctx, c| {
            let mut r = empty_result();
            let limited = || {
                Err(provider_error(
                    ProbeKind::RateLimited,
                    Some(429),
                    Some(0),
                    "retry fixture",
                ))
            };
            match ctx.role {
                NodeKind::Work
                    if ctx.attempt % 2 == 1 && !(ctx.attempt == 5 && ctx.node_id == "work-4") =>
                {
                    Some(limited())
                }
                NodeKind::Work => Some(Ok(work_result(
                    &format!("{} change {}", ctx.node_id, ctx.attempt),
                    true,
                ))),
                NodeKind::Integrate if ctx.attempt == 1 || ctx.attempt == 3 => Some(limited()),
                NodeKind::Integrate => Some(Ok(work_result(&format!("merged {}", ctx.attempt), false))),
                NodeKind::Review => {
                    let before = ctx.attempt < 3;
                    let issues = if before {
                        (1..=4).map(|i|serde_json::json!({"id":format!("{}-{}",ctx.attempt,i),"severity":"major","criterion_id":"checks-pass","artifact_ref":"reply","responsible_node_id":format!("work-{i}"),"description":format!("fix {i} round {}",ctx.attempt),"required_fix":"test","verification":"run tests"})).collect::<Vec<_>>()
                    } else {
                        vec![]
                    };
                    r.structured = Some(
                        serde_json::json!({"schema_version":1,"task_revision":1,"artifact_set_id":extract_between(&c.context_pack,"artifact_set_id=","，"),"artifact_hash":extract_between(&c.context_pack,"content_hash=","）"),"verdict":if before {"rework"}else{"pass"},"checks":[{"criterion_id":"checks-pass","status":if before{"fail"}else{"pass"},"evidence_refs":[],"explanation":"result"}],"issues":issues}),
                    );
                    Some(Ok(r))
                }
                _ => None,
            }
        }));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        println!(
            "natural budget {:?}, usage={} invocations={} work={} integrate={} review={} msg={}",
            s.state,
            s.usage_stats,
            s.invocations.len(),
            calls_of_role(&ex, NodeKind::Work),
            calls_of_role(&ex, NodeKind::Integrate),
            calls_of_role(&ex, NodeKind::Review),
            s.status_message
        );
        assert!(s.invocations.len() <= 32);
        assert_eq!(s.state, RunState::Blocked);
        assert_eq!(s.reason_code.as_deref(), Some("budget_exhausted"));
        assert_eq!(s.usage_stats["agent_invocations"], s.invocations.len());
        assert_eq!(calls_of_role(&ex, NodeKind::Review), 2);
    }
    #[test]
    fn probe_source_without_source() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        ex.push_text(
            NodeKind::Assess,
            "",
            Some(assessment_json("research", 0, "R0")),
        );
        let mut r = work_result("来源待补充", false);
        r.evidence[0].summary = "list_scheduled_tasks {}".into();
        r.evidence[0].log_ref = "no scheduled tasks".into();
        r.usage.tool_calls = 1;
        ex.push(Some(NodeKind::Work), Ok(r.clone()));
        ex.push(Some(NodeKind::Validate), Ok(r));
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "direct_api");
        let s = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(
                &d,
                "s",
                "调研三种框架并附上资料来源",
                "source-check",
            ))
            .unwrap();
        let inv = s
            .invocations
            .iter()
            .find(|v| v["role_kind"] == "work")
            .unwrap();
        println!(
            "research {:?}, usage={} tool_started={}",
            s.state, s.usage_stats, inv["tool_execution_started"]
        );
        assert_eq!(s.state, RunState::Blocked);
        assert_eq!(s.reason_code.as_deref(), Some("evidence_insufficient"));
    }
    #[test]
    fn probe_sanitization_before_persisting() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        ex.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                ProbeKind::Auth,
                Some(401),
                None,
                "invalid api_key=TEST_MARKER_FAKE_ONLY",
            )),
        );
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "direct_api");
        let s = probe_run(&d);
        let msg = s.status_message.contains("TEST_MARKER_FAKE_ONLY");
        let inv = serde_json::to_string(&s.invocations)
            .unwrap()
            .contains("TEST_MARKER_FAKE_ONLY");
        let events = store
            .events_after(&s.run_id, 0)
            .unwrap()
            .iter()
            .any(|e| e.payload.to_string().contains("TEST_MARKER_FAKE_ONLY"));
        println!("plain_marker_in: status={msg},invocations={inv},events={events}");
        assert!(!msg && !inv && !events);
    }
    #[test]
    fn probe_integration_readonly_and_worktree_scope() {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(
            &dir.0,
            &[
                ("a.txt", "old\n"),
                ("b.txt", "old\n"),
                ("third.txt", "old\n"),
            ],
        );
        let ex = FakeExecutor::new();
        l3_assess(&ex);
        let nodes=(1..=2).map(|i|serde_json::json!({"node_id":format!("work-{i}"),"kind":"work","assigned_agent_id":"builtin-codex","objective":format!("work {i}"),"dependencies":[],"criterion_ids":["checks-pass"],"write_scopes":[if i==1 {"a.txt"}else{"b.txt"}]})).collect::<Vec<_>>();
        ex.push_text(NodeKind::Plan, "", Some(serde_json::json!({"nodes":nodes})));
        let flag = Arc::new(Mutex::new(None));
        let f = flag.clone();
        *ex.generative_async.lock().unwrap() = Some(Box::new(move |ctx, _| {
            let f = f.clone();
            Box::pin(async move {
                match ctx.role {
                    NodeKind::Work => {
                        if ctx.node_id == "work-1" {
                            std::fs::write(ctx.workspace.join("third.txt"), "extra\n").unwrap();
                            std::fs::write(ctx.workspace.join("extra.txt"), "extra\n").unwrap();
                        }
                        Some(Ok(work_result("changes", true)))
                    }
                    NodeKind::Integrate => {
                        *f.lock().unwrap() = Some((ctx.backend.clone(), ctx.read_only));
                        Some(Ok(work_result("merged", false)))
                    }
                    _ => None,
                }
            })
        }));
        generative_review(&ex, vec!["pass"], false);
        let mut d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "direct_api");
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "Main", "", "direct_api", true),
            CandidateAgent::synthetic("builtin-codex", "Code", "", "codex", false),
        ];
        let s = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_task(&d, "s", "只允许修改 a.txt 和 b.txt", "scopes"))
            .unwrap();
        let new = dir.0.join("extra.txt").exists();
        let tracked = std::fs::read_to_string(dir.0.join("third.txt"))
            .unwrap()
            .trim()
            .to_string();
        println!(
            "scope {:?} integration={:?} extra_exists={} third={} message={}",
            s.state,
            flag.lock().unwrap().clone(),
            new,
            tracked,
            s.status_message
        );
        assert!(!new && tracked == "old");
        assert_eq!(s.state, RunState::Blocked);
        assert_eq!(s.reason_code.as_deref(), Some("workspace_scope_violation"));
        assert_eq!(flag.lock().unwrap().as_ref(), Some(&("direct_api".to_string(), true)));
    }
    #[test]
    fn probe_git_draft_retained_after_unavailable_reviewer() {
        let (dir, store, artifacts, registry) = setup();
        init_git_repo(&dir.0, &[("fixture.txt", "old\n")]);
        let ex = FakeExecutor::new();
        coding_l2_assess(&ex);
        let path = Arc::new(Mutex::new(PathBuf::new()));
        let tmp = path.clone();
        *ex.generative.lock().unwrap() = Some(Box::new(move |ctx, _| {
            if ctx.role == NodeKind::Work {
                let p = ctx.workspace.join("draft.txt");
                std::fs::write(&p, "pending review").unwrap();
                *tmp.lock().unwrap() = p;
                return Some(Ok(work_result("draft", true)));
            }
            None
        }));
        ex.push(
            Some(NodeKind::Review),
            Err(provider_error(
                ProbeKind::Account,
                Some(402),
                None,
                "no review",
            )),
        );
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "codex");
        let s = probe_run(&d);
        let retained = path.lock().unwrap().exists();
        println!(
            "draft {:?} reason={:?}, retained={}, original_modified={}",
            s.state,
            s.reason_code,
            retained,
            dir.0.join("draft.txt").exists()
        );
        assert!(retained);
        assert_eq!(s.state, RunState::Blocked);
        assert_eq!(s.reason_code.as_deref(), Some("review_unavailable"));
        assert!(!dir.0.join("draft.txt").exists());
        let events = store.events_after(&s.run_id, 0).unwrap();
        let notice = events.iter().find(|e| e.kind == "workspace.drafts_retained").unwrap();
        let folder = notice.payload["draft_paths"][0]["path"].as_str().unwrap();
        let content = std::fs::read_to_string(PathBuf::from(folder).join("draft.txt")).unwrap();
        assert_eq!(content, "pending review");
    }

    #[test]
    fn probe_no_channel_switch_after_tool_started() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        let err = provider_error(ProbeKind::Account, Some(402), None, "account fixture")
            .with_tool_execution_started(true);
        assert!(!err.allows_fallback());
        ex.push(Some(NodeKind::Assess), Err(err));
        ex.push_text(
            NodeKind::Assess,
            "",
            Some(assessment_json("writing", 0, "R0")),
        );
        ex.push(Some(NodeKind::Work), Ok(work_result("fixture", false)));
        let mut d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "direct_api");
        d.policy_config.allow_assessment_fallback = true;
        d.routing.candidates = vec![
            CandidateAgent::synthetic("main", "Main", "", "direct_api", true),
            CandidateAgent::synthetic("builtin-claude", "Claude", "", "claude_code", false),
        ];
        let s = probe_run(&d);
        let backends: Vec<_> = s
            .invocations
            .iter()
            .filter(|v| v["role_kind"] == "assess")
            .map(|v| v["backend"].clone())
            .collect();
        println!("after tool started {:?} assess={:?}", s.state, backends);
        assert_eq!(backends.len(), 1);
        assert_eq!(s.state, RunState::Blocked);
    }

    fn probe_plan_counts(repaired: bool) {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        let mut a = assessment_json("coding", 2, "R0");
        a["suggested_difficulty"] = serde_json::json!("L3");
        a["parallelizable"] = serde_json::json!(true);
        ex.push_text(NodeKind::Assess, "", Some(a));
        ex.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        if repaired {
            let nodes=(1..=3).map(|i|serde_json::json!({"node_id":format!("work-{i}"),"kind":"work","objective":format!("part {i}"),"dependencies":[],"criterion_ids":["checks-pass"],"write_scopes":[format!("part-{i}")]})).collect::<Vec<_>>();
            ex.push_text(NodeKind::Plan, "", Some(serde_json::json!({"nodes":nodes})));
            ex.push(Some(NodeKind::Integrate), Ok(work_result("merged", false)));
        } else {
            ex.push(Some(NodeKind::Plan), Ok(bad_plan_result()));
        }
        let count = if repaired { 3 } else { 1 };
        for _ in 0..count {
            ex.push(Some(NodeKind::Work), Ok(work_result("fixture", true)));
        }
        generative_review(&ex, vec!["pass"], false);
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let s = probe_run(&d);
        let decision = &s.plan.as_ref().unwrap()["decision"];
        println!(
            "T06 {:?} decision={} count={}",
            s.state,
            decision,
            s.invocations.len()
        );
        assert_eq!(s.state, RunState::Succeeded);
        assert_eq!(
            *decision,
            if repaired {
                "accepted"
            } else {
                "fallback_single"
            }
        );
        assert_eq!(calls_of_role(&ex, NodeKind::Review), 1);
        assert_eq!(calls_of_role(&ex, NodeKind::Work), count);
        assert_eq!(s.invocations.len(), if repaired { 8 } else { 5 });
    }

    #[test]
    fn probe_t06_repaired() {
        probe_plan_counts(true);
    }

    #[test]
    fn probe_t06_single() {
        probe_plan_counts(false);
    }

    #[test]
    fn probe_cancel_during_assessment_backoff() {
        let (dir, store, artifacts, registry) = setup();
        let ex = FakeExecutor::new();
        ex.push(
            Some(NodeKind::Assess),
            Err(provider_error(
                ProbeKind::RateLimited,
                Some(429),
                Some(1000),
                "rate fixture",
            )),
        );
        let d = p3_deps(&ex, &store, &registry, &artifacts, &dir, "fake");
        let token = d.cancel.clone();
        let s = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (result, _) = tokio::join!(run_task(&d, "s", "fixture", "cancel-retry"), async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                token.cancel();
            });
            result.unwrap()
        });
        assert_eq!(s.state, RunState::Cancelled);
        assert_eq!(calls_of_role(&ex, NodeKind::Assess), 1);
        assert!(registry.open_invocations(&s.run_id).is_empty());
    }
}
