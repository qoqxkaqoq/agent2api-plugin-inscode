//! 上游错误分类与统一 `Error` 构造。
//!
//! 严格对齐主程序 `plugin_host/wasm/errors.rs` 的协议约束：
//! - 不设置白名单外的 `credential_scope`（尤其 `"access"` 会被宿主整包改判为 `plugin_protocol_error`）；
//! - `status` 始终落在 `400..=599`，`message` 截断到 8 KiB 内（宿主上限 16 KiB）；
//! - `reset_at` 只传经过单位归一与未来时间校验的毫秒时间戳；
//! - 识别 taotoken 的 OpenAI 风格 `error` 与 Spring `code/msg/err` 信封、非 JSON 文本体与字符串 code。

use agent2api_wasm_sdk::{self as sdk, json, Error, Value};

use super::time;


fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str().and_then(|raw| raw.trim().parse().ok()))
}

fn embedded_doc(body: &Value) -> Option<Value> {
    body.as_str()
        .and_then(|text| serde_json::from_str::<Value>(text.trim()).ok())
        .filter(Value::is_object)
}

fn searchable_text(body: &Value, doc: &Value) -> String {
    match body.as_str() {
        Some(text) => format!("{}\n{}", text, doc.to_string()).to_ascii_lowercase(),
        None => doc.to_string().to_ascii_lowercase(),
    }
}

fn status_in(value: &Value) -> Option<u16> {
    ["status", "error_code", "code"].iter().filter_map(|key| integer(&value[*key]))
        .filter_map(|value| u16::try_from(value).ok()).find(|status| (400..600).contains(status))
}

/// 在顶层、`error` 对象与 `detail` 对象中查找 HTTP 业务状态码（400..=599）。
pub fn status(body: &Value) -> Option<u16> {
    let doc = embedded_doc(body).unwrap_or_else(|| body.clone());
    status_in(&doc)
        .or_else(|| status_in(&doc["error"]))
        .or_else(|| status_in(&doc["detail"]))
}

fn meaningful_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_u64() != Some(0),
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn is_error_code_string(value: &Value) -> bool {
    let Some(text) = value.as_str().map(str::trim) else { return false };
    if text.is_empty() { return false; }
    if let Ok(number) = text.parse::<i64>() {
        return number != 0 && !(200..300).contains(&number);
    }
    !matches!(text.to_ascii_uppercase().as_str(), "SUCCESS" | "OK")
}

pub fn business_error(body: &Value) -> bool {
    let doc = embedded_doc(body);
    let value = doc.as_ref().unwrap_or(body);
    if let Some(text) = value.as_str() {
        let lower = text.to_ascii_lowercase();
        return lower.contains("invalid_client_signature");
    }
    if !value.is_object() { return false; }
    meaningful_value(&value["error"])
        || (value["detail"].is_object() && (meaningful_value(&value["detail"]["code"])
            || meaningful_value(&value["detail"]["error"])))
        || ["error_code", "code"].iter().any(|key| integer(&value[*key])
            .is_some_and(|code| code != 0 && !(200..300).contains(&code)))
        || ["error_code", "code"].iter().any(|key| is_error_code_string(&value[*key]))
        || value["success"] == false
}

fn extract_message(doc: &Value, fallback_raw: Option<&str>) -> String {
    for candidate in [
        doc.get("message"), doc.get("msg"), doc.get("error_message"),
        doc.get("error").and_then(|e| e.get("message")),
        doc.get("error").and_then(|e| e.get("msg")),
        doc.get("detail").and_then(|d| d.get("message")),
        doc.get("detail").and_then(|d| d.get("msg")),
    ].into_iter().flatten().filter_map(Value::as_str) {
        let text = candidate.trim();
        if !text.is_empty() { return append_err_detail(text, doc); }
    }
    for key in ["error", "detail"] {
        if let Some(text) = doc[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return text.to_string();
        }
    }
    if let Some(raw) = fallback_raw.map(str::trim).filter(|s| !s.is_empty()) {
        if !raw.starts_with('<') { return raw.chars().take(600).collect(); }
    }
    String::new()
}

fn append_err_detail(message: &str, doc: &Value) -> String {
    // Spring 异常信封里 msg 常是“程序异常”，具体原因放在 err。
    if message.contains("异常") {
        if let Some(detail) = doc["err"].as_str().map(str::trim).filter(|s| !s.is_empty() && *s != message) {
            return format!("{message}：{detail}");
        }
    }
    message.to_string()
}

pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes { return text.to_string(); }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) { end -= 1; }
    text[..end].to_string()
}

fn content_blocked_marker(doc: &Value) -> bool {
    for candidate in [
        doc.get("code"), doc.get("error_code"), doc.get("type"),
        doc.get("error").and_then(|e| e.get("code")),
        doc.get("error").and_then(|e| e.get("type")),
    ].into_iter().flatten().filter_map(Value::as_str) {
        let code = candidate.trim().to_ascii_lowercase();
        if matches!(code.as_str(),
            "content_filter" | "content_blocked" | "content_policy_violation"
                | "content_policy_rejected" | "prohibited_content" | "safety") {
            return true;
        }
    }
    false
}

fn signature_marker(lower: &str, doc: &Value) -> bool {
    let code_hit = ["code", "error_code", "type"]
        .iter().filter_map(|k| doc[k].as_str())
        .chain(doc["error"]["code"].as_str())
        .chain(doc["error"]["type"].as_str())
        .any(|code| code.eq_ignore_ascii_case("invalid_client_signature"));
    code_hit || lower.contains("invalid_client_signature") || lower.contains("client signature")
}

fn quota_code_marker(doc: &Value) -> bool {
    [doc.get("code"), doc.get("error_code"), doc.get("error").and_then(|e| e.get("code"))]
        .into_iter().flatten().filter_map(Value::as_str).any(|code| {
            matches!(code.trim().to_ascii_lowercase().as_str(),
                "insufficient_quota" | "quota_exhausted" | "quota_exceeded" | "rate_limit_exceeded"
                    | "usage_limit_reached" | "too_many_requests")
        })
}

pub fn classify(http_status: u16, body: &Value) -> Value {
    let doc_owned = embedded_doc(body);
    let doc = doc_owned.as_ref().unwrap_or(body);
    let lower = searchable_text(body, doc);
    let message = extract_message(doc, body.as_str());
    // 外层是明确 4xx 真实 HTTP 状态时优先保留；5xx/2xx/占位状态下若 body 带有明确 HTTP 业务状态码则采用。
    let status = if (400..500).contains(&http_status) { http_status }
        else { self::status(doc).unwrap_or(http_status) };
    let status = if (400..600).contains(&status) { status } else { 502 };
    let now_ms = sdk::now();

    let (kind, status, text) = if content_blocked_marker(doc) {
        ("content_blocked", 403, if message.is_empty() {
            "InsCode 上游内容审核未通过（content_filter）".to_string()
        } else {
            format!("InsCode 上游内容审核未通过：{message}")
        })
    } else if signature_marker(&lower, doc) {
        ("token_expired", 401, "InsCode 客户端签名被拒绝（sign_key 可能已轮换），将尝试刷新签名密钥".to_string())
    } else if status == 401 || (status == 403 && (lower.contains("unauthorized") || lower.contains("invalid token")
        || lower.contains("incorrect api key") || lower.contains("provide an api key"))) {
        let detail = if message.is_empty() { String::new() } else { format!("：{message}") };
        ("token_expired", 401, format!("InsCode 登录凭证无效或已过期，请检查 API Key 或重新登录{detail}"))
    } else if status == 429 || quota_code_marker(doc) {
        let suffix = if message.is_empty() { String::new() } else { format!("（{message}）") };
        ("quota_limited", 429, format!("InsCode 当前额度窗口已达上限{suffix}，等待窗口重置后自动恢复"))
    } else if (400..500).contains(&status) {
        let detail = if message.is_empty() { String::new() } else { format!("：{message}") };
        ("fatal", status, format!("InsCode 上游拒绝了请求（HTTP {status}）{detail}"))
    } else {
        let detail = if message.is_empty() { String::new() } else { format!("：{message}") };
        ("fatal", status, format!("InsCode 上游请求未成功（HTTP {status}）{detail}"))
    };

    let reset_at = time::reset_at_ms(doc, now_ms);
    let upstream_code = integer(&doc["error_code"]).or_else(|| integer(&doc["code"]))
        .or_else(|| integer(&doc["error"]["code"])).or_else(|| integer(&doc["detail"]["code"]));
    json!({ "kind": kind, "status": status, "message": truncate_utf8(&text, 8000),
        "reset_at": reset_at, "upstream_code": upstream_code })
}

pub fn http_error(status_code: u16, body: &Value) -> Error {
    let class = classify(status_code, body);
    let doc_owned = embedded_doc(body);
    let doc = doc_owned.as_ref().unwrap_or(body);
    let lower = searchable_text(body, doc);
    let kind = class["kind"].as_str().unwrap_or("fatal");
    let code = match kind {
        "content_blocked" => "content_filter",
        "quota_limited" => "inscode_quota_limited",
        _ if signature_marker(&lower, doc) => "inscode_sign_rejected",
        "token_expired" => "inscode_token_expired",
        _ if class["status"].as_u64().is_some_and(|s| (400..500).contains(&s)) => "inscode_request_rejected",
        _ => "inscode_upstream",
    };
    let status = class["status"].as_u64().filter(|s| (400..600).contains(s)).unwrap_or(502) as u16;
    let mut error = Error::http(status, class["message"].as_str().unwrap_or("InsCode 上游错误"))
        .with_code(code)
        .with_reset(class["reset_at"].as_i64());
    error.upstream_code = class["upstream_code"].as_i64();
    // 绝不设置 credential_scope = "access"：宿主白名单不接受该值，会改判为 plugin_protocol_error。
    error.credential_scope = None;
    error
}

pub fn error_event(error: &Error) -> Value {
    json!({ "error": { "message": error.message, "status": error.status.unwrap_or(502),
        "code": error.code, "upstream_code": error.upstream_code, "reset_at": error.reset_at,
        "credential_scope": error.credential_scope, "type": "upstream_error" } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_filter_is_content_blocked_not_token_expired() {
        let class = classify(403, &json!({ "code": "content_filter" }));
        assert_eq!(class["kind"], "content_blocked");
        let err = http_error(403, &json!({ "code": "content_filter" }));
        assert_eq!(err.status, Some(403));
        assert_eq!(err.code.as_deref(), Some("content_filter"));
        assert_eq!(err.credential_scope, None);
    }

    #[test]
    fn nested_429_business_code_is_quota_limited() {
        let body = json!({ "error": { "code": 429, "message": "window full" } });
        assert_eq!(status(&body), Some(429));
        assert!(business_error(&body));
        let class = classify(502, &body);
        assert_eq!(class["kind"], "quota_limited");
        assert_eq!(class["status"], 429);
        assert_eq!(class["message"].as_str().unwrap().contains("window full"), true);
    }

    #[test]
    fn string_error_code_and_spring_envelope_detected_with_msg_and_err() {
        let string_code = json!({ "code": "invalid_client_signature", "msg": "bad sig" });
        assert!(business_error(&string_code));
        assert_eq!(classify(200, &string_code)["kind"], "token_expired");

        let spring = json!({ "code": 900000, "msg": "程序异常", "data": null, "err": "boom" });
        assert!(business_error(&spring));
        let err = http_error(200, &spring);
        assert_eq!(err.status, Some(502));
        assert!(err.message.contains("程序异常") && err.message.contains("boom"), "{}", err.message);
        assert_eq!(err.upstream_code, Some(900000));
        assert_eq!(err.credential_scope, None);
    }

    #[test]
    fn oauth_success_envelope_code_200_is_not_business_error() {
        assert!(!business_error(&json!({ "code": 200, "msg": "success", "data": { "status": "SUCCESS" } })));
        assert!(!business_error(&json!({ "code": 0, "data": {} })));
        assert!(!business_error(&json!({ "error": "" })));
        assert!(!business_error(&json!({ "error": null })));
    }

    #[test]
    fn http_403_without_auth_evidence_is_not_misclassified_as_token_expired() {
        assert_eq!(classify(403, &json!({ "error": { "message": "model not enabled for plan" } }))["kind"], "fatal");
        assert_eq!(classify(403, &json!({ "message": "Unauthorized" }))["kind"], "token_expired");
        assert_eq!(classify(401, &json!({ "message": "bad key" }))["kind"], "token_expired");
        assert_eq!(http_error(401, &json!({ "message": "bad key" })).code.as_deref(), Some("inscode_token_expired"));
    }

    #[test]
    fn string_body_text_and_plain_text_preserved_and_message_bounded() {
        let string_json = Value::String("{\"message\":\"额度不够\"}".to_string());
        assert_eq!(classify(400, &string_json)["kind"], "fatal");
        assert!(classify(400, &string_json)["message"].as_str().unwrap().contains("额度不够"));

        let plain = Value::String("invalid_client_signature from plain text".to_string());
        assert_eq!(classify(502, &plain)["kind"], "token_expired");

        let huge = "x".repeat(20 * 1024);
        let err = http_error(500, &json!({ "error": { "message": huge } }));
        assert!(err.message.len() <= 8000);
        assert_eq!(err.credential_scope, None);
        assert_eq!(err.status, Some(500));
    }

    #[test]
    fn real_http_429_status_is_not_overwritten_by_body_business_code() {
        let class = classify(429, &json!({ "code": 500, "message": "custom" }));
        assert_eq!(class["status"], 429);
        assert_eq!(class["kind"], "quota_limited");
    }
}
