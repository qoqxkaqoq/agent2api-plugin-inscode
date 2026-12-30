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

/// 上游文案里明确指向「额度窗口用尽 / 限流 / 等待重置」的关键词（输入已小写化）。
///
/// 注意不要把 `Coding Plan quota` 里的 **quota** 单词直接当成额度窗口用尽：
/// 实测上游 `deepseek_for_coding requires active Coding Plan quota` 是「模型需要有效套餐」，
/// 并非 5 小时窗口达到上限，误报会让用户白等窗口重置。
fn quota_text_marker(lower: &str) -> bool {
    // 明确说「额度不够 / 不足」的中文文案（不含「额度」二字即误伤普通 4xx 文案）。
    if ["额度不够", "额度不足", "额度已用完", "额度已耗尽", "配额不足", "配额已用完"].iter().any(|m| lower.contains(m)) {
        return true;
    }
    let zh = [
        "上限", "限流", "频率", "过于频繁", "繁忙", "稍后再试", "已达", "用完", "耗尽",
    ];
    if zh.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    let en = [
        "rate limit", "ratelimit", "rate_limit", "too many requests",
        "usage limit", "limit reached", "resource exhausted", "resource_exhausted",
        "capacity", "throttl", "overloaded", "quota exceeded", "quota exhausted",
        "quota has been exceeded", "exceeded your quota", "insufficient quota",
        "reached the limit", "reached your limit",
    ];
    en.iter().any(|marker| lower.contains(marker))
}

/// 上游明确在说「模型 / 套餐不可用」而非额度窗口用尽（例如模型级 Coding Plan 限制）。
fn plan_required_marker(lower: &str) -> bool {
    (lower.contains("requires") && lower.contains("active") && lower.contains("plan"))
        || lower.contains("not in your plan")
        || lower.contains("plan does not")
        || lower.contains("no active plan")
        || lower.contains("without an active plan")
        || lower.contains("coding plan")
        || (lower.contains("model") && lower.contains("not enabled"))
        || lower.contains("model not allowed")
        || lower.contains("model is not available")
        || lower.contains("model not available")
        || lower.contains("not authorized for this model")
}

/// 判断本次错误是否真的属于「额度窗口已达上限，等待重置」。
fn quota_limited_message(status: u16, lower: &str, doc: &Value) -> bool {
    // 上游明确说「模型需要有效套餐」时，哪怕文案里带 quota 字样、哪怕 HTTP 429，
    // 也不是额度窗口用尽；由调用方走 fatal + account_model_unavailable 保留原文。
    if plan_required_marker(lower) {
        return false;
    }
    // 额度限流文案命中，或 HTTP/业务状态确为 429，才按额度窗口处理；
    // 其余 4xx（如 400 参数错误）即使文案里出现「额度不够」也按普通拒绝处理，保持原有语义。
    let http_429 = status == 429 || self::status(doc) == Some(429);
    http_429 || quota_code_marker(doc) || quota_text_marker(lower)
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
    let quota_limited = quota_limited_message(status, &lower, doc);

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
    } else if quota_limited {
        let suffix = if message.is_empty() { String::new() } else { format!("（{message}）") };
        ("quota_limited", 429, format!("InsCode 当前额度窗口已达上限{suffix}，等待窗口重置后自动恢复"))
    } else if status == 429 {
        // 上游用 429 表达「模型需要有效套餐」等非额度窗口语义：保留原文，不误导用户等待窗口重置。
        // 注意：宿主 `protocol::ErrorClass` 只认 quota_limited / token_expired / content_blocked / fatal
        // 四个 variant，这里必须是 fatal，否则宿主反序列化会报「错误分类无法解析」。
        // code 单独返回宿主识别的 `account_model_unavailable`，让策略按「模型不可用」处理
        // （模型级冷却 + 换账号，而不是额度窗口冷却 1 小时）。
        let detail = if message.is_empty() {
            "上游返回 HTTP 429，但未给出可识别的额度窗口信息".to_string()
        } else {
            truncate_utf8(&message, 800)
        };
        (
            "fatal",
            429,
            format!("InsCode 模型暂不可用（HTTP 429）：{detail}"),
        )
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
    let code = if kind == "fatal" && class["status"].as_u64() == Some(429) && status_code != 401 && status_code != 403 {
        // 非额度类的上游 429（如模型需要有效 Coding Plan）不能借用 quota 语义，
        // 否则宿主会按额度耗尽把模型冷却到窗口重置；code 使用宿主识别的
        // `account_model_unavailable`（模型级冷却 + 换账号），而不是窗口冷却。
        "account_model_unavailable"
    } else {
        match kind {
            "content_blocked" => "content_filter",
            "quota_limited" => "inscode_quota_limited",
            _ if signature_marker(&lower, doc) => "inscode_sign_rejected",
            "token_expired" => "inscode_token_expired",
            _ if class["status"].as_u64().is_some_and(|s| (400..500).contains(&s)) => "inscode_request_rejected",
            _ => "inscode_upstream",
        }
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
        // 普通 400 参数错误即使文案带「额度」也按 fatal 保留原文，不冒充额度窗口。
        let string_json = Value::String("{\"message\":\"额度字段格式错误\"}".to_string());
        assert_eq!(classify(400, &string_json)["kind"], "fatal");
        assert!(classify(400, &string_json)["message"].as_str().unwrap().contains("额度字段格式错误"));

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

    #[test]
    fn plan_required_429_is_not_misreported_as_quota_window_exhausted() {
        // 真实上游：模型级 Coding Plan 限制也返回 429，但不是「额度窗口已达上限」。
        let body = json!({ "error": { "code": 429, "message": "deepseek_for_coding requires active Coding Plan quota" } });
        let class = classify(429, &body);
        assert_eq!(class["status"], 429);
        assert_eq!(class["kind"], "fatal", "宿主 protocol::ErrorClass 只接受 quota_limited/token_expired/content_blocked/fatal");
        assert!(matches!(class["kind"].as_str(), Some("quota_limited" | "token_expired" | "content_blocked" | "fatal")));
        let msg = class["message"].as_str().unwrap();
        assert!(msg.contains("deepseek_for_coding requires active Coding Plan quota"), "{msg}");
        assert!(!msg.contains("等待窗口重置"), "不应误导用户等待窗口重置：{msg}");
        assert!(!msg.contains("已达上限"), "不应误报额度已达上限：{msg}");
        let err = http_error(429, &body);
        assert_eq!(err.code.as_deref(), Some("account_model_unavailable"));
        assert_eq!(err.status, Some(429));

        // 业务码包在Spring envelope 里时同样按原文保留。
        let envelope = json!({ "code": 429, "msg": "deepseek_for_coding requires active Coding Plan quota" });
        let class2 = classify(200, &envelope);
        assert_eq!(class2["kind"], "fatal", "宿主 ErrorClass 只接受四种 variant");

        // 英文无 quota 字样的套餐限制。
        let plain = json!({ "error": { "message": "this model requires an active plan" } });
        assert_eq!(classify(429, &plain)["kind"], "fatal");
    }

    #[test]
    fn genuine_quota_429_still_uses_quota_window_message() {
        let body = json!({ "error": { "code": 429, "message": "5-hour limit reached, please try again later" } });
        let class = classify(429, &body);
        assert_eq!(class["kind"], "quota_limited");
        assert!(class["message"].as_str().unwrap().contains("等待窗口重置"));

        let Chinese = json!({ "message": "当前模型额度已达上限，请稍后再试" });
        assert_eq!(classify(429, &Chinese)["kind"], "quota_limited");

        // 上游 200 响应里夹带的额度类业务错误（无 HTTP 429）仍按额度窗口处理。
        let embedded = json!({ "code": 500, "msg": "rate limit reached, please retry later" });
        assert_eq!(classify(200, &embedded)["kind"], "quota_limited");
    }
}
