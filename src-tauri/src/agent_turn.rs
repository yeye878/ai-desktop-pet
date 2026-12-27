use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub struct TurnOutput {
    pub text: String,
    pub thinking: String,
}

/// 结构化错误分类：重试/备用/受阻判断只看这里的类型与状态码，禁止靠整段异常文本猜测。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnErrorKind {
    Aborted,
    /// 身份、授权或权限错误（401 / 403）。
    Auth,
    /// 账户/计费类错误（402 等）。只记录服务商错误码，不直接断定“余额不足”。
    Account,
    /// 请求参数/端点等确定性错误（400 / 404 / 413 / 422 等）。
    Request,
    /// 429 限流。
    RateLimited,
    /// 请求超时 / 首包超时 / 流空闲超时。
    Timeout,
    /// 连接失败、断流等网络层错误。
    Network,
    /// 暂时性 5xx。
    Server,
    /// 响应格式/协议异常（HTML 响应、SSE 错误事件等）。
    Protocol,
    Unknown,
}

impl TurnErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aborted => "aborted",
            Self::Auth => "auth",
            Self::Account => "account",
            Self::Request => "request",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Server => "server",
            Self::Protocol => "protocol",
            Self::Unknown => "unknown",
        }
    }

    /// 确定性错误：原样重试没有意义，只能换合规的只读备用后端或交给用户处理。
    pub fn is_deterministic(self) -> bool {
        matches!(self, Self::Auth | Self::Account | Self::Request)
    }

    /// 暂时性错误：可在额度内重试一次或换备用后端一次。
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::RateLimited | Self::Timeout | Self::Network | Self::Server)
    }
}

/// HTTP 状态码 → 错误类型（流式/非流式共用）。分类只看状态码，不看响应文本。
pub fn classify_http_status(status: u16) -> TurnErrorKind {
    match status {
        401 | 403 => TurnErrorKind::Auth,
        402 => TurnErrorKind::Account,
        408 => TurnErrorKind::Timeout,
        429 => TurnErrorKind::RateLimited,
        500..=599 => TurnErrorKind::Server,
        400..=499 => TurnErrorKind::Request,
        _ => TurnErrorKind::Unknown,
    }
}

/// 解析 Retry-After / retry-after-ms 提示（只接受非负数字；HTTP-date 等复杂形式忽略）。
pub fn retry_after_ms_from_headers(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Some(ms);
    }
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1000))
}

#[derive(Debug)]
pub struct TurnError {
    pub message: String,
    pub thinking: String,
    pub partial_text: String,
    pub aborted: bool,
    /// 结构化错误类型；旧调用方只设置 message 时默认 Unknown。
    pub kind: TurnErrorKind,
    pub status_code: Option<u16>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    /// 本轮调用已消耗的底层请求尝试次数（含首次）。
    pub attempts_used: u32,
    /// 出错前是否已经发起工具执行；已发起写操作后断流时不得盲目重放。
    pub tool_execution_started: bool,
}

impl TurnError {
    pub fn failed(message: impl Into<String>, thinking: &str) -> Self {
        Self {
            message: message.into(),
            thinking: thinking.into(),
            partial_text: String::new(),
            aborted: false,
            kind: TurnErrorKind::Unknown,
            status_code: None,
            retryable: false,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
        }
    }

    /// 由结构化分类构造（HTTP / 网络 / 超时等）。
    pub fn classified(
        message: impl Into<String>,
        thinking: &str,
        kind: TurnErrorKind,
        status_code: Option<u16>,
        retry_after_ms: Option<u64>,
    ) -> Self {
        let mut error = Self::failed(message, thinking);
        error.kind = kind;
        error.status_code = status_code;
        error.retryable = kind.is_retryable();
        error.retry_after_ms = retry_after_ms;
        error
    }

    /// 失败时附带已经输出的正文：出错前模型已经回答的部分不该随错误一起丢掉。
    pub fn with_partial_text(mut self, text: &str) -> Self {
        self.partial_text = text.to_string();
        self
    }

    pub fn with_kind(mut self, kind: TurnErrorKind) -> Self {
        self.kind = kind;
        self.retryable = kind.is_retryable();
        self
    }

    pub fn with_status(mut self, status_code: u16) -> Self {
        self.status_code = Some(status_code);
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_retry_after(mut self, retry_after_ms: Option<u64>) -> Self {
        self.retry_after_ms = retry_after_ms;
        self
    }

    pub fn with_attempts(mut self, attempts_used: u32) -> Self {
        self.attempts_used = attempts_used.max(1);
        self
    }

    pub fn with_tool_execution(mut self, started: bool) -> Self {
        self.tool_execution_started = started;
        self
    }

    pub fn aborted(text: &str, thinking: &str) -> Self {
        Self {
            message: "已停止协同".into(),
            thinking: thinking.into(),
            partial_text: text.into(),
            aborted: true,
            kind: TurnErrorKind::Aborted,
            status_code: None,
            retryable: false,
            retry_after_ms: None,
            attempts_used: 1,
            tool_execution_started: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classification_is_deterministic_and_does_not_interpret_402_as_balance() {
        for (status, expected) in [
            (400, TurnErrorKind::Request),
            (401, TurnErrorKind::Auth),
            (402, TurnErrorKind::Account),
            (403, TurnErrorKind::Auth),
            (404, TurnErrorKind::Request),
            (408, TurnErrorKind::Timeout),
            (413, TurnErrorKind::Request),
            (422, TurnErrorKind::Request),
            (429, TurnErrorKind::RateLimited),
            (500, TurnErrorKind::Server),
            (502, TurnErrorKind::Server),
            (503, TurnErrorKind::Server),
        ] {
            assert_eq!(classify_http_status(status), expected, "status {status}");
        }
        let error = TurnError::classified("API 返回错误 402", "", TurnErrorKind::Account, Some(402), None);
        assert!(error.kind.is_deterministic());
        assert!(!error.retryable);
        assert!(!error.message.contains("余额不足"));
        assert_eq!(TurnError::failed("plain", "").kind, TurnErrorKind::Unknown);
        assert_eq!(TurnError::aborted("", "").kind, TurnErrorKind::Aborted);
    }

    #[test]
    fn retry_after_headers_parse_seconds_and_milliseconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after_ms_from_headers(&headers), Some(3000));
        headers.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(retry_after_ms_from_headers(&headers), Some(250));
        let mut date_only = reqwest::header::HeaderMap::new();
        date_only.insert(reqwest::header::RETRY_AFTER, "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap());
        assert_eq!(retry_after_ms_from_headers(&date_only), None);
    }
}
