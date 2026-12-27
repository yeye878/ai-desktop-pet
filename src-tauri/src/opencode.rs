//! OpenCode v1 CLI. Only ordinary conversations may resume an explicit session.
//! Role invocations and work nodes never continue a user's most recent terminal session.
use crate::{
    agent_models::{AgentModelCatalog, AgentModelOption},
    cli_activity::ToolEvent,
    openclaw::StreamParseState,
    orchestration::{diagnostics::safe_message, executor::truncate_utf8},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tauri::Manager;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

type Error = Box<dyn std::error::Error + Send + Sync>;

fn find_cli() -> Result<PathBuf, String> {
    let mut paths: Vec<_> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        paths.extend([
            home.join(".opencode/bin"),
            home.join(".local/bin"),
            home.join(".bun/bin"),
        ]);
    }
    if let Some(data) = dirs::data_dir() {
        paths.push(data.join("npm"));
    }
    // Launch the actual npm binary, never interpolate a prompt into a command shell.
    #[cfg(windows)]
    let names = ["opencode.exe", "node_modules/opencode-ai/bin/opencode.exe"];
    #[cfg(not(windows))]
    let names = ["opencode"];
    for path in paths.iter().filter(|p| p.is_absolute()) {
        for name in names {
            let file = path.join(name);
            if file.is_file() {
                return Ok(file);
            }
        }
    }
    Err("未找到本机 OpenCode CLI，可安装已验证的 npm install -g opencode-ai@1.19.5 后刷新。".into())
}

pub fn is_cli_available() -> bool {
    find_cli().is_ok()
}

fn command(path: &Path) -> Command {
    let mut cmd = crate::cli_launch::command(path);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd.kill_on_drop(true)
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    cmd
}

pub fn workspace_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|p| p.join("opencode-workspace"))
        .map_err(|e| e.to_string())
}

fn config_dir() -> Result<PathBuf, String> {
    let absolute = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("OPENCODE_CONFIG_DIR")
        .or_else(|| {
            absolute("XDG_CONFIG_HOME")
                .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
                .map(|dir| dir.join("opencode"))
        })
        .ok_or_else(|| "无法确定本机 OpenCode 配置目录".into())
}

pub fn open_config() -> Result<(), String> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let opener = "explorer.exe";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(any(windows, target_os = "macos")))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct Status {
    installed: bool,
    version: String,
    executable: String,
    workspace: String,
    error: String,
}

pub async fn check_status(app: &tauri::AppHandle) -> Result<Status, String> {
    let mut status = Status {
        installed: false,
        executable: String::new(),
        version: String::new(),
        workspace: workspace_dir(app)?.display().to_string(),
        error: String::new(),
    };
    let path = match find_cli() {
        Ok(p) => p,
        Err(e) => {
            status.error = e;
            return Ok(status);
        }
    };
    status.executable = path.display().to_string();
    match tokio::time::timeout(
        Duration::from_secs(8),
        command(&path).arg("--version").output(),
    )
    .await
    {
        Ok(Ok(out)) if out.status.success() => {
            status.version = String::from_utf8_lossy(&out.stdout).trim().to_string();
            status.installed = true;
        }
        Ok(Err(e)) => status.error = e.to_string(),
        _ => status.error = "OpenCode 版本探测失败或超时，请检查 opencode --version。".into(),
    }
    Ok(status)
}

fn valid_model(model: &str) -> bool {
    !model.starts_with('-')
        && model
            .split_once('/')
            .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        && model
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./:~+@".contains(c))
}

fn parse_models(text: &str) -> Result<AgentModelCatalog, String> {
    let mut result = AgentModelCatalog::empty("opencode");
    let mut seen = HashSet::new();
    for id in text.lines().map(str::trim).filter(|m| valid_model(m)) {
        if !seen.insert(id) {
            continue;
        }
        let (provider, name) = id.split_once('/').unwrap();
        result.models.push(AgentModelOption {
            id: id.into(),
            name: name.into(),
            provider: Some(provider.into()),
            provider_label: Some(provider.into()),
            description: None,
            default_effort: String::new(),
            efforts: vec![],
        });
    }
    if result.models.is_empty() {
        return Err("未列出可用模型，请在终端检查 opencode models 和服务商配置。".into());
    }
    Ok(result)
}

pub async fn model_catalog() -> Result<AgentModelCatalog, String> {
    list_models(&mut command(&find_cli()?)).await
}

async fn list_models(cmd: &mut Command) -> Result<AgentModelCatalog, String> {
    let out = cmd
        .args(["models", "--pure"])
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("读取 OpenCode 模型失败，请在终端检查 opencode models。".into());
    }
    parse_models(&String::from_utf8_lossy(&out.stdout))
}

fn valid_session(id: &str) -> bool {
    id.starts_with("ses_")
        && id.len() > 4
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

fn run_args(
    session: Option<&str>,
    model: Option<&str>,
    variant: Option<&str>,
) -> Result<Vec<String>, Error> {
    let mut args = ["run", "--format", "json", "--thinking", "--pure"]
        .map(str::to_owned)
        .to_vec();
    if let Some(id) = session {
        if !valid_session(id) {
            return Err("OpenCode 续接会话 ID 无效，请新建会话。".into());
        }
        args.extend(["--session".into(), id.into()]);
    }
    if let Some(id) = model.map(str::trim).filter(|s| !s.is_empty()) {
        if !valid_model(id) {
            return Err("OpenCode 模型须为 provider/model 格式。".into());
        }
        args.extend(["--model".into(), id.into()]);
    }
    if let Some(id) = variant.map(str::trim).filter(|s| !s.is_empty()) {
        if id.starts_with('-') || !id.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)) {
            return Err("OpenCode 模型变体参数无效".into());
        }
        args.extend(["--variant".into(), id.into()]);
    }
    Ok(args)
}

pub async fn spawn(
    app: &tauri::AppHandle,
    workspace: Option<&Path>,
    message: &str,
    system: &str,
    session: Option<&str>,
    model: Option<&str>,
    variant: Option<&str>,
) -> Result<Child, Error> {
    let dir = match workspace {
        Some(path) => path.to_path_buf(),
        None => workspace_dir(app)?,
    };
    let mut cmd = command(&find_cli()?);
    start(&mut cmd, &dir, message, system, session, model, variant).await
}

async fn start(
    cmd: &mut Command,
    dir: &Path,
    message: &str,
    system: &str,
    session: Option<&str>,
    model: Option<&str>,
    variant: Option<&str>,
) -> Result<Child, Error> {
    std::fs::create_dir_all(dir)?;
    let mut child = cmd
        .args(run_args(session, model, variant)?)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("无法打开 OpenCode 输入")?;
    let prompt = format!("【桌宠角色与规则】\n{system}\n\n【用户消息】\n{message}");
    tokio::time::timeout(Duration::from_secs(20), async {
        stdin.write_all(prompt.as_bytes()).await?;
        stdin.shutdown().await
    })
    .await??;
    Ok(child)
}

fn tool_event(part: &Value) -> Option<ToolEvent> {
    let state = &part["state"];
    let tool = part["tool"].as_str()?;
    let args = &state["input"];
    let id = part["callID"].as_str().or_else(|| part["id"].as_str())?;
    let exit_code = state["metadata"]["exit"].as_i64();
    let failed = match state["status"].as_str()? {
        "completed" => exit_code.is_some_and(|c| c != 0),
        "error" => true,
        _ => return None,
    };
    let time = &state["time"];
    let duration_ms = time["end"]
        .as_u64()
        .zip(time["start"].as_u64())
        .map(|(end, start)| end.saturating_sub(start));
    let command = args["command"].as_str().map(str::to_owned);
    let path = args["filePath"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .map(str::to_owned);
    let output = state["error"].as_str().or_else(|| state["output"].as_str());
    Some(ToolEvent {
        id: id.into(),
        tool_name: tool.into(),
        status: if failed { "failed" } else { "completed" }.into(),
        arguments: args.to_string(),
        summary: state["title"]
            .as_str()
            .or_else(|| args["description"].as_str())
            .unwrap_or(tool)
            .into(),
        command,
        path,
        duration_ms,
        exit_code,
        output: output.map(|s| truncate_utf8(s, 6000)),
        // OpenCode reports tool completion even when bash exits non-zero.
        adapter_success: if failed {
            Some(false)
        } else {
            exit_code.map(|code| code == 0)
        },
        ..Default::default()
    })
}

#[derive(Default)]
struct Events {
    seen: HashSet<String>,
    stopped: bool,
    has_step_text: bool,
    permission_rejected: bool,
}

impl Events {
    fn event(
        &mut self,
        state: &mut StreamParseState,
        value: &Value,
        on_thinking: &mut impl FnMut(&str),
        on_text: &mut impl FnMut(&str),
        on_tool: &mut impl FnMut(&ToolEvent),
    ) {
        if state.is_error {
            return;
        }
        let kind = value["type"].as_str().unwrap_or_default();
        if kind == "error" {
            let err = &value["error"];
            let message = err["data"]["message"]
                .as_str()
                .or_else(|| err["message"].as_str())
                .or_else(|| err.as_str())
                .or_else(|| err["name"].as_str())
                .unwrap_or("OpenCode 返回错误");
            state.is_error = true;
            state.error_msg = Some(safe_message(message));
            return;
        }
        if !matches!(
            kind,
            "step_start" | "step_finish" | "tool_use" | "text" | "reasoning"
        ) {
            return;
        }
        let part = &value["part"];
        let sid = value["sessionID"].as_str().unwrap_or_default();
        if !valid_session(sid)
            || state.session_id.as_deref().is_some_and(|id| id != sid)
            || part["sessionID"].as_str().is_some_and(|id| id != sid)
        {
            state.is_error = true;
            state.error_msg = Some("OpenCode 返回了不匹配的会话标识。".into());
            return;
        }
        state.session_id.get_or_insert_with(|| sid.into());
        if let Some(id) = part["id"].as_str() {
            if !self.seen.insert(format!("{kind}:{id}")) {
                return;
            }
        }
        match kind {
            "step_start" => {
                self.stopped = false;
                self.has_step_text = false;
                crate::orchestration::executor::count_model_request();
            }
            "step_finish" => self.stopped = part["reason"] == "stop" && self.has_step_text,
            "tool_use" => {
                self.permission_rejected |= part["state"]["status"] == "error"
                    && part["state"]["error"].as_str().is_some_and(|error| {
                        error.contains("rejected permission to use this specific tool call")
                    });
                if let Some(event) = tool_event(part) {
                    on_tool(&event);
                }
            }
            "text" | "reasoning" => {
                let Some(text) = part["text"].as_str() else {
                    return;
                };
                let reasoning = kind == "reasoning";
                let buf = if reasoning {
                    &mut state.full_thinking
                } else {
                    &mut state.full_text
                };
                if !buf.is_empty() && !buf.ends_with('\n') {
                    buf.push('\n');
                }
                let offset = if reasoning {
                    state.thinking_len
                } else {
                    state.text_len
                };
                buf.push_str(text);
                if reasoning {
                    on_thinking(&buf[offset..]);
                    state.thinking_len = buf.len();
                } else {
                    self.has_step_text |= !text.trim().is_empty();
                    on_text(&buf[offset..]);
                    state.text_len = buf.len();
                }
            }
            _ => {}
        }
    }

    fn finish(&self, state: &mut StreamParseState, success: bool, stderr: &str) {
        state.completed =
            success && self.stopped && !state.is_error && !state.full_text.trim().is_empty();
        if !state.completed {
            state.is_error = true;
            state.error_msg.get_or_insert_with(|| {
                if self.permission_rejected ||
                    (stderr.contains("permission requested:") && stderr.contains("auto-rejecting"))
                {
                    "OpenCode 已拒绝需要确认的操作。当前为非交互模式，请检查本机权限配置或改用终端确认。".into()
                } else if stderr.to_ascii_lowercase().contains("session not found") {
                    "OpenCode 会话不存在".into()
                } else if !success && !stderr.trim().is_empty() {
                    safe_message(stderr.trim())
                } else {
                    "OpenCode 未返回完整答复，请检查本机模型、登录状态和 CLI 版本。".into()
                }
            });
        }
    }
}

pub async fn read_stream_with_activity(
    child: &mut Child,
    expected_session: Option<&str>,
    mut on_thinking: impl FnMut(&str),
    mut on_text: impl FnMut(&str),
    mut on_tool: impl FnMut(&ToolEvent),
) -> Result<StreamParseState, Error> {
    let stdout = child.stdout.take().ok_or("无法读取 OpenCode 输出")?;
    let mut stderr = child.stderr.take().ok_or("无法读取 OpenCode 诊断信息")?;
    let diagnostics = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(16384).read_to_end(&mut buf).await;
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut state = StreamParseState::new();
    state.session_id = expected_session.map(str::to_owned);
    let mut events = Events::default();
    let mut lines = BufReader::new(stdout).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e.into());
            }
        };
        match serde_json::from_str::<Value>(&line) {
            Ok(value) => events.event(
                &mut state,
                &value,
                &mut on_thinking,
                &mut on_text,
                &mut on_tool,
            ),
            Err(_) if line.trim_start().starts_with('{') => {
                state.is_error = true;
                state.error_msg = Some("OpenCode JSON 事件不完整。".into());
            }
            _ => {}
        }
    }
    let status = child.wait().await?;
    let stderr = diagnostics.await.unwrap_or_default();
    events.finish(&mut state, status.success(), &stderr);
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn models_use_full_provider_id_and_no_implicit_resume_or_auto_approval() {
        let catalog = parse_models("notice\np1/a\np2/a\np1/a\np2/sub/model\n").unwrap();
        assert_eq!(catalog.models.len(), 3);
        assert_eq!(catalog.models[1].id, "p2/a");
        let args = run_args(None, Some("p2/a"), None).unwrap();
        assert!(!args
            .iter()
            .any(|arg| ["--continue", "--session", "--auto"].contains(&arg.as_str())));
        assert!(run_args(Some("--continue"), None, None).is_err());
        assert!(run_args(None, Some("--auto"), None).is_err());
        assert!(run_args(Some("ses_A1"), Some("p2/a"), Some("high"))
            .unwrap()
            .windows(2)
            .any(|w| w == ["--session", "ses_A1"]));
    }

    #[test]
    fn nonzero_or_missing_exit_is_never_command_success() {
        for (status, exit, expected) in [
            ("completed", Some(7), Some(7)),
            ("completed", None, None),
            ("completed", Some(0), Some(0)),
            ("error", None, Some(1)),
        ] {
            let event = tool_event(&json!({"tool":"bash","callID":"a","state":{"status":status,
                "metadata":{"exit":exit},"output":"PASS","input":{"command":"npm test"}}}))
            .unwrap();
            assert_eq!(
                crate::orchestration::executor::infer_cli_exit_code(&event, true),
                expected
            );
        }
    }

    #[test]
    fn events_separate_reasoning_dedupe_and_reject_partial_or_foreign_turns() {
        let mut state = StreamParseState::new();
        let mut events = Events::default();
        let mut answer = String::new();
        for (kind, id, text) in [
            ("reasoning", "1", "分析"),
            ("text", "2", "答复"),
            ("text", "2", "答复"),
            ("text", "3", "第二段"),
        ] {
            events.event(
                &mut state,
                &json!({"type":kind,"sessionID":"ses_demo","part":{"id":id,"text":text}}),
                &mut |_| {},
                &mut |s| answer.push_str(s),
                &mut |_| {},
            );
        }
        assert_eq!(answer, "答复\n第二段");
        assert_eq!(state.full_thinking, "分析");
        assert_eq!(state.full_text, answer);
        events.event(
            &mut state,
            &json!({"type":"step_finish","sessionID":"ses_demo","part":{"reason":"tool-calls"}}),
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
        );
        events.finish(&mut state, true, "");
        assert!(state.is_error);
        for event in [
            json!({"type":"text","sessionID":"ses_other","part":{"text":"wrong"}}),
            json!({"type":"error","error":{"data":{"message":"api_key=demo_token_1234"}}}),
        ] {
            let mut state = StreamParseState::new();
            state.session_id = Some("ses_demo".into());
            events.event(
                &mut state,
                &event,
                &mut |_| {},
                &mut |_| panic!(),
                &mut |_| {},
            );
            events.finish(&mut state, true, "");
            assert!(state.is_error && !state.error_msg.unwrap().contains("demo_token_1234"));
        }
    }

    #[test]
    fn denied_permission_with_zero_cli_exit_has_a_specific_diagnostic() {
        let mut state = StreamParseState::new();
        let mut events = Events::default();
        let value = json!({"type":"tool_use","sessionID":"ses_demo","part":{
            "tool":"bash","callID":"task","state":{"status":"error",
            "error":"The user rejected permission to use this specific tool call."}
        }});
        events.event(&mut state, &value, &mut |_| {}, &mut |_| {}, &mut |e| {
            assert_eq!(e.status, "failed");
        });
        events.finish(&mut state, true, "");
        assert!(!state.completed && state.is_error);
        assert!(state.error_msg.unwrap().contains("非交互模式"));
    }

    #[test]
    fn tool_preamble_without_a_final_answer_is_incomplete() {
        let mut state = StreamParseState::new();
        let mut events = Events::default();
        for (kind, part) in [
            ("step_start", json!({})),
            ("text", json!({"text": "先检查文件"})),
            ("step_finish", json!({"reason": "tool-calls"})),
            ("step_start", json!({})),
            ("step_finish", json!({"reason": "stop"})),
        ] {
            events.event(
                &mut state,
                &json!({"type":kind,"sessionID":"ses_demo","part":part}),
                &mut |_| {},
                &mut |_| {},
                &mut |_| {},
            );
        }
        events.finish(&mut state, true, "");
        assert!(state.is_error && !state.completed);
    }

    #[tokio::test]
    #[ignore = "requires local OpenCode v1 and Node, loopback provider only"]
    async fn mock_provider_round_trip() {
        let home =
            std::env::temp_dir().join(format!("pet-opencode-{}", uuid::Uuid::new_v4().simple()));
        let dir = home.join("workspace");
        std::fs::create_dir_all(&dir).unwrap();
        let mut server = Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../scripts/dsh-mock-provider.cjs"
            ))
            .arg("--opencode")
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let banner = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let port: u16 = banner.split_whitespace().last().unwrap().parse().unwrap();
        let mut config = json!({"model":"pet/mock","small_model":"pet/mock","enabled_providers":["pet"],"snapshot":false,
            "provider":{"pet":{"npm":"@ai-sdk/openai-compatible","name":"pet",
              "options":{"baseURL":format!("http://127.0.0.1:{port}/v1"),"apiKey":"mock"},
              "models":{"mock":{"name":"mock"}}}}});
        let test_command = |config: &Value| {
            let mut cmd = command(&find_cli().unwrap());
            cmd.env_clear();
            for key in ["PATH", "SystemRoot", "ComSpec", "PATHEXT", "SHELL"] {
                if let Some(val) = std::env::var_os(key) {
                    cmd.env(key, val);
                }
            }
            for key in [
                "HOME",
                "USERPROFILE",
                "APPDATA",
                "LOCALAPPDATA",
                "OPENCODE_TEST_HOME",
                "TEMP",
                "TMP",
            ] {
                cmd.env(key, &home);
            }
            for key in ["DATA", "CONFIG", "CACHE", "STATE"] {
                cmd.env(format!("XDG_{key}_HOME"), home.join(key));
            }
            cmd.env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
                .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
                .env("OPENCODE_CONFIG_CONTENT", config.to_string());
            cmd.current_dir(&dir);
            cmd
        };
        let catalog = list_models(&mut test_command(&config)).await.unwrap();
        assert!(catalog.models.iter().any(|m| m.id == "pet/mock"));

        let mut sid = None;
        for turn in 0..4 {
            // The last turn uses the same directory but no session ID and an ask-only rule.
            if turn == 3 {
                config["permission"] = json!({"bash":"ask"});
            }
            let mut cmd = test_command(&config);
            let resume = if turn == 1 { sid.as_deref() } else { None };
            let message = match turn {
                0 => "中文 PET-MARKER-FIRST-TURN-1 USE_TOOL",
                1 => "PET-MARKER-SECOND",
                2 => "PET-MARKER-INDEPENDENT",
                _ => "PET-MARKER-ASK USE_TOOL",
            };
            let mut child = start(
                &mut cmd,
                &dir,
                message,
                "测试",
                resume,
                Some("pet/mock"),
                None,
            )
            .await
            .unwrap();
            let mut tools = vec![];
            let mut text = String::new();
            let state = tokio::time::timeout(
                Duration::from_secs(60),
                read_stream_with_activity(
                    &mut child,
                    resume,
                    |_| {},
                    |s| text.push_str(s),
                    |e| tools.push(e.clone()),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            if turn == 3 {
                // v1 may exit 0 after rejecting an ask. Do not report the turn as complete.
                assert!(state.is_error && !state.completed);
                assert!(state
                    .error_msg
                    .as_deref()
                    .unwrap_or_default()
                    .contains("拒绝"));
                assert!(tools
                    .iter()
                    .any(|e| e.tool_name == "bash" && e.status == "failed"));
                assert!(!tools.iter().any(|e| e.exit_code == Some(0)));
                continue;
            }
            assert!(state.completed, "turn {turn}: {:?}", state.error_msg);
            assert_eq!(text, state.full_text);
            assert!(!state.full_thinking.is_empty());
            if turn == 0 {
                assert!(
                    text.contains("seen1=no") && text.contains("pet-tool-check"),
                    "{text}"
                );
                assert!(tools
                    .iter()
                    .any(|e| e.tool_name == "bash" && e.exit_code == Some(0)));
                sid = Some(state.session_id.unwrap());
            } else if turn == 1 {
                assert_eq!(state.session_id, sid);
                assert!(text.contains("seen1=yes"), "{text}");
            } else {
                assert_ne!(state.session_id, sid);
                assert!(text.contains("seen1=no"), "{text}");
                assert!(tools.is_empty());
            }
        }
        let _ = server.kill().await;
        std::fs::remove_dir_all(home).unwrap();
    }
}
