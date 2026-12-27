//! 智能调度模式（adaptive）：任务评估、执行分配、独立验收与返工。
//! 设计见 docs/orchestration/improvement-plan.md，支持并行工作节点与定向返工。
//! 模型提出建议，程序执行约束；feature flag 默认关闭（orchestration_mode=direct）。

pub mod agents;
pub mod artifacts;
pub mod contracts;
pub mod executor;
pub(crate) mod diagnostics;
pub mod options;
pub mod persistence;
pub mod planner;
pub mod policy;
pub mod prompts;
pub mod registry;
pub mod review;
pub mod scheduler;
pub mod triage;
pub mod validation;
pub mod workspace;

use futures_util::FutureExt;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tauri::{Emitter, Manager};
use tokio_util::sync::CancellationToken;

use contracts::RunState;
use persistence::Store;
use registry::InvocationRegistry;

pub const MODE_DIRECT: &str = "direct";
pub const MODE_COLLABORATIVE: &str = "collaborative";
pub const MODE_ADAPTIVE: &str = "adaptive";
/// 构建标记：构建时设置 ORCH_BUILD_ID 时使用该值，否则为「包版本+local」。
/// 写入策略快照与每条调用记录，便于把失败归因到具体构建；不伪造提交哈希。
pub fn build_tag() -> &'static str {
    option_env!("ORCH_BUILD_ID").unwrap_or(concat!(env!("CARGO_PKG_VERSION"), "+local"))
}

#[derive(Clone, Default)]
pub struct StartOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission: String,
    pub mentioned_agents: Vec<String>,
}

pub struct Service {
    pub store: Store,
    pub registry: Arc<InvocationRegistry>,
    pub artifacts: artifacts::ArtifactStore,
    handles: StdMutex<HashMap<String, CancellationToken>>,
}

pub fn select_review_backend(main_backend: &str, direct_ok: bool, claude_ok: bool) -> String {
    if main_backend == "direct_api" && direct_ok {
        return "direct_api".into();
    }
    if main_backend == "claude_code" && claude_ok {
        return "claude_code".into();
    }
    if direct_ok {
        "direct_api".into()
    } else if claude_ok {
        "claude_code".into()
    } else {
        String::new()
    }
}

fn normalize_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

fn is_protected_dir(path: &Path) -> bool {
    let mut normals = path.components().filter_map(|c| match c {
        Component::Normal(os) => Some(os.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    });
    let has_prefix = path
        .components()
        .any(|c| matches!(c, Component::Prefix(_)));
    let Some(first) = normals.next() else {
        return path.components().any(|c| matches!(c, Component::RootDir));
    };
    if has_prefix {
        matches!(
            first.as_str(),
            "windows" | "program files" | "program files (x86)" | "programdata"
        )
    } else {
        matches!(first.as_str(), "bin" | "sbin" | "usr" | "etc" | "system" | "applications")
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    normalize_path_key(a) == normalize_path_key(b)
}

/// 避免把安装目录 / 系统目录当默认工作区；Git 项目优先收敛到仓库根目录。
pub fn pick_safe_workspace(
    cwd: Option<&Path>,
    exe_dir: Option<&Path>,
    fallback_dir: Option<&Path>,
) -> PathBuf {
    if let Some(c) = cwd.filter(|p| !p.as_os_str().is_empty()) {
        if let Some(repo_root) = workspace::git_repo_root(c) {
            return repo_root;
        }
        let unsafe_dir = is_protected_dir(c)
            || exe_dir.is_some_and(|exe| same_dir(c, exe))
            || !c.exists();
        if unsafe_dir {
            if let Some(fb) = fallback_dir {
                return fb.to_path_buf();
            }
        }
        return c.to_path_buf();
    }
    fallback_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_default_workspace(app: &tauri::AppHandle) -> PathBuf {
    let cwd = std::env::current_dir().ok();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));
    let fallback = app
        .path()
        .app_data_dir()
        .ok()
        .map(|d| d.join("orchestration-workspace"));
    let chosen = pick_safe_workspace(cwd.as_deref(), exe_dir.as_deref(), fallback.as_deref());
    if fallback.as_deref() == Some(chosen.as_path()) {
        let _ = std::fs::create_dir_all(&chosen);
    }
    chosen
}

impl Service {
    pub fn new(db_path: PathBuf, data_root: PathBuf) -> Arc<Self> {
        let _ = persistence::ensure_schema(&db_path);
        let store = Store::new(db_path);
        // 重启核对：不确定的进行中 run 标 interrupted，不盲目重复外部动作。
        let _ = store.mark_interrupted_on_startup();
        Arc::new(Self {
            store,
            registry: Arc::new(InvocationRegistry::new()),
            artifacts: artifacts::ArtifactStore::new(artifacts::root_under(&data_root)),
            handles: StdMutex::new(HashMap::new()),
        })
    }

    /// 路由：发现所有可用智能体（主助理/内置 CLI/自定义），评估/审核限定支持只读强制的后端。
    async fn routing(
        app: &tauri::AppHandle,
        state: &crate::AppState,
        options: &StartOptions,
        safety: options::SafetyOptions,
    ) -> scheduler::Routing {
        let backend_type = state.backend_type.lock().await.clone();
        let has_direct = state.direct_api_config.lock().await.is_some();
        let candidates = agents::discover_candidates(app, state).await;
        let mentioned_agent_ids =
            agents::resolve_mentioned_ids(&candidates, &options.mentioned_agents);
        let worker = candidates
            .iter()
            .find(|c| c.is_main && c.available)
            .map(|c| c.backend.clone())
            .unwrap_or_else(|| {
                if has_direct {
                    "direct_api".into()
                } else if backend_type.is_empty() {
                    "direct_api".into()
                } else {
                    backend_type
                }
            });
        let claude_ok = candidates
            .iter()
            .any(|c| c.backend == "claude_code" && c.available);
        let review = safety.channel(&worker, has_direct, claude_ok);
        scheduler::Routing {
            backend: worker,
            review_backend: review,
            default_direct_available: has_direct,
            model: options.model.clone().filter(|m| !m.trim().is_empty()),
            effort: options.effort.clone().filter(|e| !e.trim().is_empty()),
            workspace: resolve_default_workspace(app),
            permission: options.permission.clone(),
            candidates,
            mentioned_agent_ids,
        }
    }

    pub async fn start(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        session_id: &str,
        request: &str,
        idempotency_key: &str,
    ) -> Result<(String, String), String> {
        self.start_with_options(app, session_id, request, idempotency_key, StartOptions::default())
            .await
    }

    pub async fn start_with_options(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        session_id: &str,
        request: &str,
        idempotency_key: &str,
        options: StartOptions,
    ) -> Result<(String, String), String> {
        self.start_checked(app, session_id, request, idempotency_key, options, None).await
    }

    async fn start_checked(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        session_id: &str,
        request: &str,
        idempotency_key: &str,
        options: StartOptions,
        restart: Option<(&str, u64)>,
    ) -> Result<(String, String), String> {
        let state = app.state::<crate::AppState>();
        let safety = options::load(&state).await?;
        let (task_id, run_id, created) = self
            .store
            .create_run_checked(session_id, request, idempotency_key, restart)
            .map_err(|e| e.to_string())?;
        if !created {
            return Ok((task_id, run_id));
        }
        if let Some((old_run_id, _)) = restart {
            if let Ok(Some(event)) = self.store.latest_event(old_run_id) {
                let _ = app.emit("orchestration-event", &event);
            }
        }
        let cancel = CancellationToken::new();
        if let Ok(mut handles) = self.handles.lock() {
            handles.insert(run_id.clone(), cancel.clone());
        }
        let _ = app.emit(
            "orchestration-run-started",
            serde_json::json!({"session_id": session_id, "task_id": task_id, "run_id": run_id}),
        );
        let routing = Self::routing(app, &state, &options, safety).await;
        let service = self.clone();
        let app2 = app.clone();
        let session2 = session_id.to_string();
        let task2 = task_id.clone();
        let request2 = request.to_string();
        let run2 = run_id.clone();
        tauri::async_runtime::spawn(async move {
            let executor = executor::RuntimeExecutor { app: app2.clone() };
            let sink_app = app2.clone();
            let deps = scheduler::Deps {
                executor: &executor,
                store: &service.store,
                registry: &service.registry,
                artifacts: &service.artifacts,
                routing,
                policy_config: safety.policy(),
                cancel,
                sink: Some(Box::new(move |event| {
                    let _ = sink_app.emit("orchestration-event", &event);
                })),
            };
            let task = std::panic::AssertUnwindSafe(scheduler::run_created_task(
                &deps, &session2, &task2, &run2, &request2,
            ));
            let outcome = task.catch_unwind().await;
            if let Ok(mut handles) = service.handles.lock() {
                handles.remove(&run2);
            }
            match outcome {
                Ok(Ok(snapshot)) => service.finalize(&app2, &snapshot).await,
                Ok(Err(message)) => {
                    let message = diagnostics::safe_message(&message);
                    let snapshot = service.ensure_terminal_after_error(&run2, &message);
                    if let Some(snapshot) = snapshot {
                        service.finalize(&app2, &snapshot).await;
                    } else {
                        let _ = app2.emit(
                            "orchestration-run-finished",
                            serde_json::json!({"run_id": run2, "session_id": session2, "state": "failed", "message": message}),
                        );
                    }
                }
                Err(_) => {
                    let msg = "智能调度内部执行异常退出".to_string();
                    let snapshot = service.ensure_terminal_after_error(&run2, &msg);
                    if let Some(snapshot) = snapshot {
                        service.finalize(&app2, &snapshot).await;
                    } else {
                        let _ = app2.emit(
                            "orchestration-run-finished",
                            serde_json::json!({"run_id": run2, "session_id": session2, "state": "failed", "message": msg}),
                        );
                    }
                }
            }
        });
        Ok((task_id, run_id))
    }

    /// 避免 Err/panic 时数据库停在非终态而永久锁死该会话。
    fn ensure_terminal_after_error(&self, run_id: &str, message: &str) -> Option<persistence::RunSnapshot> {
        if let Some((state, rev)) = self.store.run_state(run_id).ok().flatten() {
            if !state.is_terminal() {
                if state == RunState::Cancelling {
                    let _ = self.store.transition(run_id, rev, RunState::Cancelled, "已取消", "run.cancelled", &serde_json::json!({}), "", "");
                } else {
                    let _ = self.store.transition(run_id, rev, RunState::Failed, message, "run.failed", &serde_json::json!({"error": message}), "", "");
                }
            }
        }
        self.store.snapshot(run_id).ok().flatten()
    }

    /// 最终聊天结果只写入一次；各执行者草稿留在任务详情。
    async fn finalize(&self, app: &tauri::AppHandle, snapshot: &persistence::RunSnapshot) {
        // 用户可能在后台协程回读快照前已完成确认。由确认命令交付校验过的正文。
        if snapshot.text_confirmed {
            return;
        }
        self.finalize_with_text(app, snapshot, None).await;
    }

    async fn finalize_with_text(
        &self,
        app: &tauri::AppHandle,
        snapshot: &persistence::RunSnapshot,
        confirmed_text: Option<String>,
    ) {
        let mut text = snapshot.status_message.clone();
        let mut chat_reply: Option<String> = None;
        if snapshot.state == RunState::Succeeded {
            let delivery = confirmed_text.or_else(|| {
                let set = snapshot.final_artifact_set_id.as_deref()?;
                let value = snapshot.artifacts.iter().rev()
                    .find(|a| a["artifact_set_id"].as_str() == Some(set))?;
                let manifest = serde_json::from_value::<contracts::ArtifactManifest>(value.clone()).ok()?;
                artifacts::delivery_text(&self.artifacts.read_snapshot(&manifest).ok()?)
            });
            text = delivery.unwrap_or_else(|| "无法读取已验收的正文，请在任务详情核对交付物。".into());
            chat_reply = Some(text.clone());
        } else if matches!(
            snapshot.state,
            RunState::Blocked | RunState::Failed | RunState::ReviewFailed | RunState::WaitingInput
        ) {
            let reason = if snapshot.status_message.trim().is_empty() {
                "任务未能继续执行"
            } else {
                snapshot.status_message.trim()
            };
            let prefix = match snapshot.state {
                RunState::Blocked => "智能调度受阻",
                RunState::ReviewFailed => "智能调度审核未通过",
                RunState::WaitingInput => "智能调度需要你的补充",
                _ => "智能调度失败",
            };
            let notice = format!("⚠️ {prefix}：{reason}");
            text = notice.clone();
            chat_reply = Some(notice);
        }

        if let Some(reply) = chat_reply {
            let primary_node = snapshot
                .nodes
                .iter()
                .find(|n| n["node_id"].as_str() == Some("integrate"))
                .or_else(|| snapshot.nodes.iter().rev().find(|n| n["kind"].as_str() == Some("work")));
            let agent_id = primary_node
                .and_then(|n| n["assigned_agent_id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let agent_name = primary_node
                .and_then(|n| n["assigned_agent_name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let agent_avatar = primary_node
                .and_then(|n| n["assigned_agent_avatar"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let events = self.store.events_after(&snapshot.run_id, 0).unwrap_or_default();
            let mut trace_lines = Vec::new();
            for event in &events {
                if event.kind == "assessment.completed" {
                    let diff = event.payload["difficulty"].as_str().unwrap_or("-");
                    let risk = event.payload["risk"].as_str().unwrap_or("-");
                    let assignee = event.payload["recommended_agent_name"].as_str().unwrap_or("主助理");
                    let reason = event.payload["recommended_reason"].as_str().unwrap_or("");
                    if reason.is_empty() {
                        trace_lines.push(format!("任务评估：{diff} / {risk} → 派给「{assignee}」执行"));
                    } else {
                        trace_lines.push(format!("任务评估：{diff} / {risk} → 派给「{assignee}」执行（{reason}）"));
                    }
                } else if event.kind == "run.succeeded" && event.payload.get("confirmed_criteria").is_some() {
                    trace_lines.push("用户已核对并确认文本".into());
                } else if event.kind == "review.completed" {
                    let verdict = event.payload["verdict"].as_str().unwrap_or("-");
                    trace_lines.push(format!("独立审核结论：{verdict}"));
                }
            }
            let thinking_summary = (!trace_lines.is_empty()).then(|| trace_lines.join("\n"));

            let state = app.state::<crate::AppState>();
            {
                let db = state.db.lock().await;
                // 等待聊天库期间用户可能已确认、取消或重跑，此时不再插入旧提示。
                if snapshot.state.is_resumable()
                    && self.store.run_state(&snapshot.run_id).ok().flatten()
                        != Some((snapshot.state.clone(), snapshot.state_revision))
                {
                    return;
                }
                let _ = db.save_message_with_agent_in(
                    &snapshot.session_id,
                    "assistant",
                    &reply,
                    thinking_summary.as_deref(),
                    agent_id.as_deref(),
                    agent_name.as_deref(),
                    agent_avatar.as_deref(),
                );
                let _ = db.touch_chat_session(&snapshot.session_id, None, Some(&reply.chars().take(80).collect::<String>()));
            }
            crate::notify_sessions_changed(app);
            crate::emit_ai_for(
                app,
                &snapshot.session_id,
                "sync-chat-message",
                serde_json::json!({
                    "role": "assistant",
                    "content": reply,
                    "thinking": thinking_summary,
                    "orchestration_run_id": snapshot.run_id,
                    "agent": agent_name.as_ref().map(|name| serde_json::json!({
                        "id": agent_id,
                        "name": name,
                        "avatar": agent_avatar,
                    })),
                }),
            );
        }
        let _ = app.emit(
            "orchestration-run-finished",
            serde_json::json!({
                "run_id": snapshot.run_id, "task_id": snapshot.task_id,
                "session_id": snapshot.session_id,
                "state": snapshot.state.as_str(), "text": text,
            }),
        );
    }

    pub fn cancel(&self, app: Option<&tauri::AppHandle>, run_id: &str, expected_revision: u64) -> Result<bool, String> {
        let has_live_handle = self
            .handles
            .lock()
            .map(|h| h.contains_key(run_id))
            .unwrap_or(false);
        let current_state = self.store.run_state(run_id).map_err(|e| e.to_string())?;
        let Some((state, current_rev)) = current_state else {
            return Ok(false);
        };
        if state.is_terminal() || (state != RunState::Cancelling && current_rev != expected_revision) {
            return Ok(false);
        }
        // 挂起事件可先于协程退出到达。此时即使句柄还在，也不会有下一轮执行来完成取消。
        if !has_live_handle || state.is_resumable() {
            let changed = self
                .store
                .transition(run_id, current_rev, RunState::Cancelled, "已取消", "run.cancelled", &serde_json::json!({}), "", "")
                .map_err(|e| e.to_string())?;
            if !changed {
                return Ok(false);
            }
            if has_live_handle {
                self.stop_invocations(run_id);
            }
            if let Some(app) = app {
                let session_id = self
                    .store
                    .snapshot(run_id)
                    .ok()
                    .flatten()
                    .map(|s| s.session_id)
                    .unwrap_or_default();
                let _ = app.emit(
                    "orchestration-run-finished",
                    serde_json::json!({"run_id": run_id, "session_id": session_id, "state": "cancelled", "text": ""}),
                );
            }
            return Ok(true);
        }

        if state != RunState::Cancelling && !self
            .store
            .transition(
                run_id,
                expected_revision,
                RunState::Cancelling,
                "停止中",
                "run.cancelling",
                &serde_json::json!({}),
                "",
                "",
            )
            .map_err(|e| e.to_string())?
        {
            return Ok(false);
        }
        // 先持久化取消意图，再取消请求/工具并终止进程树。
        self.stop_invocations(run_id);
        Ok(true)
    }

    fn stop_invocations(&self, run_id: &str) {
        let pids = self.registry.cancel_run(run_id);
        for pid in pids {
            crate::kill_process_tree(pid);
        }
        if let Ok(handles) = self.handles.lock() {
            if let Some(token) = handles.get(run_id) {
                token.cancel();
            }
        }
    }

    pub fn cancel_session(&self, app: Option<&tauri::AppHandle>, session_id: &str) {
        for _ in 0..3 {
            let Ok(Some(run_id)) = self.store.active_run(session_id) else {
                return;
            };
            let Ok(Some((state, rev))) = self.store.run_state(&run_id) else {
                return;
            };
            if state.is_terminal() {
                return;
            }
            if matches!(self.cancel(app, &run_id, rev), Ok(true)) {
                return;
            }
        }
    }

    pub fn cancel_all(&self, app: Option<&tauri::AppHandle>) {
        let Ok(runs) = self.store.active_runs_all() else {
            return;
        };
        for (run_id, _, mut rev) in runs {
            for _ in 0..3 {
                if matches!(self.cancel(app, &run_id, rev), Ok(true)) {
                    break;
                }
                match self.store.run_state(&run_id) {
                    Ok(Some((state, next_rev))) if !state.is_terminal() => rev = next_rev,
                    _ => break,
                }
            }
        }
    }
}

// ===== Tauri 命令（第 11 节）=====

fn session_start_options(session: &crate::storage::ChatSession, request: &str) -> StartOptions {
    StartOptions {
        model: Some(session.model.clone()).filter(|m| !m.trim().is_empty()),
        effort: Some(session.reasoning_effort.clone()).filter(|e| !e.trim().is_empty()),
        permission: session.permission.clone(),
        mentioned_agents: crate::collaboration::mention_names(request),
    }
}

#[tauri::command]
pub async fn start_orchestrated_task(
    request: String,
    idempotency_key: String,
    session_id: Option<String>,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let session = crate::resolve_chat_session(&state, session_id.as_deref()).await?;
    let options = session_start_options(&session, &request);
    let (task_id, run_id) = state
        .orchestration
        .start_with_options(&app, &session.id, &request, &idempotency_key, options)
        .await?;
    Ok(serde_json::json!({"task_id": task_id, "run_id": run_id, "session_id": session.id}))
}

#[tauri::command]
pub async fn get_orchestrated_run(
    run_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let snapshot = state
        .orchestration
        .store
        .snapshot(&run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "run 不存在".to_string())?;
    serde_json::to_value(snapshot).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_orchestrated_runs(
    session_id: String,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let runs = state
        .orchestration
        .store
        .list_runs(&session_id)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!(runs))
}

#[tauri::command]
pub async fn get_orchestration_events(
    run_id: String,
    after_seq: u64,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let events = state
        .orchestration
        .store
        .events_after(&run_id, after_seq)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(events).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_orchestrated_run(
    run_id: String,
    expected_revision: u64,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<bool, String> {
    state.orchestration.cancel(Some(&app), &run_id, expected_revision)
}

/// 仅重跑受阻或中断任务。旧任务关闭和新任务创建在同一事务内重新校验并提交。
#[tauri::command]
pub async fn resume_orchestrated_run(
    run_id: String,
    expected_revision: u64,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let snapshot = state
        .orchestration
        .store
        .snapshot(&run_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "run 不存在".to_string())?;
    if snapshot.state_revision != expected_revision {
        return Err("任务状态已变化，请刷新后核对当前任务".into());
    }
    if !matches!(snapshot.state, RunState::Blocked | RunState::Interrupted) {
        return Err("仅受阻或中断的任务可重新执行".into());
    }
    let session = crate::resolve_chat_session(&state, Some(&snapshot.session_id)).await?;
    let options = session_start_options(&session, &snapshot.original_request);
    let key = format!("resume-{run_id}");
    let (task_id, new_run) = state
        .orchestration
        .start_checked(
            &app,
            &session.id,
            &snapshot.original_request,
            &key,
            options,
            Some((&run_id, expected_revision)),
        )
        .await?;
    Ok(serde_json::json!({"task_id": task_id, "run_id": new_run, "previous_run_id": run_id}))
}

/// 需求版本事务递增，停止整个旧版本运行，新版本重新验收。
#[tauri::command]
pub async fn amend_orchestrated_task(
    task_id: String,
    expected_revision: u32,
    change: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let next = state
        .orchestration
        .store
        .amend_task(&task_id, expected_revision, &change)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "task 不存在或 revision 过期".to_string())?;
    let session_id = state
        .orchestration
        .store
        .task_session_id(&task_id)
        .ok()
        .flatten()
        .unwrap_or_default();
    let active = state
        .orchestration
        .store
        .list_runs(&session_id)
        .unwrap_or_default();
    for run in active {
        if run["task_id"].as_str() == Some(task_id.as_str()) {
            let run_id = run["run_id"].as_str().unwrap_or_default();
            let rev = run["state_revision"].as_u64().unwrap_or(0);
            let _ = state.orchestration.cancel(Some(&app), run_id, rev);
        }
    }
    Ok(serde_json::json!({"task_revision": next}))
}

#[tauri::command]
pub async fn answer_orchestration_interaction(
    interaction_id: String,
    answer: String,
) -> Result<serde_json::Value, String> {
    // MVP 澄清走 amend（补充要求）；独立交互恢复在 P4 开放。
    let _ = (interaction_id, answer);
    Err("当前版本请通过补充要求（amend）回应澄清；交互恢复在后续阶段开放".into())
}

/// 仅确认当前预览的文本，不重启调度、不授予文件权限。
#[tauri::command]
pub async fn confirm_orchestration_text(
    run_id: String,
    expected_revision: u64,
    artifact_set_id: String,
    artifact_revision: u32,
    artifact_hash: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<(), String> {
    let service = &state.orchestration;
    let text = service.store.confirm_text(
        &service.artifacts, &run_id, expected_revision, &artifact_set_id, artifact_revision, &artifact_hash,
    ).map_err(|e| diagnostics::safe_message(&e))?;
    if let Ok(Some(event)) = service.store.latest_event(&run_id) {
        let _ = app.emit("orchestration-event", &event);
    }
    let snapshot = service.store.snapshot(&run_id).map_err(|e| e.to_string())?
        .ok_or("任务已不存在")?;
    service.finalize_with_text(&app, &snapshot, Some(text)).await;
    Ok(())
}

#[tauri::command]
pub async fn get_orchestration_artifact(
    artifact_set_id: String,
    revision: u32,
    state: tauri::State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let conn = persistence::open(state.orchestration.store.path()).map_err(|e| e.to_string())?;
    let manifest_json: String = conn
        .query_row(
            "SELECT manifest_json FROM orchestration_artifacts WHERE artifact_set_id = ?1 AND revision = ?2",
            rusqlite::params![artifact_set_id, revision],
            |row| row.get(0),
        )
        .map_err(|_| "产物版本不存在".to_string())?;
    let manifest: contracts::ArtifactManifest =
        serde_json::from_str(&manifest_json).map_err(|e| e.to_string())?;
    let items = state
        .orchestration
        .artifacts
        .read_snapshot(&manifest)
        .map_err(|e| e.to_string())?;
    let delivery_text = artifacts::delivery_text(&items);
    Ok(serde_json::json!({"manifest": manifest, "delivery_text": delivery_text, "items": items.into_iter().map(|(id, content)| serde_json::json!({"id": id, "content": content})).collect::<Vec<_>>()}))
}

#[tauri::command]
pub async fn get_orchestration_mode(
    state: tauri::State<'_, crate::AppState>,
) -> Result<String, String> {
    let db = state.db.lock().await;
    Ok(db
        .get_setting("orchestration_mode")
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| MODE_DIRECT.to_string()))
}

#[tauri::command]
pub async fn set_orchestration_mode(
    mode: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<String, String> {
    if !matches!(mode.as_str(), MODE_DIRECT | MODE_COLLABORATIVE | MODE_ADAPTIVE) {
        return Err("未知组织方式".into());
    }
    let db = state.db.lock().await;
    db.save_setting("orchestration_mode", &mode).map_err(|e| e.to_string())?;
    drop(db);
    let _ = app.emit("orchestration-mode-changed", &mode);
    Ok(mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_review_backend_respects_main_and_availability() {
        assert_eq!(select_review_backend("direct_api", true, true), "direct_api");
        assert_eq!(select_review_backend("claude_code", true, true), "claude_code");
        assert_eq!(select_review_backend("codex", true, true), "direct_api");
        assert_eq!(select_review_backend("codex", false, true), "claude_code");
        assert_eq!(select_review_backend("direct_api", false, true), "claude_code");
        assert_eq!(select_review_backend("claude_code", true, false), "direct_api");
        assert_eq!(select_review_backend("codex", false, false), "");
    }

    #[test]
    fn pick_safe_workspace_avoids_system_and_exe_dirs_and_prefers_git_root() {
        let fb = Path::new(r"D:\app-data\orchestration-workspace");
        // 受保护目录（Program Files / Windows / ProgramData）强制落到 fallback
        assert_eq!(
            pick_safe_workspace(Some(Path::new(r"C:\Program Files\AI Pet")), None, Some(fb)),
            fb
        );
        assert_eq!(
            pick_safe_workspace(Some(Path::new(r"C:\Windows\System32")), None, Some(fb)),
            fb
        );
        assert_eq!(
            pick_safe_workspace(Some(Path::new(r"C:\ProgramData\Pet")), None, Some(fb)),
            fb
        );

        // 非 Git 仓库且等于 exe_dir 时也避开安装目录
        let base = std::env::temp_dir().join(format!("orch-safe-ws-{}", uuid::Uuid::new_v4().simple()));
        let exe_dir = base.join("bin");
        let work_dir = base.join("user-proj");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        assert_eq!(
            pick_safe_workspace(Some(&exe_dir), Some(&exe_dir), Some(fb)),
            fb
        );
        assert_eq!(
            pick_safe_workspace(Some(&work_dir), Some(&exe_dir), Some(fb)),
            work_dir
        );

        // Git 仓库子目录自动收敛到仓库根
        let git_cmd = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&work_dir)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git_cmd(&["init", "-q"]).status.success());
        let sub = work_dir.join("src-tauri");
        std::fs::create_dir_all(&sub).unwrap();
        let resolved = pick_safe_workspace(Some(&sub), Some(&exe_dir), Some(fb));
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&work_dir).unwrap()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
