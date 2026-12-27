//! 本机的调度选项。每次启动取一次快照，未配置时不开放回写和额外渠道。
use serde::{Deserialize, Serialize};
use tauri::Emitter;

const KEY: &str = "orchestration_safety_options";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOnlyChannel {
    #[default]
    Auto,
    DirectApi,
    ClaudeCode,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyOptions {
    read_only_channel: ReadOnlyChannel,
    allow_assessment_fallback: bool,
    allow_workspace_apply: bool,
}

impl SafetyOptions {
    fn normalized(mut self) -> Self {
        self.allow_assessment_fallback &= self.read_only_channel == ReadOnlyChannel::Auto;
        self
    }

    pub fn policy(self) -> super::policy::PolicyConfig {
        super::policy::PolicyConfig {
            allow_workspace_apply: self.allow_workspace_apply,
            allow_assessment_fallback: self.normalized().allow_assessment_fallback,
            ..Default::default()
        }
    }

    pub fn channel(self, worker: &str, direct: bool, claude: bool) -> String {
        match self.read_only_channel {
            ReadOnlyChannel::DirectApi if direct => "direct_api".into(),
            ReadOnlyChannel::ClaudeCode if claude => "claude_code".into(),
            ReadOnlyChannel::Auto => super::select_review_backend(worker, direct, claude),
            _ => String::new(),
        }
    }
}

pub async fn load(state: &crate::AppState) -> Result<SafetyOptions, String> {
    let raw = state
        .db
        .lock()
        .await
        .get_setting(KEY)
        .map_err(|e| e.to_string())?;
    raw.map(|s| {
        serde_json::from_str::<SafetyOptions>(&s)
            .map(SafetyOptions::normalized)
            .map_err(|_| "智能调度选项无效，请重新保存设置".to_string())
    })
    .unwrap_or_else(|| Ok(SafetyOptions::default()))
}

#[tauri::command]
pub async fn get_orchestration_options(
    state: tauri::State<'_, crate::AppState>,
) -> Result<SafetyOptions, String> {
    load(&state).await
}

#[tauri::command]
pub async fn set_orchestration_options(
    options: SafetyOptions,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
) -> Result<SafetyOptions, String> {
    let options = options.normalized();
    let raw = serde_json::to_string(&options).map_err(|e| e.to_string())?;
    state
        .db
        .lock()
        .await
        .save_setting(KEY, &raw)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("orchestration-options-changed", options);
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_channel_never_falls_through() {
        let pinned: SafetyOptions = serde_json::from_str(
            r#"{"read_only_channel":"direct_api","allow_assessment_fallback":true}"#,
        )
        .unwrap();
        assert!(pinned.channel("codex", false, true).is_empty());
        assert_eq!(pinned.channel("claude_code", true, true), "direct_api");
        assert!(!pinned.policy().allow_assessment_fallback);
        assert!(!SafetyOptions::default().policy().allow_workspace_apply);
        assert!(!SafetyOptions::default().policy().allow_assessment_fallback);
        assert!(serde_json::from_str::<SafetyOptions>(r#"{"read_only_channel":"codex"}"#).is_err());
    }
}
