//! 浏览器 OAuth 登录（sid 会话认领）与手动 API Key 方式（对齐官方 v2.4.5 `auth.rs`）。
//!
//! 官方链路（已逐函数核验）：
//! 1. 前端 `crypto.randomUUID()` 生成 `sid`，打开 `https://taotoken.net/oauth?sid=<sid>`（仅一个 query 参数）；
//!    本地登记 `sid` 300 秒有效，前端每 2000ms 调一次 `auth_login_complete`，5 分钟超时；
//! 2. `auth_login_complete` 发 `POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=<device_id>`，
//!    空 body、无 Authorization、无 Content-Type，仅带 `X-Tt-Device-Id` 与每次新生成的 `x-inscode-tt-request-id`；
//! 3. 状态解析（`0x141011842`）严格区分大小写只识别 `SUCCESS` / `EXPIRED` / `CONSUMED`：
//!    - `SUCCESS`：取 `data.token`、`tokenExpiresAt`、`username`、`nickname`、`avatar`、`apiKey|apikey` 与
//!      `signKey|sign_key`（内层 `keyId|key_id`、`signKey|sign_key`、`expireAt|expire_at`），**立即停止轮询**；
//!    - `EXPIRED` / `CONSUMED`：终态失败（`登录会话已过期，请重新登录` / `登录会话已被领取，请重新登录`）；
//!    - `WAITING` / `PENDING` / **其它任意状态值** 一律视为 `pending` 继续轮询；
//!    - 传输错误、非 2xx HTTP、解析失败、`code != 200` 均视为瞬时错误（`transient_error`），前端继续重试（最多 10 次），
//!      绝不因单次 401/403 直接判死登录流程。
//!
//! 宿主集成：必须声明 `login.interaction.v1`，宿主才会在 `login.start` 注入 `params["flow"]` 并隔离 `Scope::Login` 状态。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::{account, errors, upstream};

pub fn is_terminal_status(status: &str) -> bool {
    matches!(status.trim(), "EXPIRED" | "CONSUMED")
}

fn terminal_message(status: &str) -> String {
    match status.trim() {
        "EXPIRED" => "InsCode 登录会话已过期，请重新登录".to_string(),
        "CONSUMED" => "InsCode 登录会话已被领取，请重新登录".to_string(),
        _ => format!("InsCode 授权失败（状态 {status}），请重新登录"),
    }
}

fn pending_hint(message: impl Into<String>) -> Value {
    json!({ "state": "pending", "hint": errors::truncate_utf8(&message.into(), 240) })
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
            { "key": "deviceId", "type": "text", "label": "设备 ID（deviceId，可选）", "optional": true },
            { "key": "webToken", "type": "text", "label": "网页 token（旧版字段，可选，当前版本已不展示免费 Tokens）", "secret": true, "optional": true }
          ], "instructions": "粘贴 API Key（apiKey）即可添加账号；对话需同时填 keyId 与 signKey（base64）。当前余额只展示 5 小时套餐窗口，无需填写网页 token；webToken 字段仅为兼容旧配置而保留（可粘贴 taotoken.net 网页 localStorage 的 userInfo.token 或完整 {\"token\":...,\"refreshToken\":...} JSON，当前版本不会用它查询或展示额度）。手动 Key 不自动续签。" }
    ] })
}

/// 单次 session-complete 请求（仅登录轮询 `poll` 使用，登录成功后不再调用）。
pub fn fetch_session_once(sid: &str, device_id: &str) -> Result<Value> {
    fetch_session_once_timeout(sid, device_id, 15_000)
}

/// 单次 session-complete 请求：POST、空 body、带 `X-Tt-Device-Id` 与 `x-inscode-tt-request-id`，不带 Content-Type。
pub fn fetch_session_once_timeout(sid: &str, device_id: &str, timeout_ms: u64) -> Result<Value> {
    let url = upstream::bind_url(sid, device_id);
    let headers = upstream::bind_headers(device_id)?;
    let response = http::open_timeout("POST", &url, headers, None, timeout_ms)?;
    upstream::response_json(response)
}

pub fn start(params: &Value) -> Result<Value> {
    if params["payload"]["methodIndex"].as_u64().unwrap_or(0) != 0 {
        return Err(Error::http(400, "此登录方式应通过账号表单提交"));
    }
    let sid = upstream::uuid_v4()?;
    let device_id = upstream::uuid_v4()?;
    let flow = account::text(params, &["flow"]);
    if flow.is_empty() { return Err(Error::new("主程序未分配登录流程（请确认已声明 login.interaction.v1）")); }
    let snapshot = sdk::state::get(sdk::state::Scope::Login, "session", 1)?;
    // 官方 auth_register_login 登记 sid 有效窗口为 300 秒（0x12c）。
    if !snapshot.compatible || !sdk::state::compare_exchange(sdk::state::Scope::Login, "session", 1,
        snapshot.revision, json!({ "sid": sid, "deviceId": device_id }), 300_000)? {
        return Err(Error::new("登录状态已变化，请重新发起"));
    }
    let url = format!("{}?sid={sid}", upstream::OAUTH_URL);
    Ok(json!({
        "flow": flow, "url": url, "poll_interval_ms": 2000,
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
    let payload = match fetch_session_once(&sid, &device_id) {
        Ok(value) => value,
        Err(error) => {
            // 与官方一致：传输/HTTP/业务码/解析错误均为瞬时错误，返回 pending 并附 hint，不终止登录。
            return Ok(pending_hint(format!("等待授权完成（最近一次会话检查未完成：{}）", error.message)));
        }
    };
    let data = if payload["data"].is_object() { &payload["data"] } else { &payload };
    let status = account::text(data, &["status"]);
    // 官方区分大小写只匹配 SUCCESS / EXPIRED / CONSUMED，其余值（含 WAITING/PENDING/未知值）一律 pending。
    if status != "SUCCESS" {
        if is_terminal_status(&status) {
            return Ok(json!({ "state": "failed", "message": terminal_message(&status) }));
        }
        return Ok(json!({ "state": "pending" }));
    }
    let mut secret = match account::bundle_with_session(&payload, None, true, &sid, &device_id) {
        Ok(secret) => secret,
        Err(_) => return Ok(pending_hint("授权已确认，正在等待 InsCode 下发完整凭据…")),
    };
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
    fn terminal_status_matches_official_exact_variants_only() {
        assert!(is_terminal_status("EXPIRED"));
        assert!(is_terminal_status("CONSUMED"));
        for status in ["", "WAITING", "PENDING", "SUCCESS", "PROCESSING", "FAILED", "BIND_FAILED",
            "SESSION_EXPIRED", "BOUND", "REJECTED", "REJECTED_BY_USER", "DENIED", "UNAUTHORIZED", "INVALID"] {
            assert!(!is_terminal_status(status), "{status} 按官方解析器应为非终态（pending）");
        }
        assert!(terminal_message("CONSUMED").contains("已被领取"));
        assert!(terminal_message("EXPIRED").contains("已过期"));
    }

    #[test]
    fn pending_hint_uses_host_hint_field_and_bounded_length() {
        let v = pending_hint("x".repeat(1000));
        assert_eq!(v["state"], "pending");
        assert!(v.get("message").is_none(), "宿主 LoginPoll::Pending 字段名是 hint，不是 message");
        assert!(v["hint"].as_str().unwrap().len() <= 240);
    }
}
