//! 错误可能包含整个响应体、认证头或带签名的地址。可疑消息整段隐藏，
//! 分类、HTTP 状态码及重试信息由独立字段保留，避免正则只截到密钥的一部分。
use serde_json::Value;

const HIDDEN: &str = "内容包含敏感字段，已隐藏。";

fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-' | '\'' | '"'))
        .collect();
    [
        "authorization",
        "bearer",
        "apikey",
        "accesskey",
        "accesstoken",
        "refreshtoken",
        "password",
        "passwd",
        "secret",
        "cookie:",
        "cookie=",
        "token=",
        "token:",
        "signature=",
        "密钥",
        "密码=",
        "密码:",
    ]
    .iter()
    .any(|key| compact.contains(key))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .any(|part| {
                ["sk-", "rk-", "pk-", "ghp_", "github_pat_"]
                    .iter()
                    .any(|p| part.starts_with(p) && part.len() > 8)
            })
        || lower
            .split("://")
            .skip(1)
            .any(|s| s.split('/').next().is_some_and(|auth| auth.contains('@')))
}

pub fn safe_message(text: &str) -> String {
    if sensitive(text) {
        HIDDEN.to_owned()
    } else {
        super::executor::truncate_utf8(text, 1500)
    }
}

pub fn event_payload(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let clean = if sensitive(&format!("{key}=")) {
                        Value::String("[已隐藏]".into())
                    } else {
                        event_payload(value)
                    };
                    (key.clone(), clean)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(event_payload).collect()),
        Value::String(s) if sensitive(s) => Value::String(HIDDEN.to_owned()),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_secret_values_and_keeps_ordinary_diagnostics() {
        for raw in [
            r#"{"api_key":"TEST_ONLY value"}"#,
            "Authorization: Bearer TEST_ONLY",
            "https://user:TEST_ONLY@example.invalid",
            "token = TEST_ONLY",
            "sk-TEST_ONLY",
        ] {
            assert!(!safe_message(raw).contains("TEST_ONLY"));
        }
        let clean = event_payload(&serde_json::json!({
            "reason_code":"assessment_unavailable","nested":[{"api_key":"TEST_ONLY"}],
            "error":"HTTP 402","task_id":"task-123456789"
        }));
        assert!(!clean.to_string().contains("TEST_ONLY"));
        assert_eq!(clean["error"], "HTTP 402");
        assert_eq!(clean["task_id"], "task-123456789");
    }
}
