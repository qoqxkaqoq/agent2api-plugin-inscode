//! 上游网关地址与公共请求头。
//!
//! 模型与对话走控制台网关 `https://taotoken.net/api/v1`（对话 POST 需要 `X-Tt` 签名）；
//! 登录会话端点走应用侧 `https://api.taotoken.net`。

use agent2api_wasm_sdk::{json, http, Error, Result, Value};

use super::errors;

pub const GATEWAY_BASE: &str = "https://taotoken.net/api/v1";
pub const BIND_BASE: &str = "https://api.taotoken.net";
pub const BIND_PATH: &str = "/v1/codex/session/{sid}/complete";
pub const OAUTH_URL: &str = "https://taotoken.net/oauth";

pub fn gateway_base() -> String { GATEWAY_BASE.trim_end_matches('/').to_string() }

pub fn headers(token: Option<&str>) -> Value {
    let mut headers = json!({
        "accept": "application/json",
        "content-type": "application/json",
        "user-agent": "agent2api-wasm-inscode/0.1.3"
    });
    if let Some(token) = token { headers["authorization"] = json!(format!("Bearer {token}")); }
    headers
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

pub fn get(path: &str, token: &str) -> Result<Value> {
    response_json(http::open_timeout(
        "GET", &format!("{}{path}", gateway_base()), headers(Some(token)), None, 20_000,
    )?)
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

pub fn bind_headers(device_id: &str) -> Value {
    let mut headers = headers(None);
    if !device_id.is_empty() { headers["x-tt-device-id"] = json!(device_id); }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_url_percent_encodes_special_characters() {
        assert_eq!(bind_url("550e8400-e29b-41d4-a716-446655440000", "dev+1&x=2/中"),
            "https://api.taotoken.net/v1/codex/session/550e8400-e29b-41d4-a716-446655440000/complete?deviceId=dev%2B1%26x%3D2%2F%E4%B8%AD");
        assert_eq!(bind_url("s/1", ""), "https://api.taotoken.net/v1/codex/session/s%2F1/complete");
        assert!(!bind_headers("dev-1")["x-tt-device-id"].is_null());
        assert!(bind_headers("")["x-tt-device-id"].is_null());
    }
}
