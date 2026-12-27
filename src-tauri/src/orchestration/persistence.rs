//! SQLite 持久化（第 11 节）：独立短连接、短事务、幂等迁移。
//! 模型运行期间不持有数据库锁；状态与对应事件同一事务写入，revision 比较更新。

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::contracts::{NodeState, OrchestrationEvent, RunState};

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// 毫秒时间戳：调用耗时与阶段计时使用；秒列保留兼容旧库与旧客户端。
pub fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// 角色调用预算（改进方案 11.2）：L0=4、L1=8、L2=20、L3=32；未知难度不估算。
fn invocation_budget(difficulty: &str) -> Option<u32> {
    match difficulty {
        "L0" => Some(4),
        "L1" => Some(8),
        "L2" => Some(20),
        "L3" => Some(32),
        _ => None,
    }
}

/// 已知可操作原因码（与前端 REASON_CODE_MESSAGES / PLAN_REASON_LABELS 对应）。
/// 部分终端事件历史上把原因码写在 `reason` 字段；仅当取值命中该白名单时才作为 reason_code 读取，
/// 避免把自由文本 reason（如取消说明、隔离错误）误当原因码。
const KNOWN_REASON_CODES: &[&str] = &[
    "review_invalid",
    "read_only_backend_unavailable",
    "external_action_requires_review",
    "draft_only_not_applied",
    "budget_exhausted",
    "assessment_invalid",
    "assessment_failed",
    "assessment_transient",
    "review_unavailable",
    "workspace_isolation_failed",
    "workspace_merge_failed",
    "plan_repaired",
    "unknown_dependency",
    "user_confirmation_required",
    "evidence_insufficient",
    "success_predicate_unmet",
    "write_scope_missing",
    "non_git_workspace",
    "backend_cannot_isolate_workspace",
];

/// 从事件 payload 读取原因码：优先 `reason_code`；兼容 `reason` 中承载的已知原因码。
fn event_reason_code(payload: &serde_json::Value) -> Option<&str> {
    if let Some(code) = payload.get("reason_code").and_then(|v| v.as_str()).filter(|code| !code.is_empty()) {
        return Some(code);
    }
    payload
        .get("reason")
        .and_then(|v| v.as_str())
        .filter(|code| KNOWN_REASON_CODES.contains(code))
}

/// `orchestration_invocations` 相对最早版本新增的列：旧表缺列时逐列 ALTER。
/// 默认值保证旧记录迁移后可直接读取（attempts_used=1、tool_execution_started=0）。
const INVOCATION_ADDED_COLUMNS: &[(&str, &str)] = &[
    ("started_at_ms", "INTEGER"),
    ("finished_at_ms", "INTEGER"),
    ("error_kind", "TEXT"),
    ("status_code", "INTEGER"),
    ("attempts_used", "INTEGER NOT NULL DEFAULT 1"),
    ("tool_execution_started", "INTEGER NOT NULL DEFAULT 0"),
    ("retry_after_ms", "INTEGER"),
];

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    Ok(conn)
}

/// 幂等建表。唯一约束：(node_id,attempt)、(run_id,seq)、idempotency_key、
/// 每 session 最多一个活跃 adaptive run（部分唯一索引）。
pub fn ensure_schema(path: &Path) -> rusqlite::Result<()> {
    let conn = open(path)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS orchestration_tasks (
            task_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            original_request TEXT NOT NULL,
            current_revision INTEGER NOT NULL DEFAULT 1,
            idempotency_key TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_task_revisions (
            task_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            change_text TEXT NOT NULL,
            acceptance_json TEXT NOT NULL DEFAULT '[]',
            input_hash TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            PRIMARY KEY (task_id, revision)
        );
        CREATE TABLE IF NOT EXISTS orchestration_runs (
            run_id TEXT PRIMARY KEY,
            task_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            state TEXT NOT NULL,
            state_revision INTEGER NOT NULL DEFAULT 1,
            task_revision INTEGER NOT NULL DEFAULT 1,
            policy_json TEXT,
            usage_stats_json TEXT NOT NULL DEFAULT '{}',
            final_artifact_set_id TEXT,
            status_message TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS orchestration_one_active_run
            ON orchestration_runs(session_id)
            WHERE state NOT IN ('succeeded','failed','review_failed','cancelled');
        CREATE TABLE IF NOT EXISTS orchestration_nodes (
            node_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            plan_version INTEGER NOT NULL DEFAULT 1,
            spec_json TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending',
            assigned_agent_id TEXT NOT NULL DEFAULT '',
            attempts INTEGER NOT NULL DEFAULT 0,
            rework_round INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (run_id, node_id)
        );
        CREATE TABLE IF NOT EXISTS orchestration_invocations (
            invocation_id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            attempt INTEGER NOT NULL,
            role_kind TEXT NOT NULL,
            config_json TEXT NOT NULL DEFAULT '{}',
            backend TEXT NOT NULL DEFAULT '',
            started_at INTEGER NOT NULL,
            finished_at INTEGER,
            usage_json TEXT NOT NULL DEFAULT '{}',
            error TEXT,
            started_at_ms INTEGER,
            finished_at_ms INTEGER,
            error_kind TEXT,
            status_code INTEGER,
            attempts_used INTEGER NOT NULL DEFAULT 1,
            tool_execution_started INTEGER NOT NULL DEFAULT 0,
            retry_after_ms INTEGER,
            UNIQUE (run_id, node_id, attempt)
        );
        CREATE TABLE IF NOT EXISTS orchestration_artifacts (
            artifact_set_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            run_id TEXT NOT NULL,
            task_revision INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            manifest_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (artifact_set_id, revision)
        );
        CREATE TABLE IF NOT EXISTS orchestration_evidence (
            evidence_id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL,
            source_invocation_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            summary TEXT NOT NULL,
            cwd TEXT NOT NULL DEFAULT '',
            command_key TEXT NOT NULL DEFAULT '',
            exit_code INTEGER,
            artifact_refs_json TEXT NOT NULL DEFAULT '[]',
            log_ref TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_reviews (
            review_id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL,
            reviewer_invocation_id TEXT NOT NULL,
            task_revision INTEGER NOT NULL,
            artifact_set_id TEXT NOT NULL,
            artifact_revision INTEGER NOT NULL,
            artifact_hash TEXT NOT NULL,
            verdict TEXT NOT NULL,
            report_json TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_events (
            run_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            event_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            node_id TEXT NOT NULL DEFAULT '',
            invocation_id TEXT NOT NULL DEFAULT '',
            attempt INTEGER NOT NULL DEFAULT 0,
            state_revision INTEGER NOT NULL,
            kind TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (run_id, seq)
        );
        CREATE TABLE IF NOT EXISTS orchestration_operations (
            operation_id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL,
            node_id TEXT NOT NULL,
            idempotency_key TEXT NOT NULL DEFAULT '',
            action_json TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'initiated',
            result_json TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;
    // 既有记录没有原始命令身份，保留空值，禁止据旧展示摘要合并重跑记录。
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('orchestration_evidence') WHERE name = 'command_key')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        conn.execute_batch("ALTER TABLE orchestration_evidence ADD COLUMN command_key TEXT NOT NULL DEFAULT '';")?;
    }
    // 中间版本曾用 budget_used_json 列名；幂等改名，不丢统计。
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(orchestration_runs)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.iter().any(|c| c == "budget_used_json") && !columns.iter().any(|c| c == "usage_stats_json") {
        conn.execute_batch("ALTER TABLE orchestration_runs RENAME COLUMN budget_used_json TO usage_stats_json;")?;
    }
    // 早期表把 UNIQUE 建在 (node_id, attempt) 而非 (run_id, node_id, attempt)，导致跨 run 冲突；幂等重建。
    let inv_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'orchestration_invocations'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if inv_sql.as_deref().is_some_and(|sql| {
        !sql.to_ascii_lowercase()
            .replace([' ', '\n', '\r', '\t'], "")
            .contains("unique(run_id,node_id,attempt)")
    }) {
        let old_columns: Vec<String> = conn
            .prepare("PRAGMA table_info(orchestration_invocations)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let known_columns = [
            "invocation_id",
            "run_id",
            "node_id",
            "attempt",
            "role_kind",
            "config_json",
            "backend",
            "started_at",
            "finished_at",
            "usage_json",
            "error",
            "started_at_ms",
            "finished_at_ms",
            "error_kind",
            "status_code",
            "attempts_used",
            "tool_execution_started",
            "retry_after_ms",
        ];
        let copy_columns: Vec<&str> = known_columns
            .iter()
            .copied()
            .filter(|column| old_columns.iter().any(|old| old == column))
            .collect();
        let column_list = copy_columns.join(", ");
        // 旧表必然包含基础列；若结构异常则返回 SQL 错误，不静默丢数据。
        let rebuild_sql = format!(
            "BEGIN IMMEDIATE;
             ALTER TABLE orchestration_invocations RENAME TO orchestration_invocations_old;
             CREATE TABLE orchestration_invocations (
                 invocation_id TEXT PRIMARY KEY,
                 run_id TEXT NOT NULL,
                 node_id TEXT NOT NULL,
                 attempt INTEGER NOT NULL,
                 role_kind TEXT NOT NULL,
                 config_json TEXT NOT NULL DEFAULT '{{}}',
                 backend TEXT NOT NULL DEFAULT '',
                 started_at INTEGER NOT NULL,
                 finished_at INTEGER,
                 usage_json TEXT NOT NULL DEFAULT '{{}}',
                 error TEXT,
                 started_at_ms INTEGER,
                 finished_at_ms INTEGER,
                 error_kind TEXT,
                 status_code INTEGER,
                 attempts_used INTEGER NOT NULL DEFAULT 1,
                 tool_execution_started INTEGER NOT NULL DEFAULT 0,
                 retry_after_ms INTEGER,
                 UNIQUE (run_id, node_id, attempt)
             );
             INSERT OR IGNORE INTO orchestration_invocations ({column_list})
             SELECT {column_list} FROM orchestration_invocations_old;
             DROP TABLE orchestration_invocations_old;
             COMMIT;",
        );
        conn.execute_batch(&rebuild_sql)?;
    }
    // 增量迁移：表已存在但缺少新列时逐列 ALTER；重复执行幂等。
    let inv_columns: Vec<String> = conn
        .prepare("PRAGMA table_info(orchestration_invocations)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (column, ddl) in INVOCATION_ADDED_COLUMNS {
        if inv_columns.iter().any(|existing| existing == column) {
            continue;
        }
        let alter = format!("ALTER TABLE orchestration_invocations ADD COLUMN {column} {ddl};");
        if let Err(err) = conn.execute_batch(&alter) {
            // 另一连接并发迁移时后到者可能遇到 duplicate column；视为已完成。
            if !err.to_string().to_ascii_lowercase().contains("duplicate column") {
                return Err(err);
            }
        }
    }
    // 旧记录只有秒级时间：毫秒列缺省时由秒列换算一次，之后以真实毫秒为准。
    // 这样旧任务的调用记录在详情页仍能显示耗时，旧表升级后可立即读写新列。
    conn.execute_batch(
        "UPDATE orchestration_invocations
            SET started_at_ms = started_at * 1000
          WHERE started_at_ms IS NULL AND started_at IS NOT NULL;
         UPDATE orchestration_invocations
            SET finished_at_ms = finished_at * 1000
          WHERE finished_at_ms IS NULL AND finished_at IS NOT NULL;",
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub task_id: String,
    pub session_id: String,
    pub original_request: String,
    pub task_revision: u32,
    pub run_id: String,
    pub state: RunState,
    pub state_revision: u64,
    pub policy: Option<serde_json::Value>,
    pub usage_stats: serde_json::Value,
    pub final_artifact_set_id: Option<String>,
    pub status_message: String,
    pub nodes: Vec<serde_json::Value>,
    pub artifacts: Vec<serde_json::Value>,
    pub reviews: Vec<serde_json::Value>,
    pub latest_seq: u64,
    /// 确认命令持有已经验过的正文，后台协程不能再次交付。
    #[serde(skip)]
    pub(super) text_confirmed: bool,
    /// 最近一条 `plan.completed` 事件的 payload（决策、原因码、计划节点等）。
    #[serde(default)]
    pub plan: Option<serde_json::Value>,
    /// 最近一条带 `reason_code` 字段的事件 payload（计划回退、受阻、审核无效等）。
    #[serde(default)]
    pub reason_code: Option<String>,
    /// 按 policy.difficulty（L0=4/L1=8/L2=20/L3=32）减 usage_stats.agent_invocations 的剩余调用预算；未知难度为 None。
    #[serde(default)]
    pub remaining_invocations: Option<u32>,
    /// 该 run 的调用记录（毫秒时间、耗时、错误分类/状态码、尝试次数、工具执行标记、重试等待等）。
    #[serde(default)]
    pub invocations: Vec<serde_json::Value>,
}

pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn conn(&self) -> rusqlite::Result<Connection> {
        open(&self.path)
    }

    /// 创建 task+run；idempotency_key 冲突时返回已有 run，不产生重复 run。
    /// 若会话存在挂起的可恢复 run（blocked/waiting_input/interrupted），先在同事务内关停为 cancelled，
    /// 避免会话永久锁死；仅当存在真正进行中的 run 时拒绝并发启动。
    pub fn create_run(
        &self,
        session_id: &str,
        request: &str,
        idempotency_key: &str,
    ) -> rusqlite::Result<(String, String, bool)> {
        self.create_run_checked(session_id, request, idempotency_key, None)
    }

    /// 重新执行必须命中用户看到的那次挂起运行。先取得写事务，再核对版本并原子替换。
    pub(super) fn create_run_checked(
        &self,
        session_id: &str,
        request: &str,
        idempotency_key: &str,
        restart: Option<(&str, u64)>,
    ) -> rusqlite::Result<(String, String, bool)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stale = || rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some("任务状态或需求版本已变化，请刷新后核对当前任务".into()),
        );
        if let Some(existing) = tx
            .query_row(
                "SELECT r.run_id, r.task_id, r.session_id = ?2 AND t.original_request = ?3 FROM orchestration_runs r
                 JOIN orchestration_tasks t ON t.task_id = r.task_id
                 WHERE t.idempotency_key = ?1",
                params![idempotency_key, session_id, request],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?)),
            )
            .optional()?
        {
            if restart.is_some() || !existing.2 {
                return Err(stale());
            }
            return Ok((existing.1, existing.0, false));
        }
        let active: Option<(String, String, u64, String)> = tx
            .query_row(
                "SELECT run_id, state, state_revision, task_id FROM orchestration_runs
                 WHERE session_id = ?1 AND state NOT IN ('succeeded','failed','review_failed','cancelled')",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((expected_id, expected_revision)) = restart {
            let Some((id, state, revision, _)) = &active else {
                return Err(stale());
            };
            if id.as_str() != expected_id || *revision != expected_revision
                || !matches!(RunState::parse(state), Some(RunState::Blocked | RunState::Interrupted))
            {
                return Err(stale());
            }
        }
        let now = unix_now();
        let task_id = new_id("task");
        let run_id = new_id("run");
        let mut created_payload = serde_json::json!({ "request": request });
        if let Some((old_run_id, state_str, old_rev, old_task_id)) = active {
            let is_resumable = RunState::parse(&state_str).is_some_and(|s| s.is_resumable());
            if !is_resumable {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                    Some("该会话已有进行中的智能调度任务，请先完成或停止".into()),
                ));
            }
            let next_rev = old_rev + 1;
            let (status, payload) = if restart.is_some() {
                created_payload["previous_run_id"] = serde_json::json!(old_run_id);
                ("已按原需求重新执行", serde_json::json!({"resumed_into": run_id}))
            } else {
                ("已开启新任务，旧挂起任务已关闭", serde_json::json!({"reason": "superseded_by_new_task"}))
            };
            let changed = tx.execute(
                "UPDATE orchestration_runs
                 SET state = 'cancelled', state_revision = ?1, status_message = ?2, updated_at = ?3
                 WHERE run_id = ?4 AND state_revision = ?5
                   AND (?6 = 0 OR EXISTS (
                       SELECT 1 FROM orchestration_tasks t WHERE t.task_id = orchestration_runs.task_id
                         AND t.current_revision = orchestration_runs.task_revision
                         AND t.session_id = ?7 AND t.original_request = ?8
                   ))",
                params![next_rev, status, now, old_run_id, old_rev, restart.is_some(), session_id, request],
            )?;
            if changed != 1 {
                return Err(stale());
            }
            append_event_tx(
                &tx,
                &old_run_id,
                session_id,
                &old_task_id,
                "",
                "",
                0,
                next_rev,
                "run.cancelled",
                &payload,
            )?;
        }
        tx.execute(
            "INSERT INTO orchestration_tasks (task_id, session_id, original_request, current_revision, idempotency_key, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?5)",
            params![task_id, session_id, request, idempotency_key, now],
        )?;
        tx.execute(
            "INSERT INTO orchestration_task_revisions (task_id, revision, change_text, created_at) VALUES (?1, 1, ?2, ?3)",
            params![task_id, request, now],
        )?;
        tx.execute(
            "INSERT INTO orchestration_runs (run_id, task_id, session_id, state, state_revision, task_revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'queued', 1, 1, ?4, ?4)",
            params![run_id, task_id, session_id, now],
        )?;
        append_event_tx(
            &tx,
            &run_id,
            session_id,
            &task_id,
            "",
            "",
            0,
            1,
            "run.created",
            &created_payload,
        )?;
        tx.commit()?;
        Ok((task_id, run_id, true))
    }

    /// revision 比较的状态更新；状态与事件同一事务。返回 false 表示 revision 过期。
    pub fn transition(
        &self,
        run_id: &str,
        expected_revision: u64,
        new_state: RunState,
        status_message: &str,
        event_kind: &str,
        event_payload: &serde_json::Value,
        node_id: &str,
        invocation_id: &str,
    ) -> rusqlite::Result<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, u64, String, String)> = tx
            .query_row(
                "SELECT state, state_revision, session_id, task_id FROM orchestration_runs WHERE run_id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((state, revision, session_id, task_id)) = current else {
            return Ok(false);
        };
        if revision != expected_revision {
            return Ok(false);
        }
        if RunState::parse(&state).is_some_and(|s| s.is_terminal()) {
            return Ok(false);
        }
        let next_revision = revision + 1;
        let final_set = (new_state == RunState::Succeeded)
            .then(|| event_payload["artifact_set_id"].as_str()).flatten();
        let changed = tx.execute(
            "UPDATE orchestration_runs SET state = ?1, state_revision = ?2, status_message = ?3,
                    updated_at = ?4, final_artifact_set_id = ?6
             WHERE run_id = ?5 AND state_revision = ?7
               AND (?1 != 'succeeded' OR (state != 'waiting_input' AND task_revision =
                    (SELECT current_revision FROM orchestration_tasks WHERE task_id = ?8)))",
            params![new_state.as_str(), next_revision, super::diagnostics::safe_message(status_message),
                unix_now(), run_id, final_set, expected_revision, task_id],
        )?;
        if changed != 1 {
            return Ok(false);
        }
        append_event_tx(
            &tx,
            run_id,
            &session_id,
            &task_id,
            node_id,
            invocation_id,
            0,
            next_revision,
            event_kind,
            event_payload,
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn set_policy(&self, run_id: &str, policy: &serde_json::Value, task_revision: u32) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE orchestration_runs SET policy_json = ?1, task_revision = ?2, updated_at = ?3 WHERE run_id = ?4",
            params![policy.to_string(), task_revision, unix_now(), run_id],
        )?;
        Ok(())
    }

    /// 只接收本轮已通过自动检查且无待应用文件的文本。返回已校验的正文，
    /// 调用方直接交付这份内容，避免确认后再次读盘拿到另一份文件。
    pub fn confirm_text(
        &self,
        artifacts: &super::artifacts::ArtifactStore,
        run_id: &str,
        expected_revision: u64,
        artifact_set_id: &str,
        artifact_revision: u32,
        artifact_hash: &str,
    ) -> Result<String, String> {
        use super::artifacts::{delivery_text, sha256_hex};
        use super::contracts::{ArtifactManifest, ReviewReport, ReviewVerdict};
        const STALE: &str = "待确认的任务或产物已变化，请刷新详情后重新核对";
        let db_error = |e: rusqlite::Error| e.to_string();
        let mut conn = self.conn().map_err(db_error)?;
        // 先排队拿到写事务再核对版本，避免其他会话写入导致读快照无法升级。
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(db_error)?;
        let (session, task, version, force_review, payload, manifest): (String, String, u32, bool, String, String) = tx
            .query_row(
                "SELECT r.session_id, r.task_id, r.task_revision, json_extract(r.policy_json, '$.force_review'),
                        e.payload_json, a.manifest_json
                 FROM orchestration_runs r
                 JOIN orchestration_tasks t ON t.task_id = r.task_id AND t.current_revision = r.task_revision
                 JOIN orchestration_events e ON e.run_id = r.run_id AND e.state_revision = r.state_revision
                 JOIN orchestration_artifacts a ON a.run_id = r.run_id AND a.task_revision = r.task_revision
                 WHERE r.run_id = ?1 AND r.state = 'waiting_input' AND r.state_revision = ?2
                   AND e.kind = 'run.waiting_input'
                   AND e.seq = (SELECT MAX(seq) FROM orchestration_events WHERE run_id = ?1)
                   AND a.artifact_set_id = ?3 AND a.revision = ?4 AND a.content_hash = ?5
                   AND a.revision = (SELECT MAX(revision) FROM orchestration_artifacts WHERE run_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM orchestration_events WHERE run_id = ?1
                       AND kind IN ('workspace.drafts_retained','workspace.merged'))",
                params![run_id, expected_revision, artifact_set_id, artifact_revision, artifact_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            ).optional().map_err(db_error)?.ok_or(STALE)?;
        let pending: serde_json::Value = serde_json::from_str(&payload).map_err(|_| STALE)?;
        let manifest: ArtifactManifest = serde_json::from_str(&manifest).map_err(|_| STALE)?;
        let criteria = pending["criteria"].as_array().filter(|ids| !ids.is_empty()).ok_or(STALE)?;
        if pending["reason_code"] != "user_confirmation_required" || pending["text_only"] != true
            || pending["task_revision"] != version || manifest.task_revision != version
            || pending["artifact_set_id"] != artifact_set_id || manifest.artifact_set_id != artifact_set_id
            || pending["artifact_revision"] != artifact_revision || manifest.revision != artifact_revision
            || pending["artifact_hash"] != artifact_hash || manifest.content_hash != artifact_hash
        {
            return Err(STALE.into());
        }
        let review: Option<(String, u32)> = tx.query_row(
            "SELECT report_json, artifact_revision FROM orchestration_reviews
             WHERE run_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [run_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().map_err(db_error)?;
        match review {
            None if !force_review && pending["review_hash"].is_null() => {}
            Some((raw, rev)) => {
                let report: ReviewReport = serde_json::from_str(&raw).map_err(|_| STALE)?;
                if pending["review_hash"] != sha256_hex(raw.as_bytes()) || rev != artifact_revision
                    || report.task_revision != version || report.artifact_set_id != artifact_set_id
                    || report.artifact_hash != artifact_hash || report.verdict != ReviewVerdict::Pass
                    || !report.blocking_issues().is_empty()
                {
                    return Err(STALE.into());
                }
            }
            _ => return Err(STALE.into()),
        }
        let text = delivery_text(&artifacts.read_snapshot(&manifest)?).ok_or("没有可确认的文本")?;
        let changed = tx.execute(
            "UPDATE orchestration_runs SET state = 'succeeded', state_revision = state_revision + 1,
                    status_message = '已确认文本，验收通过', final_artifact_set_id = ?3, updated_at = ?4
             WHERE run_id = ?1 AND state = 'waiting_input' AND state_revision = ?2",
            params![run_id, expected_revision, artifact_set_id, unix_now()],
        ).map_err(db_error)?;
        if changed != 1 {
            return Err(STALE.into());
        }
        append_event_tx(
            &tx, run_id, &session, &task, "", "", 0, expected_revision + 1, "run.succeeded",
            &serde_json::json!({"confirmed_criteria": criteria, "artifact_set_id": artifact_set_id,
                "artifact_hash": artifact_hash, "revision": artifact_revision, "task_revision": version}),
        ).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(text)
    }

    /// 不加载整个运行快照，预算核算只读取已登记的调用数。
    pub fn used_invocations(&self, run_id: &str) -> rusqlite::Result<u32> {
        self.conn()?.query_row(
            "SELECT coalesce(json_extract(usage_stats_json, '$.agent_invocations'), 0)
             FROM orchestration_runs WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
    }

    pub fn add_usage_stats(&self, run_id: &str, invocations: u32, tool_calls: u64) -> rusqlite::Result<()> {
        self.conn()?.execute(
            "UPDATE orchestration_runs
             SET usage_stats_json = json_set(usage_stats_json,
                 '$.agent_invocations', coalesce(json_extract(usage_stats_json, '$.agent_invocations'), 0) + ?1,
                 '$.tool_calls', coalesce(json_extract(usage_stats_json, '$.tool_calls'), 0) + ?2),
                 updated_at = ?3 WHERE run_id = ?4",
            params![invocations, tool_calls, unix_now(), run_id],
        )?;
        Ok(())
    }

    pub fn upsert_node(&self, run_id: &str, spec: &serde_json::Value, state: NodeState) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        let node_id = spec["node_id"].as_str().unwrap_or_default();
        let kind = spec["kind"].as_str().unwrap_or_default();
        let assigned_agent_id = spec["assigned_agent_id"].as_str().unwrap_or_default();
        conn.execute(
            "INSERT INTO orchestration_nodes (node_id, run_id, kind, spec_json, state, assigned_agent_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(run_id, node_id) DO UPDATE SET spec_json = excluded.spec_json, state = excluded.state, assigned_agent_id = excluded.assigned_agent_id, updated_at = excluded.updated_at",
            params![node_id, run_id, kind, spec.to_string(), state.as_str(), assigned_agent_id, unix_now()],
        )?;
        Ok(())
    }

    pub fn set_node_state(&self, run_id: &str, node_id: &str, state: NodeState) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE orchestration_nodes SET state = ?1, updated_at = ?2 WHERE run_id = ?3 AND node_id = ?4",
            params![state.as_str(), unix_now(), run_id, node_id],
        )?;
        Ok(())
    }

    pub fn next_attempt(&self, run_id: &str, node_id: &str) -> rusqlite::Result<u32> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE orchestration_nodes SET attempts = attempts + 1, updated_at = ?1 WHERE run_id = ?2 AND node_id = ?3",
            params![unix_now(), run_id, node_id],
        )?;
        let attempts: u32 = conn.query_row(
            "SELECT attempts FROM orchestration_nodes WHERE run_id = ?1 AND node_id = ?2",
            params![run_id, node_id],
            |row| row.get(0),
        )?;
        Ok(attempts)
    }

    pub fn set_rework_round(&self, run_id: &str, node_id: &str, round: u32) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE orchestration_nodes SET rework_round = ?1, updated_at = ?2 WHERE run_id = ?3 AND node_id = ?4",
            params![round, unix_now(), run_id, node_id],
        )?;
        Ok(())
    }

    /// 调度入口。原子检查剩余额度、计入本次调用并登记，插入失败则回滚用量。
    #[allow(clippy::too_many_arguments)]
    pub fn try_begin_invocation(
        &self,
        invocation_id: &str,
        run_id: &str,
        node_id: &str,
        attempt: u32,
        role_kind: &str,
        backend: &str,
        config: &serde_json::Value,
        limit: u32,
    ) -> rusqlite::Result<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE orchestration_runs
             SET usage_stats_json = json_set(usage_stats_json,
                 '$.agent_invocations', coalesce(json_extract(usage_stats_json, '$.agent_invocations'), 0) + 1),
                 updated_at = ?1
             WHERE run_id = ?2 AND coalesce(json_extract(usage_stats_json, '$.agent_invocations'), 0) < ?3
               AND state NOT IN ('cancelled','cancelling','succeeded','failed','review_failed','blocked','waiting_input','interrupted')",
            params![unix_now(), run_id, limit],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        Self::insert_invocation(&tx, invocation_id, run_id, node_id, attempt, role_kind, backend, config)?;
        tx.commit()?;
        Ok(true)
    }

    /// 兼容仅补录历史调用的路径，不变更既有预算。
    #[allow(clippy::too_many_arguments)]
    pub fn begin_invocation(
        &self,
        invocation_id: &str,
        run_id: &str,
        node_id: &str,
        attempt: u32,
        role_kind: &str,
        backend: &str,
        config: &serde_json::Value,
    ) -> rusqlite::Result<()> {
        Self::insert_invocation(&self.conn()?, invocation_id, run_id, node_id, attempt, role_kind, backend, config)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_invocation(
        conn: &Connection,
        invocation_id: &str,
        run_id: &str,
        node_id: &str,
        attempt: u32,
        role_kind: &str,
        backend: &str,
        config: &serde_json::Value,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO orchestration_invocations
                (invocation_id, run_id, node_id, attempt, role_kind, config_json, backend, started_at, started_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![invocation_id, run_id, node_id, attempt, role_kind, config.to_string(), backend, unix_now(), unix_now_ms()],
        )?;
        Ok(())
    }

    /// 调用统一收尾：写结束时间（秒 + 毫秒）、用量、错误摘要、错误分类、状态码、已用尝试数、
    /// 是否已开始工具执行以及服务端建议的重试等待；所有退出路径（成功/失败/取消/超时）都调用它。
    #[allow(clippy::too_many_arguments)]
    pub fn finish_invocation_ex(
        &self,
        invocation_id: &str,
        usage: &serde_json::Value,
        error: Option<&str>,
        error_kind: Option<&str>,
        status_code: Option<u16>,
        attempts_used: u32,
        tool_execution_started: bool,
        retry_after_ms: Option<u64>,
    ) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        let now = unix_now();
        conn.execute(
            "UPDATE orchestration_invocations
                SET finished_at = ?1, finished_at_ms = ?2, usage_json = ?3, error = ?4,
                    error_kind = ?5, status_code = ?6, attempts_used = ?7,
                    tool_execution_started = ?8, retry_after_ms = ?9
              WHERE invocation_id = ?10",
            params![
                now,
                unix_now_ms(),
                usage.to_string(),
                error.map(super::diagnostics::safe_message),
                error_kind,
                status_code.map(i64::from),
                i64::from(attempts_used),
                if tool_execution_started { 1i64 } else { 0i64 },
                retry_after_ms.map(|value| value.min(i64::MAX as u64) as i64),
                invocation_id
            ],
        )?;
        Ok(())
    }

    /// 兼容旧调用方：内部转 `begin_invocation`。
    #[allow(clippy::too_many_arguments)]
    pub fn record_invocation(
        &self,
        invocation_id: &str,
        run_id: &str,
        node_id: &str,
        attempt: u32,
        role_kind: &str,
        backend: &str,
        config: &serde_json::Value,
    ) -> rusqlite::Result<()> {
        self.begin_invocation(invocation_id, run_id, node_id, attempt, role_kind, backend, config)
    }

    /// 兼容旧调用方：无错误分类等元数据时内部转 `finish_invocation_ex`。
    pub fn finish_invocation(
        &self,
        invocation_id: &str,
        usage: &serde_json::Value,
        error: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.finish_invocation_ex(invocation_id, usage, error, None, None, 1, false, None)
    }

    pub fn insert_artifact(&self, run_id: &str, manifest: &serde_json::Value) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO orchestration_artifacts (artifact_set_id, revision, run_id, task_revision, content_hash, manifest_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                manifest["artifact_set_id"].as_str().unwrap_or_default(),
                manifest["revision"].as_u64().unwrap_or(1),
                run_id,
                manifest["task_revision"].as_u64().unwrap_or(1),
                manifest["content_hash"].as_str().unwrap_or_default(),
                manifest.to_string(),
                unix_now()
            ],
        )?;
        Ok(())
    }

    pub fn insert_evidence(&self, run_id: &str, record: &super::contracts::EvidenceRecord) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO orchestration_evidence (evidence_id, run_id, source_invocation_id, kind, summary, cwd, exit_code, artifact_refs_json, log_ref, created_at, command_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                record.evidence_id,
                run_id,
                record.source_invocation_id,
                record.kind,
                record.summary,
                record.cwd,
                record.exit_code,
                serde_json::to_string(&record.artifact_refs).unwrap_or_default(),
                record.log_ref,
                record.created_at,
                record.command_key
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_review(
        &self,
        review_id: &str,
        run_id: &str,
        reviewer_invocation_id: &str,
        report: &super::contracts::ReviewReport,
        artifact_revision: u32,
    ) -> rusqlite::Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO orchestration_reviews (review_id, run_id, reviewer_invocation_id, task_revision, artifact_set_id, artifact_revision, artifact_hash, verdict, report_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                review_id,
                run_id,
                reviewer_invocation_id,
                report.task_revision,
                report.artifact_set_id,
                artifact_revision,
                report.artifact_hash,
                serde_json::to_string(&report.verdict).unwrap_or_default().trim_matches('"'),
                serde_json::to_string(report).unwrap_or_default(),
                unix_now()
            ],
        )?;
        Ok(())
    }

    pub fn append_event(
        &self,
        run_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        node_id: &str,
        invocation_id: &str,
    ) -> rusqlite::Result<u64> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (session_id, task_id, revision): (String, String, u64) = tx.query_row(
            "SELECT session_id, task_id, state_revision FROM orchestration_runs WHERE run_id = ?1",
            params![run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let seq = append_event_tx(&tx, run_id, &session_id, &task_id, node_id, invocation_id, 0, revision, kind, payload)?;
        tx.commit()?;
        Ok(seq)
    }

    pub fn events_after(&self, run_id: &str, after_seq: u64) -> rusqlite::Result<Vec<OrchestrationEvent>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT event_id, session_id, task_id, run_id, node_id, invocation_id, attempt, seq, state_revision, kind, payload_json, created_at
             FROM orchestration_events WHERE run_id = ?1 AND seq > ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![run_id, after_seq], |row| {
            Ok(OrchestrationEvent {
                event_id: row.get(0)?,
                session_id: row.get(1)?,
                task_id: row.get(2)?,
                run_id: row.get(3)?,
                node_id: row.get(4)?,
                invocation_id: row.get(5)?,
                attempt: row.get(6)?,
                seq: row.get(7)?,
                state_revision: row.get(8)?,
                kind: row.get(9)?,
                payload: serde_json::from_str::<serde_json::Value>(&row.get::<_, String>(10)?)
                    .unwrap_or(serde_json::Value::Null),
                created_at: row.get(11)?,
            })
        })?;
        rows.collect()
    }

    pub fn snapshot(&self, run_id: &str) -> rusqlite::Result<Option<RunSnapshot>> {
        // 状态、事件序号、审核与交付版本必须属于同一个 SQLite 读快照。
        let mut db = self.conn()?;
        let conn = db.transaction()?;
        let base = conn
            .query_row(
                "SELECT r.task_id, r.session_id, r.state, r.state_revision, r.task_revision, r.policy_json, r.usage_stats_json, r.final_artifact_set_id, r.status_message, t.original_request
                 FROM orchestration_runs r JOIN orchestration_tasks t ON t.task_id = r.task_id
                 WHERE r.run_id = ?1",
                params![run_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, u64>(3)?,
                        row.get::<_, u32>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((task_id, session_id, state, state_revision, task_revision, policy_json, usage_stats, final_set, status_message, request)) = base else {
            return Ok(None);
        };
        let json_rows = |sql: &str| -> rusqlite::Result<Vec<serde_json::Value>> {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params![run_id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(serde_json::from_str(&row?).unwrap_or(serde_json::Value::Null));
            }
            Ok(out)
        };
        let mut node_stmt = conn.prepare(
            "SELECT spec_json, state, attempts, rework_round FROM orchestration_nodes WHERE run_id = ?1 ORDER BY rowid",
        )?;
        let node_rows = node_stmt.query_map(params![run_id], |row| {
            let mut value: serde_json::Value =
                serde_json::from_str(&row.get::<_, String>(0)?).unwrap_or(serde_json::json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("state".into(), serde_json::json!(row.get::<_, String>(1)?));
                object.insert("attempts".into(), serde_json::json!(row.get::<_, u32>(2)?));
                object.insert("rework_round".into(), serde_json::json!(row.get::<_, u32>(3)?));
            }
            Ok(value)
        })?;
        let nodes: Vec<serde_json::Value> = node_rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let artifacts = json_rows("SELECT manifest_json FROM orchestration_artifacts WHERE run_id = ?1 ORDER BY revision")?;
        let reviews = json_rows("SELECT report_json FROM orchestration_reviews WHERE run_id = ?1 ORDER BY rowid")?;
        let latest_seq: u64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM orchestration_events WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )?;
        // 最近一条 plan.completed 事件 payload：任务卡/详情据此解释计划采纳、单节点回退或受阻。
        let plan: Option<serde_json::Value> = conn
            .query_row(
                "SELECT payload_json FROM orchestration_events
                  WHERE run_id = ?1 AND kind IN ('plan.completed','routing.decided')
                  ORDER BY seq DESC LIMIT 1",
                params![run_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|payload| serde_json::from_str::<serde_json::Value>(&payload).ok());
        // 最近一条带 reason_code 字段的事件（计划回退、受阻、审核无效等）；无字段的事件跳过。
        // 兼容：历史终端事件把已知原因码写在 `reason` 字段时同样识别（见 event_reason_code）。
        let mut text_confirmed = false;
        let reason_code: Option<String> = {
            let mut stmt = conn.prepare(
                "SELECT payload_json, kind = 'run.succeeded' AND state_revision = ?2
                 FROM orchestration_events WHERE run_id = ?1 ORDER BY seq DESC",
            )?;
            let rows = stmt.query_map(params![run_id, state_revision], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?;
            let mut found = None;
            for row in rows {
                let (payload, current_success) = row?;
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
                    continue;
                };
                if current_success && value.get("confirmed_criteria").is_some() {
                    text_confirmed = true;
                    found = None;
                    break;
                }
                if found.is_none() {
                    found = event_reason_code(&value).map(str::to_string);
                }
                if found.is_some() && (state != "succeeded" || current_success) {
                    break;
                }
            }
            found
        };
        let policy: Option<serde_json::Value> = policy_json.and_then(|p| serde_json::from_str(&p).ok());
        let mut usage_stats: serde_json::Value = serde_json::from_str(&usage_stats).unwrap_or(serde_json::json!({}));
        // 预算按难度初始额度减已计角色调用数；未知难度不估算，超额饱和到 0。
        let remaining_invocations = policy
            .as_ref()
            .and_then(|p| p.get("difficulty").and_then(|d| d.as_str()))
            .and_then(invocation_budget)
            .map(|budget| {
                let used = usage_stats.get("agent_invocations").and_then(|v| v.as_u64()).unwrap_or(0);
                budget.saturating_sub(used.min(budget as u64) as u32)
            });
        // 该 run 的调用记录：旧记录毫秒列为空时回退到秒列换算，保证旧库迁移后可读。
        let mut inv_stmt = conn.prepare(
            "SELECT invocation_id, node_id, attempt, role_kind, backend, started_at, started_at_ms,
                    finished_at, finished_at_ms, error_kind, status_code, error, attempts_used,
                    tool_execution_started, retry_after_ms, usage_json
               FROM orchestration_invocations WHERE run_id = ?1
              ORDER BY COALESCE(started_at_ms, started_at * 1000), rowid",
        )?;
        let invocation_rows = inv_stmt.query_map(params![run_id], |row| {
            let usage = row.get::<_, Option<String>>(15)?
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            let started_secs: Option<i64> = row.get(5)?;
            let started_ms_col: Option<i64> = row.get(6)?;
            let finished_secs: Option<i64> = row.get(7)?;
            let finished_ms_col: Option<i64> = row.get(8)?;
            let started_at_ms = started_ms_col.or_else(|| started_secs.map(|secs| secs.saturating_mul(1000)));
            let finished_at_ms = finished_ms_col.or_else(|| finished_secs.map(|secs| secs.saturating_mul(1000)));
            let duration_ms = match (started_at_ms, finished_at_ms) {
                (Some(start), Some(finish)) => Some((finish - start).max(0)),
                _ => None,
            };
            Ok(serde_json::json!({
                "invocation_id": row.get::<_, String>(0)?,
                "node_id": row.get::<_, String>(1)?,
                "attempt": row.get::<_, u32>(2)?,
                "role_kind": row.get::<_, String>(3)?,
                "backend": row.get::<_, String>(4)?,
                "started_at_ms": started_at_ms,
                "finished_at_ms": finished_at_ms,
                "duration_ms": duration_ms,
                "error_kind": row.get::<_, Option<String>>(9)?,
                "status_code": row.get::<_, Option<i64>>(10)?.map(|code| code as u16),
                "error": row.get::<_, Option<String>>(11)?.as_deref().map(super::diagnostics::safe_message),
                "model_requests": usage.as_ref().and_then(|v| v.get("model_requests")).and_then(|n| n.as_u64()),
                "tool_calls": usage.as_ref().and_then(|v| v.get("tool_calls")).and_then(|n| n.as_u64()),
                "attempts_used": row.get::<_, Option<i64>>(12)?.unwrap_or(1),
                "tool_execution_started": row.get::<_, Option<i64>>(13)?.unwrap_or(0) != 0,
                "retry_after_ms": row.get::<_, Option<i64>>(14)?,
            }))
        })?;
        let invocations: Vec<serde_json::Value> = invocation_rows.collect::<rusqlite::Result<Vec<_>>>()?;
        // 未提供请求数的后端不按 0 次估算。历史记录和进行中调用同样保留未知状态。
        let known = invocations.iter().filter_map(|i| i["model_requests"].as_u64());
        let (count, total) = known.fold((0usize, 0u64), |(n, total), v| (n + 1, total.saturating_add(v)));
        if count > 0 && usage_stats.is_object() {
            usage_stats["model_requests"] = serde_json::json!(total);
            usage_stats["model_requests_partial"] = serde_json::json!(count < invocations.len());
        }
        Ok(Some(RunSnapshot {
            task_id,
            session_id,
            original_request: request,
            task_revision,
            run_id: run_id.to_string(),
            state: RunState::parse(&state).unwrap_or(RunState::Failed),
            state_revision,
            policy,
            usage_stats,
            final_artifact_set_id: final_set,
            status_message: super::diagnostics::safe_message(&status_message),
            nodes,
            artifacts,
            reviews,
            latest_seq,
            text_confirmed,
            plan,
            reason_code,
            remaining_invocations,
            invocations,
        }))
    }

    pub fn list_runs(&self, session_id: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT r.run_id, r.task_id, r.state, r.state_revision, r.status_message, r.created_at, r.updated_at, t.original_request
             FROM orchestration_runs r JOIN orchestration_tasks t ON t.task_id = r.task_id
             WHERE r.session_id = ?1 ORDER BY r.created_at DESC, r.rowid DESC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(serde_json::json!({
                "run_id": row.get::<_, String>(0)?,
                "task_id": row.get::<_, String>(1)?,
                "state": row.get::<_, String>(2)?,
                "state_revision": row.get::<_, u64>(3)?,
                "status_message": super::diagnostics::safe_message(&row.get::<_, String>(4)?),
                "created_at": row.get::<_, i64>(5)?,
                "updated_at": row.get::<_, i64>(6)?,
                "request": row.get::<_, String>(7)?,
            }))
        })?;
        rows.collect()
    }

    pub fn active_run(&self, session_id: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT run_id FROM orchestration_runs
             WHERE session_id = ?1 AND state NOT IN ('succeeded','failed','review_failed','cancelled')",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn in_flight_run(&self, session_id: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT run_id FROM orchestration_runs
             WHERE session_id = ?1 AND state NOT IN ('succeeded','failed','review_failed','cancelled','blocked','waiting_input','interrupted')",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn active_runs_all(&self) -> rusqlite::Result<Vec<(String, String, u64)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, session_id, state_revision FROM orchestration_runs
             WHERE state NOT IN ('succeeded','failed','review_failed','cancelled')",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    pub fn run_state(&self, run_id: &str) -> rusqlite::Result<Option<(RunState, u64)>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT state, state_revision FROM orchestration_runs WHERE run_id = ?1",
                params![run_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(state, rev)| RunState::parse(&state).map(|s| (s, rev))))
    }

    /// 需求版本事务递增（第 3 节）；旧审核不能批准新需求由版本比对保证。
    pub fn amend_task(&self, task_id: &str, expected_revision: u32, change: &str) -> rusqlite::Result<Option<u32>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<u32> = tx
            .query_row(
                "SELECT current_revision FROM orchestration_tasks WHERE task_id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current) = current else { return Ok(None) };
        if current != expected_revision {
            return Ok(None);
        }
        let next = current + 1;
        tx.execute(
            "UPDATE orchestration_tasks SET current_revision = ?1, updated_at = ?2 WHERE task_id = ?3",
            params![next, unix_now(), task_id],
        )?;
        tx.execute(
            "INSERT INTO orchestration_task_revisions (task_id, revision, change_text, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, next, change, unix_now()],
        )?;
        tx.commit()?;
        Ok(Some(next))
    }

    /// 重启核对：cancelling 直接收尾为 cancelled；其余不确定的进行中 run 标 interrupted。
    pub fn mark_interrupted_on_startup(&self) -> rusqlite::Result<u64> {
        let conn = self.conn()?;
        let now = unix_now();
        let cancelled = conn.execute(
            "UPDATE orchestration_runs SET state = 'cancelled', state_revision = state_revision + 1, status_message = '应用重启，取消已完成', updated_at = ?1
             WHERE state = 'cancelling'",
            params![now],
        )?;
        let changed = conn.execute(
            "UPDATE orchestration_runs SET state = 'interrupted', state_revision = state_revision + 1, status_message = '应用重启，状态待核对', updated_at = ?1
             WHERE state NOT IN ('succeeded','failed','review_failed','cancelled','interrupted','waiting_input','blocked')",
            params![now],
        )?;
        Ok((cancelled + changed) as u64)
    }

    pub fn task_session_id(&self, task_id: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT session_id FROM orchestration_tasks WHERE task_id = ?1",
            params![task_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn latest_event(&self, run_id: &str) -> rusqlite::Result<Option<OrchestrationEvent>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT event_id, session_id, task_id, run_id, node_id, invocation_id, attempt, seq, state_revision, kind, payload_json, created_at
             FROM orchestration_events WHERE run_id = ?1 ORDER BY seq DESC LIMIT 1",
            params![run_id],
            |row| {
                Ok(OrchestrationEvent {
                    event_id: row.get(0)?,
                    session_id: row.get(1)?,
                    task_id: row.get(2)?,
                    run_id: row.get(3)?,
                    node_id: row.get(4)?,
                    invocation_id: row.get(5)?,
                    attempt: row.get(6)?,
                    seq: row.get(7)?,
                    state_revision: row.get(8)?,
                    kind: row.get(9)?,
                    payload: serde_json::from_str::<serde_json::Value>(&row.get::<_, String>(10)?)
                        .unwrap_or(serde_json::Value::Null),
                    created_at: row.get(11)?,
                })
            },
        )
        .optional()
    }
}

#[allow(clippy::too_many_arguments)]
fn append_event_tx(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    session_id: &str,
    task_id: &str,
    node_id: &str,
    invocation_id: &str,
    attempt: u32,
    state_revision: u64,
    kind: &str,
    payload: &serde_json::Value,
) -> rusqlite::Result<u64> {
    let seq: u64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM orchestration_events WHERE run_id = ?1",
        params![run_id],
        |row| row.get(0),
    )?;
    let event_id = new_id("evt");
    tx.execute(
        "INSERT INTO orchestration_events (run_id, seq, event_id, session_id, task_id, node_id, invocation_id, attempt, state_revision, kind, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![run_id, seq, event_id, session_id, task_id, node_id, invocation_id, attempt, state_revision, kind, super::diagnostics::event_payload(payload).to_string(), unix_now()],
    )?;
    Ok(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Store, tempfile_dir::TempDir) {
        let dir = tempfile_dir::TempDir::new();
        let store = Store::new(dir.path.join("pet.db"));
        ensure_schema(&store.path).unwrap();
        (store, dir)
    }

    // 轻量临时目录，避免引入 tempfile 依赖。
    mod tempfile_dir {
        use std::path::PathBuf;
        pub struct TempDir {
            pub path: PathBuf,
        }
        impl TempDir {
            pub fn new() -> Self {
                let path = std::env::temp_dir().join(format!("orch-test-{}", uuid::Uuid::new_v4().simple()));
                std::fs::create_dir_all(&path).unwrap();
                Self { path }
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }

    #[test]
    fn start_guard_is_atomic_under_contention_and_rolls_back_duplicate_insert() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s", "test", "debit").unwrap();
        let start = |id: &str, cap| {
            store.try_begin_invocation(id, &run, id, 1, "work", "fake", &serde_json::json!({}), cap)
        };
        assert!(start("first", 2).unwrap());
        assert!(start("first", 2).is_err(), "重复登记必须回滚扣额");
        assert_eq!(store.used_invocations(&run).unwrap(), 1);
        let barrier = std::sync::Barrier::new(2);
        let winners = std::thread::scope(|scope| {
            let workers = ["left", "right"].map(|id| {
                let start = &start;
                let gate = &barrier;
                scope.spawn(move || {
                    gate.wait();
                    start(id, 2).unwrap()
                })
            });
            workers.into_iter().filter_map(|t| t.join().unwrap().then_some(())).count()
        });
        assert_eq!(winners, 1);
        assert_eq!(store.used_invocations(&run).unwrap(), 2);
        let snapshot = store.snapshot(&run).unwrap().unwrap();
        assert_eq!(snapshot.invocations.len(), 2);
        assert!(store.transition(&run, 1, RunState::Cancelling, "", "run.cancelling", &serde_json::json!({}), "", "").unwrap());
        assert!(!start("too-late", 3).unwrap());
        assert_eq!(store.used_invocations(&run).unwrap(), 2);
    }

    #[test]
    fn idempotency_key_returns_existing_run() {
        let (store, _dir) = store();
        let (task1, run1, created1) = store.create_run("s1", "写个总结", "key-1").unwrap();
        let (task2, run2, created2) = store.create_run("s1", "写个总结", "key-1").unwrap();
        assert!(created1);
        assert!(!created2);
        assert_eq!((task1, run1), (task2, run2));
        assert!(store.create_run("s2", "写个总结", "key-1").is_err());
        assert!(store.create_run("s1", "改写摘要", "key-1").is_err());
    }

    #[test]
    fn confirmed_text_belongs_only_to_the_confirmation_command() {
        let (store, _dir) = store();
        for confirmed in [true, false] {
            let (_, run, _) = store.create_run("s", "确认文案", &confirmed.to_string()).unwrap();
            let validation = serde_json::json!({"reason_code": "user_confirmation_required"});
            assert!(store.transition(&run, 1, RunState::Validating, "", "run.validating", &validation, "", "").unwrap());
            assert!(!store.snapshot(&run).unwrap().unwrap().text_confirmed);
            let payload = if confirmed {
                serde_json::json!({"confirmed_criteria": ["tone"]})
            } else {
                serde_json::json!({})
            };
            assert!(store.transition(&run, 2, RunState::Succeeded, "", "run.succeeded", &payload, "", "").unwrap());
            let snapshot = store.snapshot(&run).unwrap().unwrap();
            assert_eq!(snapshot.text_confirmed, confirmed);
            if confirmed {
                assert!(snapshot.reason_code.is_none());
            }
        }
    }

    #[test]
    fn cancelling_a_paused_run_during_scheduler_teardown_does_not_stick() {
        let dir = tempfile_dir::TempDir::new();
        let service = super::super::Service::new(dir.path.join("pet.db"), dir.path.clone());
        for paused in [RunState::WaitingInput, RunState::Blocked, RunState::Interrupted] {
            let (_, run, _) = service.store.create_run("s", "任务", paused.as_str()).unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            service.handles.lock().unwrap().insert(run.clone(), token.clone());
            assert!(service.store.transition(&run, 1, paused, "", "paused", &serde_json::json!({}), "", "").unwrap());
            assert!(!service.cancel(None, &run, 1).unwrap());
            assert!(!token.is_cancelled());
            assert!(service.cancel(None, &run, 2).unwrap());
            assert!(token.is_cancelled());
            assert_eq!(service.store.run_state(&run).unwrap(), Some((RunState::Cancelled, 3)));
            assert!(!service.cancel(None, &run, 3).unwrap());
            assert!(service.store.active_run("s").unwrap().is_none());
        }
    }

    #[test]
    fn restart_checks_exact_run_revision_and_never_replays_waiting_or_amended_requests() {
        let (store, _dir) = store();
        let (task, run, _) = store.create_run("s", "@校对员 核对", "original").unwrap();
        let try_restart = |id: &str, rev: u64| {
            store.create_run_checked("s", "@校对员 核对", "restart", Some((id, rev)))
        };
        assert!(try_restart(&run, 1).is_err(), "进行中不能重启");
        assert!(store.transition(&run, 1, RunState::WaitingInput, "", "run.waiting_input", &serde_json::json!({}), "", "").unwrap());
        assert!(try_restart(&run, 2).is_err(), "待确认不能重跑");
        assert!(store.transition(&run, 2, RunState::Blocked, "", "run.blocked", &serde_json::json!({}), "", "").unwrap());
        assert!(try_restart(&run, 2).is_err());
        assert!(try_restart("wrong-id", 3).is_err());
        assert!(store.create_run_checked("s", "错误请求", "restart", Some((&run, 3))).is_err());
        assert!(store.create_run_checked("other", "@校对员 核对", "restart", Some((&run, 3))).is_err());
        store.amend_task(&task, 1, "需求已变更").unwrap();
        assert!(try_restart(&run, 3).is_err(), "不能按旧需求重试");
        assert_eq!(store.run_state(&run).unwrap(), Some((RunState::Blocked, 3)));
        assert_eq!(store.list_runs("s").unwrap().len(), 1);
    }

    #[test]
    fn restart_race_links_only_one_successor_and_does_not_close_another_paused_run() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s", "@小李 总结", "original").unwrap();
        assert!(store.transition(&run, 1, RunState::Interrupted, "", "run.interrupted", &serde_json::json!({}), "", "").unwrap());
        let barrier = std::sync::Barrier::new(2);
        let restart = || {
            barrier.wait();
            store.create_run_checked("s", "@小李 总结", "restart", Some((&run, 2)))
        };
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(&restart);
            let second = scope.spawn(&restart);
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let (_, next, created) = results.into_iter().find_map(Result::ok).unwrap();
        assert!(created);
        assert_eq!(store.run_state(&run).unwrap(), Some((RunState::Cancelled, 3)));
        let old_event = store.latest_event(&run).unwrap().unwrap();
        assert_eq!(old_event.payload["resumed_into"], next);
        let new_event = store.latest_event(&next).unwrap().unwrap();
        assert_eq!(new_event.payload["previous_run_id"], run);
        assert_eq!(store.snapshot(&next).unwrap().unwrap().original_request, "@小李 总结");
        assert!(store.transition(&next, 1, RunState::Blocked, "", "run.blocked", &serde_json::json!({}), "", "").unwrap());
        assert!(store.create_run_checked("s", "@小李 总结", "late", Some((&run, 2))).is_err());
        assert_eq!(store.run_state(&next).unwrap(), Some((RunState::Blocked, 2)));
        assert_eq!(store.list_runs("s").unwrap().len(), 2);
    }

    #[test]
    fn restart_rolls_back_closing_the_old_run_if_new_task_cannot_be_created() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s", "原需求", "original").unwrap();
        assert!(store.transition(&run, 1, RunState::Blocked, "", "run.blocked", &serde_json::json!({}), "", "").unwrap());
        store.conn().unwrap().execute_batch(
            "CREATE TRIGGER fail_new_run BEFORE INSERT ON orchestration_runs
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        ).unwrap();
        assert!(store.create_run_checked("s", "原需求", "restart", Some((&run, 2))).is_err());
        assert_eq!(store.run_state(&run).unwrap(), Some((RunState::Blocked, 2)));
        assert_eq!(store.latest_event(&run).unwrap().unwrap().kind, "run.blocked");
        store.conn().unwrap().execute_batch("DROP TRIGGER fail_new_run;").unwrap();
        assert!(store.create_run_checked("s", "原需求", "restart", Some((&run, 2))).unwrap().2);
    }

    #[test]
    fn one_active_run_per_session() {
        let (store, _dir) = store();
        store.create_run("s1", "任务一", "k1").unwrap();
        let err = store.create_run("s1", "任务二", "k2").unwrap_err();
        assert!(err.to_string().contains("进行中"));
        // 其它会话不受影响。
        assert!(store.create_run("s2", "任务三", "k3").is_ok());
    }

    #[test]
    fn concurrent_events_and_transition_share_a_gapless_sequence() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("session", "task", "key").unwrap();
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..4 {
                        store.append_event(&run, "node.progress", &serde_json::json!({}), "", "").unwrap();
                    }
                });
            }
            start.wait();
            assert!(store.transition(
                &run, 1, RunState::Assessing, "", "run.assessing", &serde_json::json!({}), "", "",
            ).unwrap());
        });
        let events = store.events_after(&run, 0).unwrap();
        assert_eq!(events.len(), 18);
        let mut revision = 1;
        for (i, event) in events.iter().enumerate() {
            if event.kind == "run.assessing" {
                revision += 1;
            }
            assert_eq!(event.seq, i as u64 + 1);
            assert_eq!(event.state_revision, revision);
        }
        assert_eq!(revision, 2);
    }

    #[test]
    fn transition_uses_revision_compare_and_writes_event_atomically() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "t", "k").unwrap();
        assert!(store.transition(&run, 1, RunState::Assessing, "", "run.assessing", &serde_json::json!({}), "", "").unwrap());
        // 过期 revision 被拒收。
        assert!(!store.transition(&run, 1, RunState::Executing, "", "run.executing", &serde_json::json!({}), "", "").unwrap());
        assert!(store.transition(&run, 2, RunState::Executing, "", "run.executing", &serde_json::json!({}), "", "").unwrap());
        let events = store.events_after(&run, 0).unwrap();
        assert_eq!(events.len(), 3); // created + assessing + executing
        assert_eq!(events[2].seq, 3);
        assert_eq!(events[2].state_revision, 3);
        // 终态后不再接受转移。
        assert!(store.transition(&run, 3, RunState::Succeeded, "", "run.succeeded", &serde_json::json!({}), "", "").unwrap());
        assert!(!store.transition(&run, 4, RunState::Executing, "", "x", &serde_json::json!({}), "", "").unwrap());
    }

    #[test]
    fn terminal_run_frees_session_slot() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "t", "k").unwrap();
        store.transition(&run, 1, RunState::Cancelled, "", "run.cancelled", &serde_json::json!({}), "", "").unwrap();
        assert!(store.create_run("s1", "t2", "k2").is_ok());
        assert_eq!(store.active_run("s1").unwrap().is_some(), true);
    }

    #[test]
    fn amend_increments_revision_with_compare() {
        let (store, _dir) = store();
        let (task, _, _) = store.create_run("s1", "t", "k").unwrap();
        assert_eq!(store.amend_task(&task, 1, "补充要求").unwrap(), Some(2));
        assert_eq!(store.amend_task(&task, 1, "过期补充").unwrap(), None);
        assert_eq!(store.amend_task(&task, 2, "再补充").unwrap(), Some(3));
    }

    #[test]
    fn startup_marks_running_runs_interrupted() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "t", "k").unwrap();
        store.transition(&run, 1, RunState::Executing, "", "run.executing", &serde_json::json!({}), "", "").unwrap();
        assert_eq!(store.mark_interrupted_on_startup().unwrap(), 1);
        let (state, _) = store.run_state(&run).unwrap().unwrap();
        assert_eq!(state, RunState::Interrupted);
        // 幂等：再跑一次不再改动。
        assert_eq!(store.mark_interrupted_on_startup().unwrap(), 0);
    }

    #[test]
    fn invocations_unique_per_run_and_legacy_schema_migrates() {
        let dir = tempfile_dir::TempDir::new();
        let db_path = dir.path.join("legacy.db");
        {
            let conn = open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE orchestration_invocations (
                    invocation_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL,
                    node_id TEXT NOT NULL,
                    attempt INTEGER NOT NULL,
                    role_kind TEXT NOT NULL,
                    config_json TEXT NOT NULL DEFAULT '{}',
                    backend TEXT NOT NULL DEFAULT '',
                    started_at INTEGER NOT NULL,
                    finished_at INTEGER,
                    usage_json TEXT NOT NULL DEFAULT '{}',
                    error TEXT,
                    UNIQUE (node_id, attempt)
                );
                INSERT INTO orchestration_invocations (invocation_id, run_id, node_id, attempt, role_kind, started_at)
                VALUES ('inv-1', 'run-1', 'assess', 1, 'assess', 100);",
            )
            .unwrap();
        }
        ensure_schema(&db_path).unwrap();
        let store = Store::new(db_path);
        assert!(store
            .record_invocation("inv-2", "run-2", "assess", 1, "assess", "direct_api", &serde_json::json!({}))
            .is_ok());
    }

    #[test]
    fn resumable_run_does_not_lock_session_and_is_superseded_by_new_run() {
        let (store, _dir) = store();
        for paused in [RunState::Blocked, RunState::WaitingInput, RunState::Interrupted] {
            let (_, old_run, _) = store.create_run("s1", "旧任务", &format!("k-{}", paused.as_str())).unwrap();
            assert!(store.in_flight_run("s1").unwrap().is_some());
            assert!(store.transition(&old_run, 1, paused.clone(), "暂停", "run.paused", &serde_json::json!({}), "", "").unwrap());
            assert_eq!(store.in_flight_run("s1").unwrap(), None);
            let (_, new_run, created) = store.create_run("s1", "新任务", &format!("k-new-{}", paused.as_str())).unwrap();
            assert!(created);
            let (old_state, _) = store.run_state(&old_run).unwrap().unwrap();
            assert_eq!(old_state, RunState::Cancelled);
            let old_events = store.events_after(&old_run, 0).unwrap();
            assert_eq!(old_events.last().unwrap().kind, "run.cancelled");
            // 清理新任务到终态以测下一轮
            store.transition(&new_run, 1, RunState::Succeeded, "done", "run.succeeded", &serde_json::json!({}), "", "").unwrap();
        }
    }

    #[test]
    fn in_flight_run_still_blocks_concurrent_create_run() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "进行中", "k-run").unwrap();
        store.transition(&run, 1, RunState::Executing, "", "run.executing", &serde_json::json!({}), "", "").unwrap();
        assert_eq!(store.in_flight_run("s1").unwrap().as_deref(), Some(run.as_str()));
        let err = store.create_run("s1", "插队", "k-2").unwrap_err();
        assert!(err.to_string().contains("进行中"));
    }

    fn invocation_columns(conn: &Connection) -> Vec<String> {
        conn.prepare("PRAGMA table_info(orchestration_invocations)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn invocation_columns_migrate_idempotently_and_accept_new_writes() {
        let dir = tempfile_dir::TempDir::new();
        let db_path = dir.path.join("legacy-columns.db");
        {
            // 已有 run 级唯一约束、但缺少毫秒/错误分类等新列的中间版本。
            let conn = open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE orchestration_invocations (
                    invocation_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL,
                    node_id TEXT NOT NULL,
                    attempt INTEGER NOT NULL,
                    role_kind TEXT NOT NULL,
                    config_json TEXT NOT NULL DEFAULT '{}',
                    backend TEXT NOT NULL DEFAULT '',
                    started_at INTEGER NOT NULL,
                    finished_at INTEGER,
                    usage_json TEXT NOT NULL DEFAULT '{}',
                    error TEXT,
                    UNIQUE (run_id, node_id, attempt)
                );
                INSERT INTO orchestration_invocations (invocation_id, run_id, node_id, attempt, role_kind, backend, started_at, finished_at)
                VALUES ('inv-legacy', 'run-legacy', 'assess', 1, 'assess', 'direct_api', 100, 105);",
            )
            .unwrap();
        }
        ensure_schema(&db_path).unwrap();
        let new_columns = [
            "started_at_ms",
            "finished_at_ms",
            "error_kind",
            "status_code",
            "attempts_used",
            "tool_execution_started",
            "retry_after_ms",
        ];
        {
            let conn = open(&db_path).unwrap();
            let columns = invocation_columns(&conn);
            for expected in new_columns {
                assert!(columns.iter().any(|c| c == expected), "missing column {expected}");
            }
            // 旧记录保留，并回填毫秒与默认值。
            let legacy: (Option<i64>, Option<i64>, Option<String>, Option<i64>, i64, i64, Option<i64>) = conn
                .query_row(
                    "SELECT started_at_ms, finished_at_ms, error_kind, status_code, attempts_used, tool_execution_started, retry_after_ms
                     FROM orchestration_invocations WHERE invocation_id = 'inv-legacy'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
                )
                .unwrap();
            assert_eq!(legacy, (Some(100_000), Some(105_000), None, None, 1, 0, None));
        }
        ensure_schema(&db_path).unwrap();
        ensure_schema(&db_path).unwrap();
        {
            let conn = open(&db_path).unwrap();
            let mut columns = invocation_columns(&conn);
            columns.sort();
            columns.dedup();
            assert_eq!(columns.len(), invocation_columns(&conn).len(), "ensure_schema must not duplicate columns");
        }

        let store = Store::new(db_path.clone());
        let (_, run, _) = store.create_run("s1", "旧库升级后继续执行", "k-migrate").unwrap();
        {
            // 把历史记录挂到当前 run 上，便于通过 snapshot 读取。
            let conn = open(&db_path).unwrap();
            conn.execute("UPDATE orchestration_invocations SET run_id = ?1 WHERE invocation_id = 'inv-legacy'", params![run])
                .unwrap();
        }
        // 旧接口仍是兼容包装：内部写毫秒列。
        store
            .record_invocation("inv-compat", &run, "assess", 2, "assess", "direct_api", &serde_json::json!({"model": "m"}))
            .unwrap();
        store.finish_invocation("inv-compat", &serde_json::json!({"tokens": 10}), None).unwrap();
        // 新接口写完整元数据。
        store
            .begin_invocation("inv-new", &run, "work-1", 1, "work", "codex", &serde_json::json!({"read_only": true}))
            .unwrap();
        store
            .finish_invocation_ex(
                "inv-new",
                &serde_json::json!({"tool_calls": 2}),
                Some("upstream 429"),
                Some("rate_limited"),
                Some(429),
                3,
                true,
                Some(1500),
            )
            .unwrap();

        let snapshot = store.snapshot(&run).unwrap().unwrap();
        assert_eq!(snapshot.invocations.len(), 3);
        let legacy = snapshot.invocations.iter().find(|i| i["invocation_id"] == "inv-legacy").unwrap();
        assert_eq!(legacy["started_at_ms"], 100_000);
        assert_eq!(legacy["finished_at_ms"], 105_000);
        assert_eq!(legacy["duration_ms"], 5_000);
        assert_eq!(legacy["attempts_used"], 1);
        assert_eq!(legacy["tool_execution_started"], false);
        assert!(legacy["error_kind"].is_null());
        let compat = snapshot.invocations.iter().find(|i| i["invocation_id"] == "inv-compat").unwrap();
        assert!(compat["started_at_ms"].as_i64().unwrap() > 0);
        assert!(compat["finished_at_ms"].as_i64().is_some());
        assert_eq!(compat["duration_ms"].as_i64(), Some(compat["finished_at_ms"].as_i64().unwrap() - compat["started_at_ms"].as_i64().unwrap()));
        assert_eq!(compat["attempts_used"], 1);
        assert_eq!(compat["tool_execution_started"], false);
        assert!(compat["error"].is_null());
        let new = snapshot.invocations.iter().find(|i| i["invocation_id"] == "inv-new").unwrap();
        assert_eq!(new["node_id"], "work-1");
        assert_eq!(new["attempt"], 1);
        assert_eq!(new["role_kind"], "work");
        assert_eq!(new["backend"], "codex");
        assert_eq!(new["error_kind"], "rate_limited");
        assert_eq!(new["status_code"], 429);
        assert_eq!(new["error"], "upstream 429");
        assert_eq!(new["attempts_used"], 3);
        assert_eq!(new["tool_execution_started"], true);
        assert_eq!(new["retry_after_ms"], 1500);
        assert!(new["finished_at_ms"].as_i64().unwrap() >= new["started_at_ms"].as_i64().unwrap());
        let conn = open(&db_path).unwrap();
        let (started_at, finished_at): (i64, Option<i64>) = conn
            .query_row(
                "SELECT started_at, finished_at FROM orchestration_invocations WHERE invocation_id = 'inv-new'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(started_at > 0);
        assert!(finished_at.is_some(), "秒级 finished_at 仍兼容写入");
    }

    #[test]
    fn legacy_unique_invocation_table_rebuild_keeps_partial_new_columns() {
        let dir = tempfile_dir::TempDir::new();
        let db_path = dir.path.join("legacy-partial.db");
        {
            // 早期唯一约束 (node_id, attempt)，但已部分迁移过 error_kind / retry_after_ms。
            let conn = open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE orchestration_invocations (
                    invocation_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL,
                    node_id TEXT NOT NULL,
                    attempt INTEGER NOT NULL,
                    role_kind TEXT NOT NULL,
                    config_json TEXT NOT NULL DEFAULT '{}',
                    backend TEXT NOT NULL DEFAULT '',
                    started_at INTEGER NOT NULL,
                    finished_at INTEGER,
                    usage_json TEXT NOT NULL DEFAULT '{}',
                    error TEXT,
                    error_kind TEXT,
                    retry_after_ms INTEGER,
                    UNIQUE (node_id, attempt)
                );
                INSERT INTO orchestration_invocations
                    (invocation_id, run_id, node_id, attempt, role_kind, backend, started_at, finished_at, error_kind, retry_after_ms)
                VALUES ('inv-old', 'run-old', 'work-1', 1, 'work', 'codex', 100, 104, 'timeout', 900);",
            )
            .unwrap();
        }
        ensure_schema(&db_path).unwrap();
        ensure_schema(&db_path).unwrap();
        let store = Store::new(db_path.clone());
        {
            let conn = open(&db_path).unwrap();
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'orchestration_invocations'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(sql.to_ascii_lowercase().replace([' ', '\n', '\r', '\t'], "").contains("unique(run_id,node_id,attempt)"));
            let columns = invocation_columns(&conn);
            for expected in ["started_at_ms", "finished_at_ms", "status_code", "attempts_used", "tool_execution_started"] {
                assert!(columns.iter().any(|c| c == expected), "missing column {expected}");
            }
            let preserved: (Option<String>, Option<i64>, Option<i64>, Option<i64>, i64, i64) = conn
                .query_row(
                    "SELECT error_kind, retry_after_ms, started_at_ms, finished_at_ms, attempts_used, tool_execution_started
                     FROM orchestration_invocations WHERE invocation_id = 'inv-old'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
                )
                .unwrap();
            assert_eq!(
                preserved,
                (Some("timeout".into()), Some(900), Some(100_000), Some(104_000), 1, 0),
                "重建必须保留旧数据与已迁移的新列"
            );
        }
        // 重建后唯一约束作用域为 (run_id, node_id, attempt)：其它 run 可复用节点尝试号。
        store
            .begin_invocation("inv-other-run", "run-2", "work-1", 1, "work", "codex", &serde_json::json!({}))
            .unwrap();
        // 同一 run 内重复的 (node_id, attempt) 仍被拒绝。
        assert!(store
            .begin_invocation("inv-dup", "run-2", "work-1", 1, "work", "codex", &serde_json::json!({}))
            .is_err());
    }

    #[test]
    fn snapshot_exposes_plan_reason_budget_and_invocations() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "分别调研三种框架并比较", "k-snap").unwrap();
        // 未评估：无 policy → 预算未知；无事件/调用 → 空值。
        let initial = store.snapshot(&run).unwrap().unwrap();
        assert!(initial.plan.is_none());
        assert!(initial.reason_code.is_none());
        assert_eq!(initial.remaining_invocations, None);
        assert!(initial.invocations.is_empty());

        store
            .set_policy(
                &run,
                &serde_json::json!({"difficulty": "L3", "risk": "R0", "force_review": true, "max_rework": 2, "rule_hits": [], "policy_version": 1}),
                1,
            )
            .unwrap();
        store.add_usage_stats(&run, 3, 1).unwrap(); // 评估 1 + 规划 1 + 规划纠错 1 → L3 32 - 3 = 29
        store
            .append_event(
                &run,
                "plan.completed",
                &serde_json::json!({
                    "planned": false, "nodes": ["work-1"], "decision": "fallback_single",
                    "reason_code": "unknown_dependency", "invalid_fields": ["nodes[1].dependencies[0]"],
                    "repair_attempts": 1, "plan_version": 1, "force_review": true, "remaining_invocations": 29
                }),
                "plan",
                "inv-plan",
            )
            .unwrap();
        store
            .append_event(&run, "run.blocked", &serde_json::json!({"reason_code": "budget_exhausted", "message": "额度不足"}), "", "")
            .unwrap();

        let fallback = store.snapshot(&run).unwrap().unwrap();
        let plan = fallback.plan.as_ref().unwrap();
        assert_eq!(plan["decision"], "fallback_single");
        assert_eq!(plan["reason_code"], "unknown_dependency");
        assert_eq!(plan["planned"], false);
        assert_eq!(plan["nodes"], serde_json::json!(["work-1"]));
        assert_eq!(fallback.reason_code.as_deref(), Some("budget_exhausted"), "取最近带 reason_code 的事件");
        assert_eq!(fallback.remaining_invocations, Some(29));
        assert!(fallback.invocations.is_empty());

        // 后续事件不带 reason_code 时保留上一个原因码。
        store.append_event(&run, "run.assessing", &serde_json::json!({"message": "无原因码"}), "", "").unwrap();
        assert_eq!(store.snapshot(&run).unwrap().unwrap().reason_code.as_deref(), Some("budget_exhausted"));

        // 新一次 plan.completed 覆盖旧计划 payload，同时其 reason_code 成为最新原因。
        store
            .append_event(
                &run,
                "plan.completed",
                &serde_json::json!({"planned": true, "nodes": ["work-1", "work-2"], "decision": "accepted", "reason_code": "plan_repaired"}),
                "plan",
                "inv-plan-2",
            )
            .unwrap();
        let accepted = store.snapshot(&run).unwrap().unwrap();
        assert_eq!(accepted.plan.as_ref().unwrap()["decision"], "accepted");
        assert_eq!(accepted.plan.as_ref().unwrap()["nodes"], serde_json::json!(["work-1", "work-2"]));
        assert_eq!(accepted.reason_code.as_deref(), Some("plan_repaired"));

        // 兼容历史终端事件：已知原因码写在 `reason` 字段时同样识别；自由文本 reason 不参与。
        store
            .append_event(&run, "run.blocked", &serde_json::json!({"reason": "review_invalid"}), "", "")
            .unwrap();
        assert_eq!(store.snapshot(&run).unwrap().unwrap().reason_code.as_deref(), Some("review_invalid"));
        store
            .append_event(&run, "run.blocked", &serde_json::json!({"reason": "用户取消了任务"}), "", "")
            .unwrap();
        assert_eq!(store.snapshot(&run).unwrap().unwrap().reason_code.as_deref(), Some("review_invalid"));

        // 调用记录：成功/失败统一收尾，另有仍在进行中的调用。
        store
            .begin_invocation("inv-work-1", &run, "work-1", 1, "work", "codex", &serde_json::json!({"read_only": false}))
            .unwrap();
        store
            .finish_invocation_ex(
                "inv-work-1",
                &serde_json::json!({"tool_calls": 2}),
                Some("upstream 429"),
                Some("rate_limited"),
                Some(429),
                3,
                true,
                Some(1500),
            )
            .unwrap();
        store
            .begin_invocation("inv-review", &run, "review-final", 1, "review", "claude_code", &serde_json::json!({"read_only": true}))
            .unwrap();

        let snapshot = store.snapshot(&run).unwrap().unwrap();
        assert_eq!(snapshot.invocations.len(), 2);
        let first = &snapshot.invocations[0];
        assert_eq!(first["invocation_id"], "inv-work-1");
        assert_eq!(first["node_id"], "work-1");
        assert_eq!(first["attempt"], 1);
        assert_eq!(first["role_kind"], "work");
        assert_eq!(first["backend"], "codex");
        let started = first["started_at_ms"].as_i64().unwrap();
        let finished = first["finished_at_ms"].as_i64().unwrap();
        assert!(started > 1_600_000_000_000, "应为毫秒时间戳");
        assert!(finished >= started);
        assert_eq!(first["duration_ms"].as_i64(), Some(finished - started));
        assert_eq!(first["error_kind"], "rate_limited");
        assert_eq!(first["status_code"], 429);
        assert_eq!(first["error"], "upstream 429");
        assert_eq!(first["attempts_used"], 3);
        assert_eq!(first["tool_execution_started"], true);
        assert_eq!(first["retry_after_ms"], 1500);
        let second = &snapshot.invocations[1];
        assert_eq!(second["invocation_id"], "inv-review");
        assert_eq!(second["node_id"], "review-final");
        assert_eq!(second["role_kind"], "review");
        assert_eq!(second["backend"], "claude_code");
        assert!(second["finished_at_ms"].is_null());
        assert!(second["duration_ms"].is_null());
        assert!(second["error_kind"].is_null());
        assert!(second["status_code"].is_null());
        assert_eq!(second["attempts_used"], 1);
        assert_eq!(second["tool_execution_started"], false);
        assert!(second["retry_after_ms"].is_null());
        assert_eq!(snapshot.remaining_invocations, Some(29));
        // 其它 run 的调用不会混入本 run。
        let (_, other_run, _) = store.create_run("s2", "另一任务", "k-snap-2").unwrap();
        assert!(store.snapshot(&other_run).unwrap().unwrap().invocations.is_empty());

        // 预算表：L0=4, L1=8, L2=20；超额饱和到 0；未知难度不估算。
        for (index, (difficulty, used, expected)) in [
            ("L0", 1u32, Some(3u32)),
            ("L1", 8, Some(0)),
            ("L2", 21, Some(0)),
            ("L9", 1, None),
        ]
        .into_iter()
        .enumerate()
        {
            let (_, run_x, _) = store.create_run(&format!("budget-{index}"), "预算", &format!("k-budget-{index}")).unwrap();
            store
                .set_policy(&run_x, &serde_json::json!({"difficulty": difficulty, "risk": "R0"}), 1)
                .unwrap();
            store.add_usage_stats(&run_x, used, 0).unwrap();
            assert_eq!(
                store.snapshot(&run_x).unwrap().unwrap().remaining_invocations,
                expected,
                "difficulty {difficulty} used {used}"
            );
        }
    }

    #[test]
    fn snapshot_new_fields_default_for_old_clients() {
        let (store, _dir) = store();
        let (_, run, _) = store.create_run("s1", "旧客户端兼容", "k-compat").unwrap();
        let snapshot = store.snapshot(&run).unwrap().unwrap();
        let mut value = serde_json::to_value(&snapshot).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in ["plan", "reason_code", "remaining_invocations", "invocations"] {
            assert!(object.contains_key(key), "RunSnapshot 应序列化新字段 {key}");
            object.remove(key);
        }
        // 旧数据/旧快照缺少新字段时反序列化仍成功，并使用空值默认。
        let restored: RunSnapshot = serde_json::from_value(value).unwrap();
        assert!(restored.plan.is_none());
        assert!(restored.reason_code.is_none());
        assert_eq!(restored.remaining_invocations, None);
        assert!(restored.invocations.is_empty());
        assert_eq!(restored.run_id, run);
    }
}
