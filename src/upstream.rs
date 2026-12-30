//! 上游网关地址与公共请求头（对齐官方 InsCode 桌面客户端 v2.4.5 反汇编事实）。
//!
//! 官方 `taotoken_env.rs`（`0x14091f219`）生产环境 API 根地址是 `https://api.taotoken.net`，派生两套前缀：
//! - `/v1/codex`：登录会话认领 `/session/{sid}/complete`、OAuth 刷新 `/auth/token/refresh`、套餐概览 `/coding_plan/overview`；
//! - `/coding/v1` 与 `/v1`：Coding Plan 模型目录与对话；签名闭包 canonical path 写死 `/coding/v1/chat/completions`。
//!
//! 官方公共 reqwest 客户端（`0x14091f12e` + UA 构造器 `0x140793760`）默认 UA 为
//! `InsCode/2.4.5(atomcode/5.2.3)`（`atomcode` 内嵌包版本 `5.2.3`）；业务请求带
//! `x-inscode-tt-request-id`（每次新生成的 36 字符 UUID v4）。

use agent2api_wasm_sdk::{self as sdk, json, http, Error, Result, Value};
use base64::{engine::general_purpose::STANDARD, Engine};

use super::errors;

pub const BIND_BASE: &str = "https://api.taotoken.net";
pub const BIND_PATH: &str = "/v1/codex/session/{sid}/complete";
pub const OAUTH_URL: &str = "https://taotoken.net/oauth";

pub const CHAT_URL: &str = "https://api.taotoken.net/coding/v1/chat/completions";
pub const CHAT_CANONICAL_PATH: &str = "/coding/v1/chat/completions";
pub const MODELS_CODING_URL: &str = "https://api.taotoken.net/coding/v1/models";
pub const MODELS_V1_URL: &str = "https://api.taotoken.net/v1/models";
pub const MODEL_CATALOG_URL: &str = "https://api.taotoken.net/v1/open/model/model_list";
pub const CODING_PLAN_OVERVIEW_URL: &str = "https://api.taotoken.net/v1/codex/coding_plan/overview";
/// 模型详情接口：返回 `data.goods`（含按用户计算的免费 Token `left`/`free`），网页端 `ModelExperienceQuotaBar` 同源。
pub const MODEL_DETAIL_URL: &str = "https://api.taotoken.net/v1/goods/models/model_detail";
pub const USER_AGENT: &str = "InsCode/2.4.5(atomcode/5.2.3)";

/// 由宿主安全随机数生成连字符小写 UUID v4（与官方 `0x14091f321` 一致）。
pub fn uuid_v4() -> Result<String> {
    let random = sdk::host("random.bytes", json!({ "length": 16 }))?;
    let mut bytes = STANDARD.decode(random.as_str().unwrap_or(""))
        .map_err(|_| Error::new("宿主随机数无效"))?;
    if bytes.len() != 16 { return Err(Error::new("宿主随机数长度无效")); }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].concat(), hex[4..6].concat(), hex[6..8].concat(), hex[8..10].concat(), hex[10..16].concat()
    ))
}

/// 官方 reqwest 客户端默认头（仅 UA）。
pub fn client_headers() -> Value {
    json!({ "user-agent": USER_AGENT })
}

pub fn headers(token: Option<&str>) -> Value {
    let mut headers = json!({
        "accept": "application/json",
        "user-agent": USER_AGENT
    });
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        headers["authorization"] = json!(format!("Bearer {token}"));
    }
    headers
}

/// 追加 `x-inscode-tt-request-id`（每次请求新生成的 UUID v4；不参与 HMAC canonical）。
pub fn with_request_id(mut headers: Value) -> Result<Value> {
    if let Some(fields) = headers.as_object_mut() {
        fields.insert("x-inscode-tt-request-id".to_string(), json!(uuid_v4()?));
    }
    Ok(headers)
}

fn lossy_text(bytes: &[u8]) -> Value {
    Value::String(String::from_utf8_lossy(bytes).chars().take(4000).collect())
}

/// 读取响应为 JSON；非 2xx 或上游业务错误都映射成统一 `Error`（保留纯文本错误体）。
pub fn response_json(response: http::Response) -> Result<Value> {
    let status = response.status;
    let bytes = match response.bytes(4 * 1024 * 1024) {
        Ok(bytes) => bytes,
        Err(error) if (400..600).contains(&status) => {
            return Err(Error::http(status, format!("InsCode 上游返回 HTTP {status}，错误响应体读取失败：{}", error.message))
                .with_code("inscode_upstream"));
        }
        Err(error) => return Err(error),
    };
    let parsed = serde_json::from_slice::<Value>(&bytes);
    if !(200..300).contains(&status) {
        let body = parsed.unwrap_or_else(|_| lossy_text(&bytes));
        return Err(errors::http_error(status, &body));
    }
    let value = parsed.map_err(|_| Error::http(502, "InsCode 上游接口未返回有效 JSON").with_code("inscode_upstream"))?;
    if errors::business_error(&value) {
        return Err(errors::http_error(errors::status(&value).unwrap_or(502), &value));
    }
    Ok(value)
}

fn encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(byte) {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 组装 session-complete URL（`sid` 与 `deviceId` 均做百分号编码）。
pub fn bind_url(sid: &str, device_id: &str) -> String {
    let path = BIND_PATH.replace("{sid}", &encode_component(sid));
    let mut url = format!("{BIND_BASE}{path}");
    if !device_id.is_empty() { url.push_str(&format!("?deviceId={}", encode_component(device_id))); }
    url
}

/// `/complete` 请求头：官方只有 `X-Tt-Device-Id`、`x-inscode-tt-request-id` 与默认 UA，空 body、无 Content-Type。
pub fn bind_headers(device_id: &str) -> Result<Value> {
    let mut headers = client_headers();
    if !device_id.is_empty() { headers["x-tt-device-id"] = json!(device_id); }
    with_request_id(headers)
}

/// 官方刷新接口 URL：`https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=...`。
pub fn refresh_url(device_id: &str) -> String {
    format!("{BIND_BASE}/v1/codex/auth/token/refresh?deviceId={}", encode_component(device_id))
}

/// `/auth/token/refresh` 请求头：Bearer 旧 `access_token` + `X-Tt-Device-Id` + `x-inscode-tt-request-id`。
pub fn refresh_headers(access_token: &str, device_id: &str) -> Result<Value> {
    let mut headers = client_headers();
    headers["authorization"] = json!(format!("Bearer {access_token}"));
    headers["x-tt-device-id"] = json!(device_id);
    with_request_id(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_and_refresh_urls_percent_encode() {
        assert_eq!(bind_url("550e8400-e29b-41d4-a716-446655440000", "dev+1&x=2/中"),
            "https://api.taotoken.net/v1/codex/session/550e8400-e29b-41d4-a716-446655440000/complete?deviceId=dev%2B1%26x%3D2%2F%E4%B8%AD");
        assert_eq!(bind_url("s/1", ""), "https://api.taotoken.net/v1/codex/session/s%2F1/complete");
        assert_eq!(refresh_url("dev 1"), "https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=dev%201");
        assert_eq!(CHAT_CANONICAL_PATH, "/coding/v1/chat/completions");
        assert_eq!(CHAT_URL, "https://api.taotoken.net/coding/v1/chat/completions");
        assert!(client_headers()["user-agent"].as_str().unwrap().starts_with("InsCode/2.4.5(atomcode/"));
    }
}
