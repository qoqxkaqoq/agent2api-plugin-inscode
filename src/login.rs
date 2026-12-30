//! 浏览器 OAuth 登录（sid 会话绑定）与手动 API Key 方式。
//!
//! 流程与 magpie-inscode `oauth.mjs` 一致：
//!
//! 1. 插件生成随机 UUID `sid` 与 `deviceId`，打开 `https://taotoken.net/oauth?sid=<sid>`；
//! 2. 用户在页面完成授权，页面把 sid 绑定到账号（`/api/v1/codex/session/{sid}/bind`）；
//! 3. 插件按宿主轮询调用 `POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=…`
//!    （免鉴权、空请求体，带 `x-tt-device-id` 头）直到 `data.status === "SUCCESS"`，
//!    取回 `apiKey`、`signKey`、资料与 `codingPlan`。
//!
//! 宿主集成要求：必须声明 `login.interaction.v1`（或 `login.callback.v1`），宿主才会在
//! `login.start` 注入 `params["flow"]` 并据此隔离 `state::Scope::Login` 命名空间。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};
use base64::{engine::general_purpose::STANDARD, Engine};

use super::{account, upstream};

/// 与源插件 `/FAIL|ERROR|EXPIRED|REJECTED?|DENIED|CONSUMED|UNAUTHORIZED|INVALID|BOUND/i` 子串语义对应。
const TERMINAL_MARKERS: [&str; 9] = [
    "FAIL", "ERROR", "EXPIRED", "REJECT", "DENIED", "CONSUMED", "UNAUTHORIZED", "INVALID", "BOUND",
];

pub fn is_terminal_status(status_upper: &str) -> bool {
    let upper = status_upper.to_ascii_uppercase();
    TERMINAL_MARKERS.iter().any(|marker| upper.contains(marker))
}

fn terminal_message(status_upper: &str) -> String {
    if ["EXPIRED", "BOUND", "CONSUMED"].iter().any(|m| status_upper.contains(m)) {
        "InsCode 授权链接已过期或已被使用，请重新登录".to_string()
    } else if ["UNAUTHORIZED", "INVALID"].iter().any(|m| status_upper.contains(m)) {
        "无法确认 InsCode 授权会话（设备未通过或会话无效），请更新插件或重新发起登录".to_string()
    } else {
        format!("InsCode 授权失败（状态 {status_upper}），请重新登录")
    }
}

pub fn methods() -> Value {
    json!({ "methods": [
        { "methodIndex": 0, "type": "oauth", "label": "InsCode 浏览器登录", "prompts": [],
          "browserMode": "choice", "manualCallback": false,
          "instructions": "在打开的 InsCode 授权页完成登录；完成后回到这里等待几秒即可。" },
        { "methodIndex": 1, "type": "api", "label": "手动填写 API Key", "prompts": [
            { "key": "apiKey", "type": "text", "label": "API Key", "secret": true },
            { "key": "keyId", "type": "text", "label": "签名 Key ID（keyId，可选）", "optional": true },
            { "key": "signKey", "type": "text", "label": "签名密钥（signKey，base64，可选）", "secret": true, "optional": true },
            { "key": "deviceId", "type": "text", "label": "设备 ID（deviceId，可选）", "optional": true }
          ], "instructions": "粘贴 API Key（字段名 apiKey）即可添加账号；对话需要同时补齐签名密钥字段 keyId 与 signKey（base64）。手动 Key 无会话 sid，不能自动刷新或回读额度。" }
    ] })
}

/// 由宿主安全随机数生成 UUID v4 字符串。
fn uuid_v4() -> Result<String> {
    let random = sdk::host("random.bytes", json!({ "length": 16 }))?;
    let bytes = STANDARD.decode(random.as_str().unwrap_or(""))
        .map_err(|_| Error::new("宿主随机数无效"))?;
    if bytes.len() != 16 { return Err(Error::new("宿主随机数长度无效")); }
    let mut bytes = bytes;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].concat(), hex[4..6].concat(), hex[6..8].concat(), hex[8..10].concat(), hex[10..16].concat()
    ))
}

pub fn fetch_session_once(sid: &str, device_id: &str) -> Result<Value> {
    fetch_session_once_timeout(sid, device_id, 15_000)
}

/// 单次 session-complete 请求（`poll`、额度回读与 `token.refresh` 共用）。
///
/// 与源一致发送空请求体（`body: None`），超时通过 `http.timeout.v1` 传递。
/// HTTP 401/403 按源语义视为端点/设备被拒（不会自愈）。
pub fn fetch_session_once_timeout(sid: &str, device_id: &str, timeout_ms: u64) -> Result<Value> {
    let url = upstream::bind_url(sid, device_id);
    let response = http::open_timeout("POST", &url, upstream::bind_headers(device_id), None, timeout_ms)?;
    if matches!(response.status, 401 | 403) {
        return Err(Error::http(401, "InsCode 会话端点拒绝请求（设备未通过或会话已失效）")
            .with_code("inscode_bind_unauthorized"));
    }
    upstream::response_json(response)
}

pub fn start(params: &Value) -> Result<Value> {
    if params["payload"]["methodIndex"].as_u64().unwrap_or(0) != 0 {
        return Err(Error::http(400, "此登录方式应通过账号表单提交"));
    }
    let sid = uuid_v4()?;
    let device_id = uuid_v4()?;
    let flow = account::text(params, &["flow"]);
    if flow.is_empty() { return Err(Error::new("主程序未分配登录流程（请确认已声明 login.interaction.v1）")); }
    let snapshot = sdk::state::get(sdk::state::Scope::Login, "session", 1)?;
    if !snapshot.compatible || !sdk::state::compare_exchange(sdk::state::Scope::Login, "session", 1,
        snapshot.revision, json!({ "sid": sid, "deviceId": device_id }), 600_000)? {
        return Err(Error::new("登录状态已变化，请重新发起"));
    }
    let url = format!("{}?sid={sid}", upstream::OAUTH_URL);
    Ok(json!({
        "flow": flow, "url": url, "poll_interval_ms": 1500,
        "instructions": "在打开的 InsCode 授权页完成登录；完成后回到这里等待几秒即可。",
        "external_browser": false, "allowed_hosts": [],
        "login_ui": { "browserMode": "choice", "manualCallback": false, "callbackInput": "url",
            "cookieCapture": null, "captureCallback": false }
    }))
}

pub fn poll(params: &Value) -> Result<Value> {
    let _ = params;
    let snapshot = sdk::state::get(sdk::state::Scope::Login, "session", 1)?;
    if !snapshot.compatible { return Err(Error::new("登录状态格式已变化，请重新发起")); }
    let sid = account::text(&snapshot.value, &["sid"]);
    let device_id = account::text(&snapshot.value, &["deviceId"]);
    if sid.is_empty() {
        return Ok(json!({ "state": "failed", "message": "InsCode 登录已取消或过期，请重新发起" }));
    }
    let pending = || json!({ "state": "pending" });
    let payload = match fetch_session_once(&sid, &device_id) {
        Ok(value) => value,
        Err(error) if error.code.as_deref() == Some("inscode_bind_unauthorized") => {
            return Ok(json!({ "state": "failed", "message": error.message }));
        }
        Err(error) => {
            // 非 401/403 的临时错误继续按宿主节奏轮询，同时把原因放进 message 便于排查。
            return Ok(json!({ "state": "pending", "message": format!("等待授权完成（最近一次回读失败：{}）", error.message) }));
        }
    };
    let data = if payload["data"].is_object() { &payload["data"] } else { &payload };
    let status = account::text(data, &["status"]).to_ascii_uppercase();
    if status != "SUCCESS" {
        if is_terminal_status(&status) {
            return Ok(json!({ "state": "failed", "message": terminal_message(&status) }));
        }
        return Ok(pending());
    }
    // 与源一致：SUCCESS 但凭据尚未生成完整时继续轮询，而不是一次报错终止整个登录。
    let mut secret = match account::bundle_with_session(&payload, None, true, &sid, &device_id) {
        Ok(secret) => secret,
        Err(_) => return Ok(json!({ "state": "pending", "message": "授权已确认，正在等待凭据生成…" })),
    };
    // 双保险：本次登录确定使用的 sid / deviceId 必须持久化，供签名与后续回读复用。
    secret["sid"] = json!(sid);
    if !device_id.is_empty() { secret["deviceId"] = json!(device_id); }
    if !sdk::state::compare_exchange(sdk::state::Scope::Login, "session", 1,
        snapshot.revision, Value::Null, 1000)? {
        return Err(Error::new("InsCode 登录在取回凭据期间已取消或变化，未保存迟到账号"));
    }
    Ok(json!({ "state": "done", "account": account::normalized(secret) }))
}

pub fn cancel() -> Result<Value> {
    let snapshot = sdk::state::get(sdk::state::Scope::Login, "session", 1)?;
    if !sdk::state::compare_exchange(sdk::state::Scope::Login, "session", 1,
        snapshot.revision, Value::Null, 1000)? {
        return Err(Error::new("InsCode 登录状态已变化"));
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_status_matching_is_substring_based() {
        for status in ["FAILED", "BIND_FAILED", "EXPIRED", "SESSION_EXPIRED", "BOUND", "CONSUMED",
            "REJECTED", "REJECTED_BY_USER", "DENIED", "UNAUTHORIZED", "INVALID"] {
            assert!(is_terminal_status(status), "{status} 应为终态");
        }
        for status in ["", "WAITING", "PENDING", "SUCCESS", "PROCESSING"] {
            assert!(!is_terminal_status(status), "{status} 不应判为终态");
        }
        assert!(terminal_message("BOUND").contains("已被使用"));
        assert!(terminal_message("INVALID").contains("会话无效"));
    }

    #[test]
    fn manual_method_prompts_match_normalize_keys() {
        let methods = methods();
        let manual = &methods["methods"][1];
        let keys: Vec<&str> = manual["prompts"].as_array().unwrap().iter()
            .filter_map(|p| p["key"].as_str()).collect();
        assert_eq!(keys, vec!["apiKey", "keyId", "signKey", "deviceId"]);
        let labels: Vec<&str> = manual["prompts"].as_array().unwrap().iter()
            .filter_map(|p| p["label"].as_str()).collect();
        assert!(labels.iter().all(|l| !l.is_empty()));
    }
}
