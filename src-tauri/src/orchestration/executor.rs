//! 统一执行适配器（第 10.1 节）：AgentExecutor::execute(InvocationContext, TaskContract)。
//! 复用现有 API/CLI 实际请求与解析，剥离共享聊天与全局权限；每次调用显式配置。
//! 只读限制在调用端（工具定义/CLI --tools）与执行端（execute_tool guard）同时强制。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager};
use tokio_util::sync::CancellationToken;

use super::contracts::{
    BackendCapabilities, Capability, EvidenceRecord, InvocationResult, NodeKind, Usage,
};
use super::persistence::{new_id, unix_now};
use super::prompts;
use super::registry::InvocationEntry;

pub use crate::agent_turn::TurnErrorKind;

tokio::task_local! {
    static ORCH_READ_ONLY: bool;
    static MODEL_REQUESTS: Arc<std::sync::atomic::AtomicU64>;
    static ORCH_INVOCATION_ID: String;
    static ORCH_EVIDENCE: Option<EvidenceSink>;
}

/// 在真正发送模型请求时计数。普通聊天不在该 task-local 作用域。
pub fn count_model_request() {
    let _ = MODEL_REQUESTS.try_with(|count| count.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
}

pub type EvidenceSink = Arc<Mutex<Vec<EvidenceRecord>>>;

/// execute_tool 执行端只读强制查询。
pub fn orch_read_only() -> bool {
    ORCH_READ_ONLY.try_with(|value| *value).unwrap_or(false)
}

/// 字符边界安全截断，避免中文/多字节 UTF-8 截断 panic。
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// 从 direct_api `run_command` 的输出首行提取退出码（格式：`执行状态 (退出码 N):`）。
pub fn parse_direct_command_exit_code(output: &str) -> Option<i32> {
    let first_line = output.lines().next()?.trim();
    let rest = first_line.strip_prefix("执行状态 (退出码 ")?;
    let code_str = rest.strip_suffix("):")?;
    code_str.trim().parse::<i32>().ok()
}

// 命令身份从完整输入生成，不能依赖工具名或会截断的展示文案。
// 工作目录与调用 ID 在验证器中另行参与分组。描述和超时等展示参数不影响重跑。
fn command_key(name: &str, command: &str, args: &serde_json::Value, cwd: &str) -> String {
    use sha2::{Digest, Sha256};
    if command.trim().is_empty() {
        return String::new();
    }
    let parts = serde_json::json!([
        name.to_ascii_lowercase(), command, cwd, args["args"], args["argv"],
        args["env"], args["shell"], args["interpreter"]
    ]);
    hex::encode(Sha256::digest(parts.to_string().as_bytes()))
}

fn source_excerpt<'a>(
    name: &str,
    args: &'a serde_json::Value,
    path: Option<&'a str>,
    output: &'a str,
) -> Option<(&'a str, &'a str)> {
    // 保留可复核的路径/URL 和相应片段，排除搜索说明、文件分页提示和工具自身的状态文案。
    let (location, snippet) = match name.to_ascii_lowercase().as_str() {
        "read" | "read_file" => {
            let location = path.or_else(|| args["path"].as_str())
                .or_else(|| args["file_path"].as_str())?;
            if output.starts_with("文件共 ") && output.contains("超出范围") {
                return None;
            }
            (location, output)
        }
        "read_webpage" | "webfetch" | "web_fetch" => {
            let location = args["url"].as_str()?;
            let body = if output.starts_with("来源: ") {
                output.split_once("\n\n")?.1
            } else {
                output
            };
            (location, body)
        }
        "web_search" | "websearch" => {
            // 只使用搜索结果中的链接和摘要，不把查询词当作来源。
            let mut lines = output.lines();
            loop {
                if let Some(link) = lines.next()?.trim().strip_prefix("链接: ") {
                    if let Some(excerpt) = lines.next()?.trim().strip_prefix("摘要: ") {
                        if !excerpt.trim().is_empty() {
                            break (link, excerpt);
                        }
                    }
                }
            }
        }
        "code_search" | "grep" => output.lines().find_map(|line| {
            let (location, body) = line.split_once(": ")?;
            let (_, number) = location.rsplit_once(':')?;
            number.parse::<u64>().ok()?;
            (!body.trim().is_empty()).then_some((location, body))
        })?,
        _ => return None,
    };
    let location = location.trim();
    let snippet = snippet.trim();
    (!location.is_empty() && !snippet.is_empty() && snippet != location).then_some((location, snippet))
}

/// 在截断和脱敏之前标记常见的查看操作。仅排除明确的非验证命令，
/// 具体检查是否覆盖用户要求，仍需结合验收合同与审核结论判断。
fn inspection_only(command: &str) -> bool {
    // 支持常见的 cd 项目目录 && 运行检查。末尾普通查看命令的成功不能证明前面的检查成功。
    let last = command.rsplit("&&").next().unwrap_or(command).trim();
    let command = last.to_ascii_lowercase();
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else { return true };
    let program = program.rsplit(['/', '\\']).next().unwrap_or(program).trim_matches('"');
    match program.strip_suffix(".exe").unwrap_or(program) {
        "pwd" | "ls" | "dir" | "cd" | "echo" | "cat" | "tree" | "whoami" | "true"
        | "get-location" | "get-childitem" | "get-content" | "write-host" | "write-output" => true,
        "git" => {
            while let Some(word) = words.next() {
                match word {
                    "-c" | "--git-dir" | "--work-tree" => {
                        words.next();
                    }
                    w if w.starts_with('-') => continue,
                    "status" | "log" | "show" | "ls-files" | "branch" | "rev-parse" => return true,
                    "diff" => return !words.any(|w| matches!(w, "--check" | "--exit-code" | "--quiet")),
                    _ => return false,
                }
            }
            true
        }
        _ => false,
    }
}

fn tool_evidence(
    name: &str,
    args: &serde_json::Value,
    command: Option<&str>,
    path: Option<&str>,
    output: &str,
    succeeded: bool,
    exit_code: Option<i32>,
) -> EvidenceRecord {
    let cwd = ["cwd", "workdir", "working_directory", "working_dir"]
        .iter()
        .find_map(|key| args.get(*key).and_then(|v| v.as_str()))
        .unwrap_or_default().to_string();
    let mut record = EvidenceRecord {
        evidence_id: new_id("ev"),
        source_invocation_id: String::new(),
        kind: if succeeded { "tool".into() } else { "tool_failed".into() },
        summary: name.to_string(),
        cwd: super::diagnostics::safe_message(&cwd),
        command_key: String::new(),
        inspection_only: false,
        exit_code,
        artifact_refs: vec![],
        log_ref: truncate_utf8(output, 500),
        created_at: unix_now(),
    };
    if let Some(command) = command {
        record.kind = "command".into();
        record.summary = truncate_utf8(&super::diagnostics::safe_message(command), 300);
        record.command_key = command_key(name, command, args, &cwd);
        record.inspection_only = inspection_only(command);
    } else if succeeded && exit_code.unwrap_or_default() == 0 {
        if let Some((location, snippet)) = source_excerpt(name, args, path, output) {
            // 脱敏占位文本不属于有效来源。保留工具记录以便诊断和计数，不作为通过凭据。
            let summary = super::diagnostics::safe_message(location);
            record.log_ref = truncate_utf8(snippet, 1000);
            if summary == location && super::diagnostics::safe_message(&record.log_ref) == record.log_ref {
                record.kind = "source".into();
                record.summary = summary;
                return record;
            }
        }
    }
    record.log_ref = super::diagnostics::safe_message(&record.log_ref);
    record
}

pub fn record_tool_evidence(name: &str, args: &serde_json::Value, output: &str, succeeded: bool) {
    let _ = ORCH_EVIDENCE.try_with(|sink| {
        let Some(sink) = sink else { return };
        let command = (name == "run_command").then(|| args["command"].as_str().unwrap_or_default());
        let exit_code = command.and_then(|_| parse_direct_command_exit_code(output));
        let mut record = tool_evidence(name, args, command, None, output, succeeded, exit_code);
        record.source_invocation_id = ORCH_INVOCATION_ID.try_with(|id| id.clone()).unwrap_or_default();
        if let Ok(mut list) = sink.lock() {
            list.push(record);
        }
    });
}

/// 运行时过程增量：供 `TurnPolicy` 与 CLI 适配器实时流式推送思考、正文、工具轨迹。
#[derive(Clone, Debug)]
pub enum ActivityDelta {
    Thinking(String),
    Text(String),
    Tool(crate::cli_activity::ToolEvent),
}

pub type ActivitySink = Arc<dyn Fn(ActivityDelta) + Send + Sync>;

/// 每次调用的显式策略：不依赖“最近一次会话”的全局兜底。
#[derive(Clone)]
pub struct TurnPolicy {
    pub read_only: bool,
    pub invocation_id: String,
    pub evidence: Option<EvidenceSink>,
    pub session_id: Option<String>,
    /// 智能调度内部节点调用屏蔽全局聊天窗流式事件，避免覆盖主输入框 loading 状态。
    pub emit_chat_events: bool,
    /// 可选过程流回调：将思考/过程文字/工具调用事件转发到智能调度节点流。
    pub activity_sink: Option<ActivitySink>,
    /// 请求层流式尝试上限；None = 普通对话默认 5 次。调度路径传 Some(1)，
    /// 由调度器统一做一次故障补救，避免请求层重试与调度重试叠加。
    pub max_stream_attempts: Option<u32>,
}

impl TurnPolicy {
    pub const DEFAULT_MAX_STREAM_ATTEMPTS: u32 = 5;

    pub fn stream_attempt_limit(&self) -> u32 {
        self.max_stream_attempts.unwrap_or(Self::DEFAULT_MAX_STREAM_ATTEMPTS).max(1)
    }
}

impl Default for TurnPolicy {
    fn default() -> Self {
        Self {
            read_only: false,
            invocation_id: String::new(),
            evidence: None,
            session_id: None,
            emit_chat_events: true,
            activity_sink: None,
            max_stream_attempts: None,
        }
    }
}

#[derive(Clone)]
pub struct InvocationContext {
    pub session_id: String,
    pub task_id: String,
    pub run_id: String,
    pub node_id: String,
    pub invocation_id: String,
    pub attempt: u32,
    pub role: NodeKind,
    /// direct_api / claude_code / codex / dsh / opencode
    pub backend: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub workspace: PathBuf,
    /// 权限上限：与用户授权/会话权限/角色能力取交集后的档位。
    pub permission: String,
    pub read_only: bool,
    /// 单调用防挂起护栏（技术超时，不是预算上限）。
    pub timeout_secs: u64,
    pub cancel: CancellationToken,
    pub entry: Option<Arc<InvocationEntry>>,
    pub policy_version: u32,
    pub prompt_version: u32,
    /// 分配给该节点的智能体身份（主助理 / 内置 CLI / 自定义角色）。
    pub agent: Option<super::agents::CandidateAgent>,
}

#[derive(Clone, Default)]
pub struct TaskContract {
    pub objective: String,
    /// 独立构建的上下文包：冻结需求/约束/输入快照，不含完整聊天与桌宠人设。
    pub context_pack: String,
    pub criteria: Vec<super::contracts::AcceptanceCriterion>,
    pub inputs: Vec<String>,
}

impl TaskContract {
    pub fn message(&self) -> String {
        let mut text = String::new();
        if !self.context_pack.is_empty() {
            text.push_str(&self.context_pack);
            text.push_str("\n\n");
        }
        text.push_str("## 任务\n");
        text.push_str(&self.objective);
        if !self.inputs.is_empty() {
            text.push_str("\n\n## 输入材料\n");
            for input in &self.inputs {
                text.push_str(input);
                text.push('\n');
            }
        }
        if !self.criteria.is_empty() {
            text.push_str("\n\n## 验收标准（冻结，不得删减必需项）\n");
            for criterion in &self.criteria {
                text.push_str(&format!(
                    "- [{}] {}（{}，验证方式 {:?}）\n",
                    criterion.id,
                    criterion.requirement,
                    if criterion.required { "必需" } else { "建议" },
                    criterion.verification
                ));
            }
        }
        text
    }
}

#[derive(Debug, Clone)]
pub struct ExecError {
    pub message: String,
    pub aborted: bool,
    /// 瞬时故障（网络/超时）：与质量返工分别计数，每节点最多重试 1 次。
    pub transient: bool,
    /// 结构化错误类型：重试/换备用/受阻只看它和状态码，不解析 message 文本。
    pub kind: TurnErrorKind,
    pub status_code: Option<u16>,
    pub retry_after_ms: Option<u64>,
    /// 底层已消耗的请求尝试次数（含首次）。
    pub attempts_used: u32,
    /// 出错前是否已发起工具执行；已开始执行后不断流重放。
    pub tool_execution_started: bool,
    /// 剩余额度已预留给本批节点或独立审核。
    pub budget_exhausted: bool,
    pub model_requests: Option<u64>,
}

impl ExecError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
            transient: false,
            kind: TurnErrorKind::Unknown,
            status_code: None,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
            transient: true,
            kind: TurnErrorKind::Network,
            status_code: None,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    pub fn aborted(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: true,
            transient: false,
            kind: TurnErrorKind::Aborted,
            status_code: None,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
            transient: false,
            kind: TurnErrorKind::Request,
            status_code: None,
            retry_after_ms: None,
            attempts_used: 0,
            tool_execution_started: false,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
            transient: true,
            kind: TurnErrorKind::Timeout,
            status_code: None,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    /// 由 direct API 的结构化 TurnError 映射；不读取 message 文本做判断。
    pub fn from_turn_error(error: &crate::agent_turn::TurnError) -> Self {
        Self {
            message: super::diagnostics::safe_message(&error.message),
            aborted: error.aborted,
            transient: error.retryable && !error.aborted,
            kind: error.kind,
            status_code: error.status_code,
            retry_after_ms: error.retry_after_ms,
            attempts_used: error.attempts_used.max(1),
            tool_execution_started: error.tool_execution_started,
            budget_exhausted: false,
            model_requests: None,
        }
    }
    pub fn with_attempts_used(mut self, attempts: u32) -> Self {
        self.attempts_used = attempts.max(1);
        self
    }
    pub fn with_tool_execution_started(mut self, started: bool) -> Self {
        self.tool_execution_started = started;
        self
    }
    pub fn with_retry_after_ms(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms;
        self
    }
    /// 确定性配置类错误（401/402/403/400 等）：同参数重试无意义。
    pub fn is_deterministic(&self) -> bool {
        !self.aborted && !self.transient && self.kind.is_deterministic()
    }
    /// 暂时性错误，可在额度内做一次补救。
    pub fn is_retryable(&self) -> bool {
        !self.aborted && !self.budget_exhausted && !self.tool_execution_started
            && self.attempts_used <= 1 && (self.transient || self.kind.is_retryable())
    }
    /// 是否允许换合规的只读备用后端：已取消/已开始工具执行/协议或未知错误均不允许。
    pub fn allows_fallback(&self) -> bool {
        !self.aborted
            && !self.tool_execution_started
            && (self.is_deterministic() || self.is_retryable())
    }
}

impl From<crate::agent_turn::TurnError> for ExecError {
    fn from(error: crate::agent_turn::TurnError) -> Self {
        Self::from_turn_error(&error)
    }
}

pub type ExecFuture<'a> = futures_util::future::BoxFuture<'a, Result<InvocationResult, ExecError>>;

pub trait AgentExecutor: Send + Sync {
    fn execute<'a>(&'a self, ctx: &'a InvocationContext, contract: &'a TaskContract) -> ExecFuture<'a>;
}

/// 后端能力矩阵（第 10.1 节）。未知标 unknown；路由前过滤不满足能力的候选。
pub fn capability_matrix() -> Vec<BackendCapabilities> {
    vec![
        BackendCapabilities {
            backend: "direct_api".into(),
            structured_output: Capability::Supported,
            workspace_override: Capability::Unsupported,
            read_only_enforcement: Capability::Supported,
            cancel: Capability::Supported,
            usage_reporting: Capability::Unknown,
            resume: Capability::Unsupported,
        },
        BackendCapabilities {
            backend: "claude_code".into(),
            structured_output: Capability::Supported,
            workspace_override: Capability::Supported,
            read_only_enforcement: Capability::Supported,
            cancel: Capability::Supported,
            usage_reporting: Capability::Unknown,
            resume: Capability::Supported,
        },
        cli_capabilities("codex"),
        cli_capabilities("dsh"),
        cli_capabilities("opencode"),
    ]
}

fn cli_capabilities(backend: &str) -> BackendCapabilities {
    BackendCapabilities {
        backend: backend.into(),
        structured_output: Capability::Unknown,
        workspace_override: Capability::Supported,
        read_only_enforcement: Capability::Unsupported,
        cancel: Capability::Supported,
        usage_reporting: Capability::Unknown,
        resume: Capability::Supported,
    }
}

/// 所有支持指定目录的执行端都必须走工作树隔离和禁止盲重放逻辑。
pub fn uses_cli_workspace(backend: &str) -> bool {
    capability_matrix().iter().any(|c| c.backend == backend && c.workspace_override == Capability::Supported)
}

pub fn backend_supports_read_only(backend: &str) -> bool {
    capability_matrix()
        .into_iter()
        .find(|c| c.backend == backend)
        .is_some_and(|c| c.read_only_enforcement == Capability::Supported)
}

/// 按顺序扫描 JSON 围栏，同时供角色协议解析和交付正文提取使用。
fn fenced_json_spans(text: &str) -> impl Iterator<Item = (usize, usize, serde_json::Value)> + '_ {
    let mut offset = 0;
    std::iter::from_fn(move || loop {
        let start = offset + text[offset..].find("```")?;
        let after_ticks = &text[start + 3..];
        let newline = after_ticks.find('\n')?;
        let lang = after_ticks[..newline].trim();
        let body_start = start + 3 + newline + 1;
        let body_end = body_start + text[body_start..].find("```")?;
        offset = body_end + 3;
        if lang.is_empty() || lang.eq_ignore_ascii_case("json") {
            if let Ok(value) = serde_json::from_str(text[body_start..body_end].trim()) {
                return Some((start, offset, value));
            }
        }
    })
}

/// 约定结果封套：最后一个有效 JSON 围栏；无围栏时尝试整段或末尾平衡 JSON 对象。解析失败交给上层受限修复。
pub fn extract_json_envelope(text: &str) -> Option<serde_json::Value> {
    if let Some((_, _, value)) = fenced_json_spans(text).filter(|(_, _, v)| v.is_object()).last() {
        return Some(value);
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        if value.is_object() {
            return Some(value);
        }
    }
    // 容忍“说明文字 + 裸 JSON 对象”末尾输出，但不对纯文本关键字（如 PASS）放行。
    let trimmed = text.trim_end();
    if trimmed.ends_with('}') {
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut start_candidates = Vec::new();
        for (idx, ch) in trimmed.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '{' => {
                    if depth == 0 {
                        start_candidates.push(idx);
                    }
                    depth += 1;
                }
                '}' => {
                    depth -= 1;
                    if depth < 0 {
                        depth = 0;
                    }
                }
                _ => {}
            }
        }
        if let Some(&start) = start_candidates.last() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&trimmed[start..]) {
                if value.is_object() {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn metadata_only(value: &serde_json::Value) -> bool {
    const KEYS: &[&str] = &[
        "summary", "artifacts", "evidence_notes", "limitations", "request_subtask",
        "status", "metadata", "meta", "ok", "success", "checks", "evidence",
        "evidence_refs", "version", "schema_version", "task_revision",
    ];
    match value {
        serde_json::Value::Object(map) => map.keys().all(|key| KEYS.contains(&key.as_str())),
        serde_json::Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// 协议摘要不能替代正文。混合输出中仅移除明确的工作节点或集成节点封套，
/// 保留说明文字中的业务 JSON 示例（包括状态码、版本等常见字段）。
pub fn strip_worker_envelope(text: &str) -> String {
    let text = text.trim();
    let mut body = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut only_metadata = true;
    for (start, end, value) in fenced_json_spans(text) {
        let prefix = &text[cursor..start];
        let metadata = metadata_only(&value);
        only_metadata &= prefix.trim().is_empty() && metadata;
        body.push_str(prefix);
        if !metadata || (value.get("summary").is_none() && value.get("artifacts").is_none()) {
            body.push_str(&text[start..end]);
        }
        cursor = end;
    }
    if cursor > 0 && only_metadata && cursor == text.len() {
        return String::new();
    }
    body.push_str(&text[cursor..]);
    let visible = body.trim();
    if visible.starts_with(['{', '[']) && serde_json::from_str(visible).is_ok_and(|v| metadata_only(&v)) {
        return String::new();
    }
    if visible.len() == body.len() { body } else { visible.to_owned() }
}

pub struct RuntimeExecutor {
    pub app: tauri::AppHandle,
}

impl AgentExecutor for RuntimeExecutor {
    fn execute<'a>(&'a self, ctx: &'a InvocationContext, contract: &'a TaskContract) -> ExecFuture<'a> {
        Box::pin(async move {
            let duration = std::time::Duration::from_secs(ctx.timeout_secs.max(30));
            let requests = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let operation = MODEL_REQUESTS.scope(requests.clone(), self.execute_inner(ctx, contract));
            tokio::pin!(operation);
            let mut outcome = match tokio::time::timeout(duration, &mut operation).await {
                Ok(result) => result,
                Err(_) => {
                    // 先通知执行器停止并回收子进程，再释放其工作目录或进入下一次尝试。
                    ctx.cancel.cancel();
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), &mut operation).await;
                    let started = ctx.entry.as_ref().is_some_and(|entry| entry.tool_calls() > 0);
                    Err(ExecError::timeout(format!("节点 {} 在 {}s 内未完成", ctx.node_id, duration.as_secs()))
                        .with_tool_execution_started(started))
                }
            };
            let observed = requests.load(std::sync::atomic::Ordering::Relaxed);
            if ctx.backend == "direct_api" || (ctx.backend == "opencode" && observed > 0) {
                let count = Some(observed);
                match &mut outcome {
                    Ok(result) => result.usage.model_requests = count,
                    Err(error) => error.model_requests = count,
                }
            }
            outcome
        })
    }
}

fn emit_activity_event(
    app: &tauri::AppHandle,
    ctx: &InvocationContext,
    kind: &str,
    text: Option<&str>,
    tool: Option<&crate::cli_activity::ToolEvent>,
) {
    if ctx.entry.as_ref().is_some_and(|entry| !entry.is_open()) {
        return;
    }
    let agent = ctx.agent.as_ref();
    let payload = serde_json::json!({
        "session_id": ctx.session_id,
        "run_id": ctx.run_id,
        "node_id": ctx.node_id,
        "role_kind": ctx.role.as_str(),
        "invocation_id": ctx.invocation_id,
        "attempt": ctx.attempt,
        "agent_id": agent.map(|a| a.id.as_str()).unwrap_or(super::agents::MAIN_AGENT_ID),
        "agent_name": agent.map(|a| a.name.as_str()).unwrap_or("主助理"),
        "agent_avatar": agent.map(|a| a.avatar.as_str()).unwrap_or("🐾"),
        "backend": ctx.backend,
        "kind": kind,
        "text": text,
        "tool": tool,
    });
    let _ = app.emit("orchestration-activity", payload);
}

// 自定义工作角色可以保留专业指令，但不能通过提示继承工具授权或共享会话。
fn restricted_prompt(ctx: &InvocationContext) -> String {
    let role = role_prompt(ctx.role);
    if ctx.role == NodeKind::Work {
        if let Some(agent) = ctx.agent.as_ref().filter(|a| !a.is_main) {
            return format!("{}\n\n{role}\n仅允许只读工具，不能执行写入或外部操作。", crate::collaboration::role_section(&to_storage_agent(agent)));
        }
    }
    role
}

fn should_stream_text(role: NodeKind) -> bool {
    !role.read_only() && role != NodeKind::Plan
}

fn to_storage_agent(agent: &super::agents::CandidateAgent) -> crate::storage::Agent {
    crate::storage::Agent {
        id: agent.id.clone(),
        name: agent.name.clone(),
        avatar: agent.avatar.clone(),
        description: agent.description.clone(),
        system_prompt: agent.system_prompt.clone(),
        model: agent.model.clone(),
        backend: agent.backend.clone(),
        api_profile_id: agent.api_profile_id.clone(),
        is_builtin: agent.is_builtin,
        allowed_tools: agent.allowed_tools.clone(),
        created_at: 0,
        updated_at: 0,
    }
}

fn is_cli_command_tool(tool: &crate::cli_activity::ToolEvent) -> bool {
    matches!(
        tool.tool_name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "pwsh" | "powershell" | "shell_exec" | "run_command"
            | "command_execution" | "exec_command" | "terminal"
    ) || tool.command.as_deref().is_some_and(|c| !c.trim().is_empty())
}

/// 真实退出码优先。仅在适配器明确报告成功时，才允许没有数值退出码的命令通过。
pub fn infer_cli_exit_code(tool: &crate::cli_activity::ToolEvent, is_cmd: bool) -> Option<i32> {
    let failed = tool.status == "failed" || tool.adapter_success == Some(false);
    if let Some(code) = tool.exit_code {
        let code = i32::try_from(code).ok()?;
        return Some(if failed && code == 0 { 1 } else { code });
    }
    if !is_cmd {
        return None;
    }
    if failed {
        return Some(1);
    }
    if let Some(output) = tool.output.as_deref() {
        if output.trim_start().starts_with("执行状态 (退出码 ") {
            let code = parse_direct_command_exit_code(output)?;
            if code != 0 {
                return Some(code);
            }
        }
    }
    // completed 和标准输出中的成功文案本身都不是命令成功的依据。
    (tool.status == "completed" && tool.adapter_success == Some(true)).then_some(0)
}

fn push_cli_tool_evidence(evidence: &EvidenceSink, tool: &crate::cli_activity::ToolEvent) {
    if tool.status != "completed" && tool.status != "failed" {
        return;
    }
    let is_cmd = is_cli_command_tool(tool);
    let exit_code = infer_cli_exit_code(tool, is_cmd);
    let args: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap_or_default();
    let command = is_cmd.then(|| tool.command.as_deref()
        .or_else(|| args["command"].as_str())
        .unwrap_or_default());
    let record = tool_evidence(
        &tool.tool_name,
        &args,
        command,
        tool.path.as_deref(),
        tool.output.as_deref().unwrap_or_default(),
        tool.status == "completed",
        exit_code,
    );
    if let Ok(mut list) = evidence.lock() {
        list.push(record);
    }
}

impl RuntimeExecutor {
    async fn execute_inner(
        &self,
        ctx: &InvocationContext,
        contract: &TaskContract,
    ) -> Result<InvocationResult, ExecError> {
        if ctx.read_only && !backend_supports_read_only(&ctx.backend) {
            return Err(ExecError::unsupported(format!(
                "后端 {} 不支持只读强制，不能承载 {:?}",
                ctx.backend, ctx.role
            )));
        }
        emit_activity_event(&self.app, ctx, "started", None, None);
        let outcome = match ctx.backend.as_str() {
            "direct_api" => self.execute_direct_api(ctx, contract).await,
            "claude_code" => self.execute_claude(ctx, contract).await,
            "codex" => self.execute_codex(ctx, contract).await,
            "dsh" => self.execute_dsh(ctx, contract).await,
            "opencode" => {
                let system = self.build_cli_system_prompt(ctx).await;
                let mut child = crate::opencode::spawn(
                    &self.app, Some(&ctx.workspace), &contract.message(), &system, None,
                    self.resolved_model(ctx), ctx.effort.as_deref(),
                ).await.map_err(|e| ExecError::failed(format!("启动 OpenCode 失败：{e}")))?;
                self.drive_cli_stream(ctx, &mut child, "opencode", "").await
            }
            other => Err(ExecError::unsupported(format!(
                "后端 {other} 暂不承载智能调度调用（能力矩阵见 executor::capability_matrix）"
            ))),
        };
        match &outcome {
            Ok(_) => emit_activity_event(&self.app, ctx, "completed", None, None),
            Err(err) => emit_activity_event(&self.app, ctx, "failed", Some(&super::diagnostics::safe_message(&err.message)), None),
        }
        outcome
    }

    async fn build_direct_api_context(
        &self,
        ctx: &InvocationContext,
    ) -> Result<(crate::direct_api::DirectApiConfig, String, std::collections::HashSet<String>), ExecError> {
        let state = self.app.state::<crate::AppState>();
        let custom_profile_id = ctx
            .agent
            .as_ref()
            .filter(|a| !a.is_main && !a.api_profile_id.trim().is_empty())
            .map(|a| a.api_profile_id.clone());
        let mut config = if let Some(profile_id) = custom_profile_id {
            let db = state.db.lock().await;
            crate::load_api_profiles(&db)
                .into_iter()
                .find(|p| p.id == profile_id)
                .ok_or_else(|| ExecError::unsupported("该智能体绑定的 API 配置已不存在"))?
        } else {
            state
                .direct_api_config
                .lock()
                .await
                .clone()
                .ok_or_else(|| ExecError::unsupported("直连 API 未配置，无法承载该节点"))?
        };
        let agent_model = ctx
            .agent
            .as_ref()
            .map(|a| a.model.trim())
            .filter(|m| !m.is_empty());
        if let Some(model) = agent_model {
            config.model = model.to_string();
        } else if let Some(model) = ctx.model.as_ref().filter(|m| !m.trim().is_empty()) {
            config.model = model.clone();
        }

        // 只读阶段（评估/审核）不继承执行者临时授权，也不注入桌宠人设或聊天历史。
        if ctx.read_only || ctx.role == NodeKind::Plan {
            config.auto_approved_tools = Vec::new();
            return Ok((config, restricted_prompt(ctx), std::collections::HashSet::new()));
        }

        let personality = state.personality.lock().await.clone();
        let profession = state.profession.lock().await.clone();
        let (all_skills, active_skill, custom_prompt, memory_block) = {
            let db = state.db.lock().await;
            (
                db.list_skills().unwrap_or_default(),
                db.get_active_skill().unwrap_or(None),
                db.get_setting("custom_system_prompt")
                    .unwrap_or(None)
                    .unwrap_or_default(),
                crate::memory_context_block(&db),
            )
        };
        let effective_skill = crate::resolve_skill_for_message(active_skill.as_ref());
        let mut system = crate::openclaw::build_system_prompt(&personality, &profession);
        system = crate::attach_runtime_identity_prompt(system, &config);
        system = crate::attach_execution_mode_prompt(system, &config);
        system = crate::attach_word_and_ask_prompt(system);
        system = crate::attach_agent_factory_prompt(system);
        system = crate::attach_coding_prompt(system);
        system = crate::attach_computer_use_prompt(system);
        system = crate::attach_weather_prompt(system);
        system = crate::attach_search_prompt(system);
        system = crate::attach_memory_prompt(system, &memory_block);
        system = crate::attach_registered_apps_prompt(system, &state).await;
        system = crate::attach_custom_prompt(system, &custom_prompt);
        system = crate::attach_skill_prompt(system, active_skill.as_ref(), &all_skills, true).await;

        let mut agents_for_grants = Vec::new();
        if let Some(agent) = ctx.agent.as_ref().filter(|a| !a.is_main) {
            let storage_agent = to_storage_agent(agent);
            system.push_str("\n\n");
            system.push_str(&crate::collaboration::role_section(&storage_agent));
            agents_for_grants.push(storage_agent);
        }
        system.push_str("\n\n");
        system.push_str(&role_prompt(ctx.role));

        let grants = crate::collect_turn_tool_grants(&agents_for_grants, effective_skill.as_ref());
        Ok((config, system, grants))
    }

    async fn build_cli_system_prompt(&self, ctx: &InvocationContext) -> String {
        if ctx.read_only || ctx.role == NodeKind::Plan {
            return restricted_prompt(ctx);
        }
        let state = self.app.state::<crate::AppState>();
        let personality = state.personality.lock().await.clone();
        let profession = state.profession.lock().await.clone();
        let (all_skills, active_skill, custom_prompt, memory_block) = {
            let db = state.db.lock().await;
            (
                db.list_skills().unwrap_or_default(),
                db.get_active_skill().unwrap_or(None),
                db.get_setting("custom_system_prompt")
                    .unwrap_or(None)
                    .unwrap_or_default(),
                crate::memory_context_block(&db),
            )
        };
        let mut system = crate::openclaw::build_system_prompt(&personality, &profession);
        system = crate::attach_cli_memory_prompt(system, &memory_block, &state, &ctx.backend);
        system = crate::attach_custom_prompt(system, &custom_prompt);
        system = crate::attach_skill_prompt(system, active_skill.as_ref(), &all_skills, false).await;
        if let Some(agent) = ctx.agent.as_ref().filter(|a| !a.is_main) {
            let storage_agent = to_storage_agent(agent);
            system.push_str("\n\n");
            system.push_str(&crate::collaboration::role_section(&storage_agent));
        }
        system.push_str("\n\n");
        system.push_str(&role_prompt(ctx.role));
        system
    }

    fn make_activity_sink(&self, ctx: &InvocationContext) -> ActivitySink {
        let app = self.app.clone();
        let ctx_clone = ctx.clone();
        let stream_text = should_stream_text(ctx.role);
        Arc::new(move |delta: ActivityDelta| match delta {
            ActivityDelta::Thinking(t) => emit_activity_event(&app, &ctx_clone, "thinking", Some(&t), None),
            ActivityDelta::Text(t) => {
                if stream_text {
                    emit_activity_event(&app, &ctx_clone, "text", Some(&t), None);
                }
            }
            ActivityDelta::Tool(tool) => {
                if matches!(tool.status.as_str(), "running" | "completed" | "failed" | "interrupted") {
                    if let Some(entry) = &ctx_clone.entry {
                        entry.mark_tool_started(&tool.id);
                    }
                }
                emit_activity_event(&app, &ctx_clone, "tool", None, Some(&tool))
            }
        })
    }

    async fn execute_direct_api(
        &self,
        ctx: &InvocationContext,
        contract: &TaskContract,
    ) -> Result<InvocationResult, ExecError> {
        let (config, system, grants) = self.build_direct_api_context(ctx).await?;
        let evidence: EvidenceSink = Arc::new(Mutex::new(Vec::new()));
        let policy = TurnPolicy {
            read_only: ctx.read_only,
            invocation_id: ctx.invocation_id.clone(),
            evidence: Some(evidence.clone()),
            session_id: Some(ctx.session_id.clone()),
            emit_chat_events: false,
            activity_sink: Some(self.make_activity_sink(ctx)),
            // 调度器统一负责一次故障补救，请求层不再叠加自动重试。
            max_stream_attempts: Some(1),
        };
        let result = ORCH_READ_ONLY
            .scope(
                ctx.read_only,
                ORCH_INVOCATION_ID.scope(
                    ctx.invocation_id.clone(),
                    ORCH_EVIDENCE.scope(
                        Some(evidence.clone()),
                        crate::direct_api::execute_direct_api_turn_with_policy(
                            self.app.clone(),
                            contract.message(),
                            config,
                            system,
                            Vec::new(), // 独立上下文：不读共享聊天
                            Vec::new(),
                            None,
                            None,
                            grants,
                            ctx.cancel.clone(),
                            false,
                            false, // 智能调度内禁止自由 delegate_to_agent
                            &policy,
                        ),
                    ),
                ),
            )
            .await;
        let output = match result {
            Ok(output) => output,
            Err(error) if error.aborted => return Err(ExecError::aborted(error.message)),
            Err(error) => {
                let mut mapped = ExecError::from_turn_error(&error);
                // 只有已经产生工具证据（执行过工具）才视为已发起工具执行；纯请求失败可安全补救。
                if !evidence.lock().map(|list| list.is_empty()).unwrap_or(true) {
                    mapped.tool_execution_started = true;
                }
                return Err(mapped);
            }
        };
        let evidence = evidence.lock().map(|list| list.clone()).unwrap_or_default();
        Ok(InvocationResult {
            invocation_id: ctx.invocation_id.clone(),
            node_id: ctx.node_id.clone(),
            attempt: ctx.attempt,
            text: output.text.clone(),
            structured: extract_json_envelope(&output.text),
            usage: Usage { model_requests: None, input_tokens: None, output_tokens: None, tool_calls: evidence.len() as u64 },
            evidence,
            error: None,
            aborted: false,
        })
    }

    fn resolved_model<'a>(&'a self, ctx: &'a InvocationContext) -> Option<&'a str> {
        ctx.agent
            .as_ref()
            .map(|a| a.model.trim())
            .filter(|m| !m.is_empty())
            .or_else(|| ctx.model.as_deref().map(str::trim).filter(|m| !m.is_empty()))
    }

    async fn resolve_cli_permission(&self, ctx: &InvocationContext, backend: &str) -> String {
        if let Some(normalized) = normalize_cli_permission(&ctx.permission, backend, ctx.read_only) {
            return normalized;
        }
        crate::cli_permission::backend_default(&self.app, backend).await
    }

    async fn execute_claude(
        &self,
        ctx: &InvocationContext,
        contract: &TaskContract,
    ) -> Result<InvocationResult, ExecError> {
        let read_only_tools = vec![
            "Read".to_string(),
            "Glob".to_string(),
            "Grep".to_string(),
            "WebSearch".to_string(),
            "WebFetch".to_string(),
        ];
        let permission = self.resolve_cli_permission(ctx, "claude_code").await;
        let system = self.build_cli_system_prompt(ctx).await;
        let options = crate::openclaw::SpawnOptions {
            session: None, // 每次调用独立上下文，不续接旧会话
            owner_session_id: Some(ctx.session_id.clone()),
            model: self.resolved_model(ctx).map(str::to_string),
            effort: ctx.effort.clone(),
            permission,
            workspace: Some(ctx.workspace.clone()),
            tools_whitelist: if ctx.read_only { Some(read_only_tools) } else { None },
            use_permission_bridge: !ctx.read_only,
        };
        let mut child = crate::openclaw::ClaudeAdapter::new()
            .spawn_streaming_with_options(&self.app, &contract.message(), &system, &options)
            .await
            .map_err(|e| ExecError::transient(format!("启动 Claude CLI 失败：{e}")))?;
        self.drive_cli_stream(ctx, &mut child, "claude_code", "").await
    }

    async fn execute_codex(
        &self,
        ctx: &InvocationContext,
        contract: &TaskContract,
    ) -> Result<InvocationResult, ExecError> {
        let permission = self.resolve_cli_permission(ctx, "codex").await;
        let system = self.build_cli_system_prompt(ctx).await;
        let mut child = crate::codex::CodexAdapter::default()
            .spawn_streaming_in_workspace(
                &self.app,
                &contract.message(),
                &system,
                Some(&ctx.workspace),
                Some(&ctx.session_id),
                None,
                self.resolved_model(ctx),
                ctx.effort.as_deref(),
                &permission,
            )
            .await
            .map_err(|e| ExecError::transient(format!("启动 Codex CLI 失败：{e}")))?;
        self.drive_cli_stream(ctx, &mut child, "codex", &permission).await
    }

    async fn execute_dsh(
        &self,
        ctx: &InvocationContext,
        contract: &TaskContract,
    ) -> Result<InvocationResult, ExecError> {
        let permission = self.resolve_cli_permission(ctx, "dsh").await;
        let system = self.build_cli_system_prompt(ctx).await;
        let mut child = crate::dsh::DshAdapter::default()
            .spawn_streaming_in_workspace(
                &self.app,
                &contract.message(),
                &[],
                &system,
                Some(&ctx.workspace),
                Some(&ctx.session_id),
                None,
                self.resolved_model(ctx),
                None,
                ctx.effort.as_deref(),
                &permission,
            )
            .await
            .map_err(|e| ExecError::transient(format!("启动 DeepSeek Harness CLI 失败：{e}")))?;
        self.drive_cli_stream(ctx, &mut child, "dsh", &permission).await
    }

    /// 注册表可能已把该 PID 交给整树回收者。此时不得提前终止父进程。
    async fn stop_cli(
        ctx: &InvocationContext,
        child: &mut tokio::process::Child,
        registered: bool,
    ) {
        let Some(pid) = child.id() else { return };
        if !registered || ctx.entry.as_ref().is_none_or(|entry| entry.take_pid(pid)) {
            crate::kill_process_tree(pid);
            let _ = child.start_kill();
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
    }

    async fn drive_cli_stream(
        &self,
        ctx: &InvocationContext,
        child: &mut tokio::process::Child,
        backend: &str,
        permission: &str,
    ) -> Result<InvocationResult, ExecError> {
        let pid = child.id();
        let registered = match (pid, ctx.entry.as_ref()) {
            (Some(pid), Some(entry)) => entry.add_pid(pid),
            _ => true,
        };
        if !registered || ctx.cancel.is_cancelled() {
            Self::stop_cli(ctx, child, registered).await;
            return Err(ExecError::aborted("已停止"));
        }
        let evidence: EvidenceSink = Arc::new(Mutex::new(Vec::new()));
        let text = Arc::new(Mutex::new(String::new()));
        let sink = self.make_activity_sink(ctx);

        let think_sink = sink.clone();
        let text_sink = sink.clone();
        let text_buf = text.clone();
        let tool_sink = sink;
        let ev_sink = evidence.clone();
        let cancel = ctx.cancel.clone();

        let on_thinking = move |delta: &str| {
            if !cancel.is_cancelled() {
                think_sink(ActivityDelta::Thinking(delta.to_string()));
            }
        };
        let cancel_text = ctx.cancel.clone();
        let on_text = move |delta: &str| {
            if let Ok(mut buf) = text_buf.lock() {
                buf.push_str(delta);
            }
            if !cancel_text.is_cancelled() {
                text_sink(ActivityDelta::Text(delta.to_string()));
            }
        };
        let cancel_tool = ctx.cancel.clone();
        let on_tool = move |tool: &crate::cli_activity::ToolEvent| {
            if !cancel_tool.is_cancelled() {
                tool_sink(ActivityDelta::Tool(tool.clone()));
            }
            push_cli_tool_evidence(&ev_sink, tool);
        };

        let stream = crate::cli_launch::TurnStream {
            app: &self.app, backend, session_id: &ctx.session_id, resume: None,
            permission, cancel: &ctx.cancel,
        };
        let read = stream.read(child, on_thinking, on_text, on_tool);
        let parsed = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => None,
            result = read => Some(result),
        };
        let exited = if parsed.is_none() {
            false
        } else {
            tokio::select! {
                biased;
                result = child.wait() => result.is_ok(),
                _ = ctx.cancel.cancelled() => false,
            }
        };
        if !exited {
            Self::stop_cli(ctx, child, registered).await;
        } else if let (Some(pid), Some(entry)) = (pid, ctx.entry.as_ref()) {
            entry.take_pid(pid);
        }
        if ctx.cancel.is_cancelled() {
            return Err(ExecError::aborted("已停止"));
        }
        let state = parsed
            .ok_or_else(|| ExecError::aborted("已停止"))?
            .map_err(|e| {
                let started = evidence.lock().map(|list| !list.is_empty()).unwrap_or(false);
                ExecError::transient(format!("读取 CLI 流失败：{e}"))
                    .with_tool_execution_started(started)
            })?;
        if state.is_error {
            let started = evidence.lock().map(|list| !list.is_empty()).unwrap_or(false);
            return Err(ExecError::failed(
                state.error_msg.unwrap_or_else(|| "CLI 未正常完成".into()),
            )
            .with_tool_execution_started(started));
        }
        let mut evidence = evidence.lock().map(|list| list.clone()).unwrap_or_default();
        for record in &mut evidence {
            record.source_invocation_id = ctx.invocation_id.clone();
            if record.cwd.is_empty() {
                record.cwd = super::diagnostics::safe_message(&ctx.workspace.to_string_lossy());
            }
        }
        let text = text.lock().map(|buf| buf.clone()).unwrap_or_default();
        let full_text = if text.is_empty() { state.full_text.clone() } else { text };
        Ok(InvocationResult {
            invocation_id: ctx.invocation_id.clone(),
            node_id: ctx.node_id.clone(),
            attempt: ctx.attempt,
            text: full_text.clone(),
            structured: extract_json_envelope(&full_text),
            usage: Usage {
                model_requests: None,
                input_tokens: None,
                output_tokens: None,
                tool_calls: evidence.len() as u64,
            },
            evidence,
            error: None,
            aborted: false,
        })
    }
}

/// 归一化 CLI 权限：只读约束优先于一切会话权限；跨后端残留权限串不透传。
pub fn normalize_cli_permission(permission: &str, backend: &str, read_only: bool) -> Option<String> {
    if read_only && backend == "claude_code" {
        return Some("plan".to_string());
    }
    let trimmed = permission.trim();
    if trimmed.is_empty() {
        return None;
    }
    let valid = match backend {
        "claude_code" => crate::cli_permission::claude_permission_mode(trimmed).is_some(),
        "codex" => matches!(trimmed, "read-only" | "workspace-write" | "danger-full-access"),
        "dsh" => matches!(
            trimmed,
            "read-only" | "workspace-write" | "workspace-write-auto" | "danger-full-access"
        ),
        _ => false,
    };
    valid.then(|| trimmed.to_string())
}

pub fn role_prompt(role: NodeKind) -> String {
    match role {
        NodeKind::Assess => prompts::assessor(),
        NodeKind::Plan => prompts::planner(),
        NodeKind::Integrate => prompts::integrator(),
        NodeKind::Validate => prompts::validator(),
        NodeKind::Review | NodeKind::ReviewAction => prompts::reviewer(),
        _ => prompts::worker(),
    }
}

/// 假执行器：状态机/门禁测试用（第 15 节：先用假模型测状态机，不烧真实模型）。
pub struct FakeExecutor {
    queue: Mutex<VecDeque<(Option<NodeKind>, Result<InvocationResult, ExecError>)>>,
    pub calls: Mutex<Vec<(NodeKind, String)>>,
    /// 上下文感知响应：模拟真实模型从上下文包读取版本/哈希后填写封套。
    /// 返回 None 表示不接管该调用，回退队列。
    pub generative:
        Mutex<Option<Box<dyn Fn(&InvocationContext, &TaskContract) -> Option<Result<InvocationResult, ExecError>> + Send>>>,
    /// 异步版本：可模拟耗时（并发时序测试）。
    pub generative_async: Mutex<
        Option<
            Box<
                dyn Fn(InvocationContext, TaskContract) -> futures_util::future::BoxFuture<'static, Option<Result<InvocationResult, ExecError>>>
                    + Send,
            >,
        >,
    >,
}

impl FakeExecutor {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            generative: Mutex::new(None),
            generative_async: Mutex::new(None),
        }
    }

    pub fn push(&self, role: Option<NodeKind>, result: Result<InvocationResult, ExecError>) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back((role, result));
        }
    }

    pub fn push_text(&self, role: NodeKind, text: &str, structured: Option<serde_json::Value>) {
        self.push(
            Some(role),
            Ok(InvocationResult {
                invocation_id: String::new(),
                node_id: String::new(),
                attempt: 1,
                text: text.to_string(),
                structured,
                usage: Usage::default(),
                evidence: vec![],
                error: None,
                aborted: false,
            }),
        );
    }
}

impl Default for FakeExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentExecutor for FakeExecutor {
    fn execute<'a>(&'a self, ctx: &'a InvocationContext, contract: &'a TaskContract) -> ExecFuture<'a> {
        Box::pin(async move {
            let bind = |mut result: InvocationResult| {
                result.invocation_id = ctx.invocation_id.clone();
                result.node_id = ctx.node_id.clone();
                result.attempt = ctx.attempt;
                for record in &mut result.evidence {
                    if record.source_invocation_id.is_empty() {
                        record.source_invocation_id = ctx.invocation_id.clone();
                    }
                }
                result
            };
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((ctx.role, contract.objective.clone()));
            }
            let async_hook = self
                .generative_async
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|f| f(ctx.clone(), contract.clone())));
            if let Some(future) = async_hook {
                if let Some(result) = future.await {
                    return result.map(bind);
                }
            }
            let hook = self.generative.lock().ok().and_then(|guard| guard.as_ref().and_then(|f| f(ctx, contract)));
            if let Some(result) = hook {
                return result.map(bind);
            }
            let next = self.queue.lock().ok().and_then(|mut queue| {
                let position = queue
                    .iter()
                    .position(|(role, _)| role.is_none() || *role == Some(ctx.role));
                position.map(|index| queue.remove(index).unwrap().1)
            });
            match next {
                Some(Ok(result)) => Ok(bind(result)),
                Some(Err(error)) => Err(error),
                None => Err(ExecError::failed(format!("FakeExecutor 没有为 {:?} 准备响应", ctx.role))),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_extracts_last_json_fence_not_scanned_pass() {
        let text = "前面说 PASS 也没用\n```json\n{\"verdict\":\"rework\"}\n```\n补充\n```json\n{\"verdict\":\"pass\",\"checks\":[]}\n```";
        let value = extract_json_envelope(text).unwrap();
        assert_eq!(value["verdict"], "pass");
        assert!(extract_json_envelope("全部测试通过 PASS").is_none());
        assert!(extract_json_envelope("```json\n{invalid}\n```").is_none());
    }

    #[test]
    fn read_only_backends_filtered_by_matrix() {
        assert!(backend_supports_read_only("direct_api"));
        assert!(backend_supports_read_only("claude_code"));
        assert!(!backend_supports_read_only("codex"));
        assert!(!backend_supports_read_only("dsh"));
        assert!(!backend_supports_read_only("opencode"));
        assert!(capability_matrix().iter().any(|c| c.backend == "opencode"
            && c.workspace_override == Capability::Supported));
    }

    #[test]
    fn fake_executor_matches_role_and_records_calls() {
        let executor = FakeExecutor::new();
        executor.push_text(NodeKind::Assess, "评估", Some(serde_json::json!({"schema_version":1})));
        executor.push_text(NodeKind::Work, "交付", None);
        let ctx = InvocationContext {
            session_id: "s".into(),
            task_id: "t".into(),
            run_id: "r".into(),
            node_id: "n".into(),
            invocation_id: "inv-1".into(),
            attempt: 1,
            role: NodeKind::Work,
            backend: "fake".into(),
            model: None,
            effort: None,
            workspace: PathBuf::from("."),
            permission: String::new(),
            read_only: false,
            timeout_secs: 60,
            cancel: CancellationToken::new(),
            entry: None,
            policy_version: 1,
            prompt_version: 1,
            agent: None,
        };
        let contract = TaskContract { objective: "做".into(), ..Default::default() };
        let result = futures_util::FutureExt::now_or_never(executor.execute(&ctx, &contract)).unwrap().unwrap();
        assert_eq!(result.text, "交付");
        assert_eq!(result.invocation_id, "inv-1");
        assert_eq!(executor.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn utf8_truncation_never_panics_on_chinese_boundary() {
        let text = "中文字符截断安全测试".repeat(20);
        let cut = truncate_utf8(&text, 300);
        assert!(cut.len() <= 300);
        assert!(text.starts_with(&cut));
    }

    #[test]
    fn envelope_handles_uppercase_untagged_and_trailing_prose_json() {
        let upper = "说明\n```JSON\n{\"ok\":1}\n```";
        assert_eq!(extract_json_envelope(upper).unwrap()["ok"], 1);
        let untagged = "说明\n```\n{\"ok\":2}\n```";
        assert_eq!(extract_json_envelope(untagged).unwrap()["ok"], 2);
        let prose = "评估完成：\n{\"schema_version\":1,\"task_type\":\"qa\"}";
        assert_eq!(extract_json_envelope(prose).unwrap()["task_type"], "qa");
    }

    #[test]
    fn strip_worker_envelope_removes_metadata_keeps_normal_json_examples() {
        let reply = "推荐日本和泰国。\n\n```json\n{\"summary\":\"推荐两国\",\"artifacts\":[],\"evidence_notes\":\"\",\"limitations\":[]}\n```";
        assert_eq!(strip_worker_envelope(reply), "推荐日本和泰国。");
        let metadata_only = "```json\n{\"summary\":\"推荐两国\",\"artifacts\":[],\"evidence_notes\":\"\",\"limitations\":[]}\n```";
        assert!(strip_worker_envelope(metadata_only).is_empty());
        let status_only = "```json\n{\"status\":\"ok\",\"ok\":true}\n```";
        assert!(strip_worker_envelope(status_only).is_empty());
        let sample = "示例 JSON：\n```json\n{\"hello\":\"world\"}\n```";
        assert_eq!(strip_worker_envelope(sample), sample);
        let status_example = "响应示例\n```json\n{\"status\":\"ok\"}\n```";
        assert_eq!(strip_worker_envelope(status_example), status_example);
        assert_eq!(strip_worker_envelope(&format!("{status_example}\n{metadata_only}")), status_example);
        assert!(strip_worker_envelope(r#"{"summary":"内部信息"}"#).is_empty());
    }

    #[test]
    fn command_results_use_original_input_and_only_recover_the_same_check() {
        use crate::cli_activity::ToolEvent;
        use crate::orchestration::contracts::{base_criteria, CheckStatus, TaskType};
        use crate::orchestration::validation::validate;
        let sink: EvidenceSink = Arc::new(Mutex::new(Vec::new()));
        let common = "cargo test -- ".to_owned() + &"x".repeat(320);
        for (suffix, cwd, code) in [("a", "one", 1), ("b", "one", 0), ("a", "two", 0), ("a", "one", 0)] {
            let tool = ToolEvent {
                tool_name: "Bash".into(),
                status: if code == 0 { "completed".into() } else { "failed".into() },
                summary: "Bash".into(),
                command: Some(format!("{common}{suffix}")),
                arguments: serde_json::json!({"cwd": cwd}).to_string(),
                exit_code: Some(code),
                ..Default::default()
            };
            push_cli_tool_evidence(&sink, &tool);
        }
        let records = sink.lock().unwrap();
        assert_eq!(records[0].summary, records[1].summary);
        assert_ne!(records[0].command_key, records[1].command_key);
        assert_ne!(records[0].command_key, records[2].command_key);
        assert_eq!(records[0].command_key, records[3].command_key);
        let criteria = base_criteria(TaskType::Coding);
        assert_eq!(validate(&criteria, &records[..3], &[]).checks[0].status, CheckStatus::Fail);
        assert_eq!(validate(&criteria, &records, &[]).checks[0].status, CheckStatus::Pass);
    }

    #[test]
    fn only_successful_located_excerpts_are_kept_as_sources() {
        use crate::orchestration::contracts::{base_criteria, CheckStatus, TaskType};
        use crate::orchestration::validation::validate;
        let criteria = base_criteria(TaskType::Research);
        let args = serde_json::json!({"path": "src/lib.rs", "url": "https://example.org/a"});
        for (name, output, ok, expected) in [
            ("read_file", "第十行的原文", true, true),
            ("Read", "file missing", false, false),
            ("read_file", "文件共 1 行，offset 2 超出范围。", true, false),
            ("read_file", "api_key=TEST_ONLY", true, false),
            ("code_search", "命中 1 行：\nC:\\project\\lib.rs:15: let a = 1;", true, true),
            ("code_search", "未找到匹配。", true, false),
            ("read_webpage", "来源: https://example.org/a\n\n", true, false),
            ("read_webpage", "来源: https://example.org/a\n\n原文", true, true),
            ("read_webpage", "HTTP 错误: 404", false, false),
            ("web_search", "链接: https://example.org/a\n摘要: 原文", true, true),
            ("web_search", "链接: https://example.org/a\n摘要: ", true, false),
            ("list_scheduled_tasks", "查询结果", true, false),
        ] {
            let record = tool_evidence(name, &args, None, None, output, ok, None);
            assert!(!record.log_ref.contains("TEST_ONLY"));
            let result = validate(&criteria, &[record], &[]);
            assert_eq!(result.checks[0].status == CheckStatus::Pass, expected, "{name} {output}");
        }
    }

    #[tokio::test]
    async fn direct_read_failure_records_a_tool_call_but_cannot_satisfy_source_check() {
        let sink: EvidenceSink = Arc::new(Mutex::new(Vec::new()));
        let args = serde_json::json!({"path": "missing-00000000.md"});
        ORCH_EVIDENCE.scope(Some(sink.clone()), async {
            let output = crate::direct_api::tools::execute_tool("read_file", &args, "").await;
            assert!(!output.is_empty());
        }).await;
        let records = sink.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "tool_failed");
    }

    #[test]
    fn parse_direct_command_exit_code_handles_zero_nonzero_and_failures() {
        assert_eq!(parse_direct_command_exit_code("执行状态 (退出码 0):\n--- 标准输出 ---\nok"), Some(0));
        assert_eq!(parse_direct_command_exit_code("执行状态 (退出码 101):\nerror"), Some(101));
        assert_eq!(parse_direct_command_exit_code("执行状态 (退出码 -1):"), Some(-1));
        assert_eq!(parse_direct_command_exit_code("执行状态 (退出码 未知):"), None);
        assert_eq!(parse_direct_command_exit_code("命令执行超时 (限制 30 秒)"), None);
        assert_eq!(parse_direct_command_exit_code("命令包含不安全操作，已拒绝"), None);
    }

    #[test]
    fn infer_cli_exit_code_handles_codex_claude_dsh_and_non_command_tools() {
        use crate::cli_activity::ToolEvent;
        let codex_cmd = ToolEvent {
            tool_name: "run_command".into(),
            status: "failed".into(),
            exit_code: Some(2),
            ..Default::default()
        };
        assert_eq!(infer_cli_exit_code(&codex_cmd, is_cli_command_tool(&codex_cmd)), Some(2));

        let mut claude_ok = ToolEvent {
            tool_name: "Bash".into(),
            status: "completed".into(),
            command: Some("cargo test".into()),
            exit_code: None,
            ..Default::default()
        };
        assert_eq!(infer_cli_exit_code(&claude_ok, true), None);
        claude_ok.output = Some("执行状态 (退出码 0):".into());
        assert_eq!(infer_cli_exit_code(&claude_ok, true), None);
        claude_ok.output = None;
        claude_ok.adapter_success = Some(true);
        assert!(is_cli_command_tool(&claude_ok));
        assert_eq!(infer_cli_exit_code(&claude_ok, true), Some(0));
        claude_ok.output = Some("执行状态 (退出码 未知):".into());
        assert_eq!(infer_cli_exit_code(&claude_ok, true), None);
        claude_ok.exit_code = Some(0);
        claude_ok.adapter_success = Some(false);
        assert_eq!(infer_cli_exit_code(&claude_ok, true), Some(1));

        let claude_fail = ToolEvent {
            tool_name: "Bash".into(),
            status: "failed".into(),
            exit_code: None,
            ..Default::default()
        };
        assert_eq!(infer_cli_exit_code(&claude_fail, true), Some(1));

        let dsh_cmd = ToolEvent {
            tool_name: "shell_exec".into(),
            status: "completed".into(),
            command: Some("pytest".into()),
            output: Some("执行状态 (退出码 1):\nfailed".into()),
            exit_code: None,
            ..Default::default()
        };
        assert!(is_cli_command_tool(&dsh_cmd));
        assert_eq!(infer_cli_exit_code(&dsh_cmd, true), Some(1));

        let read_tool = ToolEvent {
            tool_name: "Read".into(),
            status: "completed".into(),
            path: Some("src/main.rs".into()),
            ..Default::default()
        };
        assert!(!is_cli_command_tool(&read_tool));
        assert_eq!(infer_cli_exit_code(&read_tool, false), None);
    }

    #[test]
    fn normalize_cli_permission_enforces_plan_for_readonly_and_rejects_cross_backend_values() {
        assert_eq!(
            normalize_cli_permission("bypassPermissions", "claude_code", true).as_deref(),
            Some("plan")
        );
        assert_eq!(
            normalize_cli_permission("", "claude_code", true).as_deref(),
            Some("plan")
        );
        assert_eq!(
            normalize_cli_permission("acceptEdits", "claude_code", false).as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(normalize_cli_permission("workspace-write", "claude_code", false), None);
        assert_eq!(normalize_cli_permission("bypassPermissions", "codex", false), None);
        assert_eq!(
            normalize_cli_permission("workspace-write", "codex", false).as_deref(),
            Some("workspace-write")
        );
        assert_eq!(normalize_cli_permission("auto", "dsh", false), None);
        assert_eq!(
            normalize_cli_permission("workspace-write-auto", "dsh", false).as_deref(),
            Some("workspace-write-auto")
        );
    }
}

#[cfg(test)]
mod extra_qa_tests {
    use super::*;
    use crate::cli_activity::{Activity, CliActivityParser};
    use crate::orchestration::contracts::{base_criteria, CheckStatus, TaskType};
    use crate::orchestration::validation::validate;
    #[test]
    fn inspecting_the_workspace_alone_is_not_a_passing_check() {
        let criterion = base_criteria(TaskType::Coding);
        let capture = |command: &str| {
            tool_evidence("Bash", &serde_json::json!({}), Some(command), None, "ok", true, Some(0))
        };
        let mut records = Vec::new();
        for cmd in ["git status --short", "git -C . status", "pwd", "ls -la", "Get-ChildItem", "echo ok"] {
            records.push(capture(cmd));
            let outcome = validate(&criterion, &records, &[]);
            assert_eq!(outcome.checks[0].status, CheckStatus::Unverified, "{cmd}");
        }
        records.push(capture("cargo test"));
        assert_eq!(validate(&criterion, &records, &[]).checks[0].status, CheckStatus::Pass);
        for cmd in ["git diff --check", "cd app && cargo test"] {
            assert_eq!(validate(&criterion, &[capture(cmd)], &[]).checks[0].status, CheckStatus::Pass);
        }
        records.last_mut().unwrap().exit_code = Some(1);
        assert_eq!(validate(&criterion, &records, &[]).checks[0].status, CheckStatus::Fail);
    }

    #[test]
    fn probe_actual_cli_event_sequence() {
        let mut parser = CliActivityParser::default();
        let sink: EvidenceSink = Arc::new(Mutex::new(Vec::new()));
        for (id, command, err) in [("t1", "cargo test", true), ("t2", "git status", false)] {
            let req = serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}});
            let reply = serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":err,"content":if err {"failure"} else {"ok"}}]}});
            for line in [req, reply] {
                for e in parser.claude(&line.to_string()) {
                    if let Activity::Tool(t) = e {
                        if t.status != "running" {
                            println!(
                                "claude command={:?} summary={} status={}",
                                t.command, t.summary, t.status
                            );
                        }
                        push_cli_tool_evidence(&sink, &t);
                    }
                }
            }
        }
        let mut proof = sink.lock().unwrap().clone();
        assert_eq!(proof.len(), 2);
        assert_eq!(proof[0].exit_code, Some(1));
        assert_eq!(proof[1].exit_code, Some(0));
        for e in &mut proof {
            e.source_invocation_id = "call-1".into();
        }
        let o = validate(
            &base_criteria(TaskType::Coding),
            &proof,
            &[("reply".into(), "done".into())],
        );
        println!("claude check={:?}", o.checks[0].status);
        assert_eq!(o.checks[0].status, CheckStatus::Fail);
    }
}
