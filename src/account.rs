//! 账号凭据（secret）的打包、视图、身份与官方 OAuth 续期。
//!
//! secret 字段（OAuth 会话与手动表单归一后）：
//! - `apiKey`：长期网关 Bearer Key（官方 `taotoken.json` 的 `free.api_key`；`/complete` 的 `data.apiKey`）；
//! - `keyId` / `signKey` / `signKeyExpireAt`：`X-Tt` 签名密钥对，由官方 `/v1/codex/auth/token/refresh` 轮换；
//! - `accessToken` / `tokenExpiresAt`：OAuth 登录态令牌，来自 `/complete` 的 `data.token` / `data.tokenExpiresAt`
//!   （官方解析器 `0x141011842` 读取的精确键名），续期响应读取 `data.access_token|accessToken` 与
//!   `data.token_expires_at|tokenExpiresAt`（`0x141010cea`）；
//! - `deviceId`：设备标识 UUID，用于 `/complete` query+header、签名 `X-Tt-Device-Id` 与刷新 `deviceId`；
//! - `sid`：登录认领会话 id（仅留档；官方登录 SUCCESS 后**永不**再用它调 `/complete`，本插件同样不再使用）；
//! - `userId` / `username` / `nickname` / `plan` / `planTier` / `periodStart` / `periodEnd`：账号资料；
//! - `models` / `buckets`：登录快照兜底（实时额度走 `/v1/codex/coding_plan/overview`）。

use agent2api_wasm_sdk::{self as sdk, http, json, AccountLock, Error, Result, Value};
use sha2::{Digest, Sha256};

use super::{errors, time, upstream};

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|key| value[*key].as_str().map(str::trim).filter(|text| !text.is_empty()))
        .unwrap_or("").to_string()
}

fn scalar_text(value: &Value) -> String {
    if let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return text.to_string();
    }
    if let Some(n) = value.as_i64() { return n.to_string(); }
    if let Some(n) = value.as_u64() { return n.to_string(); }
    if let Some(n) = value.as_f64().filter(|n| n.is_finite()) { return n.to_string(); }
    String::new()
}

fn scalar_field(value: &Value, keys: &[&str]) -> String {
    keys.iter().map(|key| scalar_text(&value[*key])).find(|s| !s.is_empty()).unwrap_or_default()
}

pub fn access(secret: &Value) -> Result<String> {
    let key = text(secret, &["apiKey"]);
    if key.is_empty() {
        Err(Error::http(401, "InsCode 账号缺少 API Key，请重新登录").with_code("inscode_token_expired"))
    } else { Ok(key) }
}

/// OAuth 会话 access_token（官方 `auth.json` 的 `access_token` 来源）。
pub fn oauth_token(secret: &Value) -> String {
    text(secret, &["accessToken", "access_token"])
}

/// 网页控制台登录 JWT（`localStorage.userInfo.token`），用于查询网页端展示的各模型赠送免费 Tokens。
pub fn web_token(secret: &Value) -> String {
    text(secret, &["webToken", "web_token"])
}

/// 规范化用户粘贴的网页 token：支持完整 JSON（`{"token":"...","refreshToken":...}`）、`Bearer xxx` 或裸 JWT。
pub fn parse_web_token_input(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() { return String::new(); }
    if trimmed.starts_with('{') {
        if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
            let inner = text(&obj, &["token"]);
            if !inner.is_empty() { return strip_bearer_prefix(&inner); }
        }
    }
    strip_bearer_prefix(trimmed)
}

fn strip_bearer_prefix(s: &str) -> String {
    let t = s.trim();
    if t.len() > 7 && t[..7].eq_ignore_ascii_case("bearer ") {
        t[7..].trim().to_string()
    } else {
        t.to_string()
    }
}

/// 稳定账号身份：优先已存 `accountIdentity` / 用户 ID / 用户名，否则用 API Key 的 SHA-256；绝不用昵称或备注名。
pub fn identity(secret: &Value) -> String {
    let saved = text(secret, &["accountIdentity"]);
    if !saved.is_empty() { return saved; }
    let user_id = scalar_field(secret, &["userId", "uid", "user_id"]);
    let id = if !user_id.is_empty() { user_id } else { text(secret, &["username", "userName"]) };
    if !id.is_empty() { return format!("user-{id}"); }
    let credential = text(secret, &["apiKey"]);
    if credential.is_empty() { String::new() }
    else { format!("credential-{:x}", Sha256::digest(credential.as_bytes())) }
}

pub fn view(secret: &Value) -> Value {
    let name = text(secret, &["nickname", "username"]);
    let key = text(secret, &["apiKey"]);
    let tail: String = key.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    let sign_key = text(secret, &["signKey"]);
    let username = text(secret, &["username"]);
    let user_id = scalar_field(secret, &["userId", "uid", "user_id"]);
    let mut result = json!({
        "name": if name.is_empty() { "InsCode 账号" } else { &name },
        "keyTail": tail,
        "hasApiKey": !key.is_empty(),
        "hasSignKey": !sign_key.is_empty(),
        "hasAccessToken": !oauth_token(secret).is_empty(),
        "hasWebToken": !web_token(secret).is_empty(),
        "plan": text(secret, &["plan", "planTier"])
    });
    if !username.is_empty() { result["username"] = json!(username); }
    if !user_id.is_empty() { result["userId"] = json!(user_id); }
    let expires_at = scalar_field(secret, &["signKeyExpireAt"]);
    if !expires_at.is_empty() { result["signKeyExpireAt"] = json!(expires_at); }
    result
}

pub fn normalized(mut secret: Value) -> Value {
    let identity = identity(&secret);
    secret["accountIdentity"] = json!(identity);
    let public = view(&secret);
    json!({ "identity": identity, "public": public, "secret": secret, "desktop": false })
}

/// 按官方 `0x14101093c` 解析 `signKey` / `sign_key` 对象（内层兼容 `keyId|key_id`、`signKey|sign_key`、`expireAt|expire_at`），
/// 并兼容平铺字符串 `signKey` 形态。只更新非空字段，绝不用空串覆盖已有密钥。
fn merge_sign_key(secret: &mut Value, container: &Value) {
    let nested = if container["signKey"].is_object() {
        &container["signKey"]
    } else if container["sign_key"].is_object() {
        &container["sign_key"]
    } else {
        &Value::Null
    };
    let source = if nested.is_object() { nested } else { container };
    let key_id = text(source, &["keyId", "key_id"]);
    let sign_key_value = if nested.is_object() {
        text(source, &["signKey", "sign_key"])
    } else {
        text(container, &["signKey", "sign_key"])
    };
    let expire_at = scalar_field(source, &["expireAt", "expire_at"]);
    if !key_id.is_empty() { secret["keyId"] = json!(key_id); }
    if !sign_key_value.is_empty() { secret["signKey"] = json!(sign_key_value); }
    if !expire_at.is_empty() { secret["signKeyExpireAt"] = json!(expire_at); }
}

/// 把 session-complete 端点的载荷合并进 secret，并兜底本次请求的 `sid` / `deviceId`。
pub fn bundle_with_session(
    payload: &Value,
    previous: Option<&Value>,
    fresh: bool,
    sid_hint: &str,
    device_id_hint: &str,
) -> Result<Value> {
    if !payload.is_object() { return Err(Error::http(502, "InsCode 会话端点未返回凭据对象")); }
    let data = if payload["data"].is_object() { &payload["data"] } else { payload };
    let api_key = text(data, &["apiKey", "apikey"]);
    if api_key.is_empty() && (fresh || previous.is_none()) {
        let status = text(data, &["status"]);
        return Err(Error::http(502, if status.is_empty() {
            "InsCode 会话端点未返回 apiKey".to_string()
        } else {
            format!("InsCode 会话状态为 {status}，尚未取得 apiKey")
        }));
    }
    let mut secret = previous.filter(|value| value.is_object()).cloned().unwrap_or_else(|| json!({}));
    if !api_key.is_empty() { secret["apiKey"] = json!(api_key); }
    for (target, keys) in [
        ("username", &["username", "userName"][..]),
        ("nickname", &["nickname"][..]),
        ("plan", &["plan"][..]),
        ("planTier", &["planTier"][..]),
        ("periodEnd", &["periodEnd"][..]),
        ("periodStart", &["periodStart"][..]),
    ] {
        let value = text(data, keys);
        if !value.is_empty() { secret[target] = json!(value); }
    }
    let user_id = scalar_field(data, &["userId", "uid", "user_id"]);
    if !user_id.is_empty() { secret["userId"] = json!(user_id); }

    // 官方 `/complete` SUCCESS 解析器（0x141011842）读取 `token`（5）与 `tokenExpiresAt`（14）。
    let oauth = text(data, &["token", "accessToken", "access_token"]);
    if !oauth.is_empty() { secret["accessToken"] = json!(oauth); }
    let oauth_exp = scalar_field(data, &["tokenExpiresAt", "token_expires_at"]);
    if !oauth_exp.is_empty() { secret["tokenExpiresAt"] = json!(oauth_exp); }

    if data["user"].is_object() {
        let uid = scalar_field(&data["user"], &["id"]);
        if !uid.is_empty() && scalar_field(&secret, &["userId"]).is_empty() { secret["userId"] = json!(uid); }
    }

    let coding_plan = &data["codingPlan"];
    if coding_plan.is_object() {
        let plan = text(coding_plan, &["goodsName", "showPlanTier", "planType"]);
        if !plan.is_empty() { secret["plan"] = json!(plan); }
        let tier = text(coding_plan, &["planTier"]);
        if !tier.is_empty() { secret["planTier"] = json!(tier); }
        let period_end = text(coding_plan, &["periodEnd"]);
        if !period_end.is_empty() { secret["periodEnd"] = json!(period_end); }
        if let Some(models) = coding_plan["supportModels"].as_array() {
            let models = clean_model_ids(models);
            if !models.is_empty() { secret["models"] = json!(models); }
        }
        if let Some(buckets) = coding_plan["buckets"].as_array() {
            if !buckets.is_empty() { secret["buckets"] = json!(buckets); }
        }
    }
    merge_sign_key(&mut secret, data);

    let sid = if sid_hint.trim().is_empty() { text(data, &["sid"]) } else { sid_hint.trim().to_string() };
    if !sid.is_empty() { secret["sid"] = json!(sid); }
    let device_id = if device_id_hint.trim().is_empty() { text(data, &["deviceId"]) } else { device_id_hint.trim().to_string() };
    if !device_id.is_empty() { secret["deviceId"] = json!(device_id); }

    if text(&secret, &["nickname"]).is_empty() {
        let fallback = text(&secret, &["username"]);
        secret["nickname"] = json!(if fallback.is_empty() { "InsCode 账号" } else { &fallback });
    }
    Ok(secret)
}

pub(crate) fn clean_model_ids(values: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let Some(id) = value.as_str().map(str::trim).filter(|s| !s.is_empty() && s.len() <= 512) else { continue };
        if !out.iter().any(|existing| existing == id) { out.push(id.to_string()); }
    }
    out
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let payload = match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            if payload["inputs"].is_object() { payload["inputs"].clone() } else { payload.clone() }
        }
        _ => return Err(Error::http(400, "InsCode 请使用浏览器登录或手动填写 API Key")),
    };
    let api_key = text(&payload, &["apiKey", "api_key"]);
    if api_key.is_empty() { return Err(Error::http(400, "请填写 InsCode API Key")); }
    let mut secret = json!({ "apiKey": api_key });
    for key in ["deviceId", "sid", "plan", "planTier", "periodEnd", "signKeyExpireAt"] {
        let value = scalar_field(&payload, &[key]);
        if !value.is_empty() { secret[key] = json!(value); }
    }
    let username = text(&payload, &["username", "userName"]);
    if !username.is_empty() { secret["username"] = json!(username); }
    let user_id = scalar_field(&payload, &["userId", "uid"]);
    if !user_id.is_empty() { secret["userId"] = json!(user_id); }

    let oauth = text(&payload, &["accessToken", "access_token", "token"]);
    if !oauth.is_empty() { secret["accessToken"] = json!(oauth); }
    let oauth_exp = scalar_field(&payload, &["tokenExpiresAt", "token_expires_at"]);
    if !oauth_exp.is_empty() { secret["tokenExpiresAt"] = json!(oauth_exp); }

    let raw_web = text(&payload, &["webToken", "web_token", "token"]);
    let web_token_value = parse_web_token_input(&raw_web);
    if !web_token_value.is_empty() { secret["webToken"] = json!(web_token_value); }

    merge_sign_key(&mut secret, &payload);
    let nickname = text(&payload, &["nickname"]);
    if !nickname.is_empty() { secret["nickname"] = json!(nickname); }
    let name = text(params, &["name"]);
    if !name.is_empty() { secret["nickname"] = json!(name); }
    Ok(normalized(secret))
}

pub fn ensure() -> Result<String> { access(&sdk::account()?["secret"]) }

const REFRESH_LEAD_MS: i64 = 60_000; // 官方 0x140fc4637：now + 60s >= token_expires_at 时主动刷新

fn credential_refresh_unavailable(message: impl Into<String>) -> Error {
    // 宿主 standard_semantic_for_code：credential_refresh_unavailable -> NoUsageRetry（蕴含不重试，但**不蕴含**重登）。
    Error::http(503, message.into()).with_code("credential_refresh_unavailable")
}

fn refresh_transient(message: impl Into<String>) -> Error {
    Error::http(503, message.into()).with_code("inscode_refresh_transient")
}

fn merge_refresh_payload(mut secret: Value, data: &Value) -> Value {
    let token = text(data, &["access_token", "accessToken"]);
    if !token.is_empty() { secret["accessToken"] = json!(token); }
    let token_exp = scalar_field(data, &["token_expires_at", "tokenExpiresAt"]);
    if !token_exp.is_empty() { secret["tokenExpiresAt"] = json!(token_exp); }
    merge_sign_key(&mut secret, data);
    if data["user"].is_object() {
        let uid = scalar_field(&data["user"], &["id"]);
        if !uid.is_empty() { secret["userId"] = json!(uid); }
        let name = text(&data["user"], &["name"]);
        if !name.is_empty() { secret["nickname"] = json!(name); }
    }
    secret
}

/// 官方 OAuth 刷新核心：调 `/v1/codex/auth/token/refresh?deviceId=...` 并 CAS 写回新 `accessToken` / `signKey`。
///
/// 成功返回**更新后的最新 secret**（或本来就无需变更时的当前 secret）。
/// 只有 HTTP 401（官方 `0x140dde8f8 cmp r14d, 0x191`）返回标准码 `relogin_required`；其余 5xx/网络/业务码错误
/// 一律不携带重登语义，避免把网关抖动或误配误标成「需要重新登录」。绝不写空 `access_token`，绝不重跑 `/complete`。
pub(crate) fn refresh_secret() -> Result<Value> {
    let _lock = AccountLock::acquire()?;
    for attempt in 0..2 {
        let current = sdk::account()?;
        let current_secret = current["secret"].clone();
        let oauth = oauth_token(&current_secret);
        let device_id = text(&current_secret, &["deviceId"]);
        if oauth.is_empty() || device_id.is_empty() {
            return Err(credential_refresh_unavailable(
                "当前账号没有 OAuth access_token 或 deviceId（手动 API Key 或旧版登录的账号），无法调用官方续期接口；现有 API Key 不受影响，如需自动续签签名密钥请重新用浏览器登录一次",
            ));
        }
        let url = upstream::refresh_url(&device_id);
        let headers = upstream::refresh_headers(&oauth, &device_id)?;
        let response = http::open_timeout("POST", &url, headers, None, 10_000)
            .map_err(|error| refresh_transient(format!("InsCode 续期请求未完成：{}", error.message)))?;
        let status = response.status;
        let body_bytes = response.bytes(2 * 1024 * 1024).unwrap_or_default();
        if status == 401 {
            return Err(Error::http(401, "InsCode OAuth 登录态已失效（续期接口返回 401），请重新用浏览器登录")
                .with_code("relogin_required"));
        }
        let parsed: Option<Value> = serde_json::from_slice(&body_bytes).ok();
        if !(200..300).contains(&status) {
            let detail = parsed.as_ref()
                .map(|v| text(v, &["msg", "message", "err"]))
                .unwrap_or_else(|| String::from_utf8_lossy(&body_bytes).chars().take(200).collect());
            let suffix = if detail.trim().is_empty() { String::new() } else { format!("：{}", errors::truncate_utf8(detail.trim(), 300)) };
            return Err(refresh_transient(format!("InsCode 续期接口返回 HTTP {status}{suffix}")));
        }
        let payload = parsed.ok_or_else(|| refresh_transient("InsCode 续期响应不是有效 JSON"))?;
        if errors::business_error(&payload) || payload.get("code").is_some_and(|c| scalar_text(c) != "200") {
            let detail = text(&payload, &["msg", "message", "err"]);
            return Err(refresh_transient(if detail.is_empty() {
                "InsCode 续期响应业务码非 200".to_string()
            } else {
                format!("InsCode 续期失败：{}", errors::truncate_utf8(&detail, 300))
            }));
        }
        let data = &payload["data"];
        if !data.is_object() {
            return Err(refresh_transient("InsCode 刷新响应缺少 data 对象"));
        }
        let new_token = text(data, &["access_token", "accessToken"]);
        if new_token.is_empty() {
            return Err(refresh_transient("刷新响应缺少 access_token"));
        }
        // 与官方一致：保留原长期 `apiKey`（官方刷新只写 auth.json 与 taotoken.json 的 sign_key，不换 apiKey），
        // 同时保持 `deviceId`、`accountIdentity` 不变（由 current_secret 原样保留）。
        let next = merge_refresh_payload(current_secret.clone(), data);
        if next == current_secret { return Ok(next); }
        let public = view(&next);
        let result = sdk::host("account.update", json!({
            "expect": current_secret, "secret": next, "public": public
        }))?;
        if result["updated"] == true { return Ok(next); }
        if attempt == 0 { continue; }
        return Err(Error::http(409, "InsCode 账号凭据正在被其他任务更新，请稍后重试").with_code("inscode_cas_conflict"));
    }
    Err(Error::http(409, "InsCode 账号凭据并发更新冲突").with_code("inscode_cas_conflict"))
}

/// 宿主 `token.refresh`：走官方 `/auth/token/refresh` 续期 OAuth 令牌与 `signKey`，返回网关 `apiKey` 字符串。
pub fn refresh() -> Result<String> {
    let secret = refresh_secret()?;
    access(&secret)
}

pub(crate) fn is_expiring_at(secret: &Value, now_ms: i64, lead_ms: i64) -> bool {
    if oauth_token(secret).is_empty() || text(secret, &["deviceId"]).is_empty() { return false; }
    let exp = scalar_field(secret, &["tokenExpiresAt", "token_expires_at"]);
    if exp.is_empty() { return false; }
    let Some(exp_ms) = time::parse_time_ms(&Value::String(exp)) else { return false };
    now_ms.saturating_add(lead_ms.max(0)) >= exp_ms
}

/// 宿主 `token.expiring`：只对持有 OAuth 凭据的账号按 `tokenExpiresAt`（默认提前 60s，取宿主 `minLeadMs` 较大值）判断。
pub fn expiring(params: &Value) -> bool {
    let Ok(record) = sdk::account() else { return false };
    let lead = sdk::expiring_lead(params, REFRESH_LEAD_MS);
    is_expiring_at(&record["secret"], sdk::now(), lead)
}

/// 判断 OAuth `access_token` 是否已接近或到达过期时间（供 `usage.query` 决定是否先主动续期）。
pub(crate) fn oauth_expiring_soon(secret: &Value) -> bool {
    is_expiring_at(secret, sdk::now(), REFRESH_LEAD_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_payload() -> Value {
        json!({
            "code": 200, "msg": "success",
            "data": {
                "sid": "server-sid", "status": "SUCCESS",
                "token": "oauth-access-token-abc", "tokenExpiresAt": 1_794_119_766_000_i64,
                "apiKey": "sk-test-key-123456",
                "username": "alice", "nickname": "Alice",
                "codingPlan": {
                    "goodsName": "Free Plan", "planTier": "free", "periodEnd": "2026-12-31 23:59:59",
                    "supportModels": ["deepseek-v4-flash", "deepseek-flash", "deepseek-v4-flash", ""],
                    "buckets": [{ "quotaCode": "5_hour", "usagePercent": 43.33 }]
                },
                "signKey": { "keyId": "kid-1", "signKey": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "expireAt": "2026-11-28 00:11:56" }
            }
        })
    }

    #[test]
    fn manual_keys_get_distinct_credential_identities_regardless_of_label() {
        let first = normalize(&json!({ "name": "同名备注", "source": { "kind": "manual", "payload": { "inputs": { "apiKey": "key-one" } } } })).unwrap();
        let second = normalize(&json!({ "name": "同名备注", "source": { "kind": "manual", "payload": { "inputs": { "apiKey": "key-two" } } } })).unwrap();
        let third = normalize(&json!({ "name": "另一个备注", "source": { "kind": "manual", "payload": { "apiKey": "key-one" } } })).unwrap();

        assert_ne!(first["identity"], second["identity"], "不同 API Key 不得互相覆盖");
        assert_eq!(first["identity"], third["identity"], "同一 API Key 改备注不应变成另一个身份");
        assert_eq!(first["public"]["name"], "同名备注");
        assert_ne!(first["secret"]["accountIdentity"], json!("user-InsCode 账号"));
        assert!(first["secret"]["accountIdentity"].as_str().unwrap().starts_with("credential-"));
        assert_eq!(first["public"]["hasAccessToken"], false);
    }

    #[test]
    fn identity_prefers_stable_user_id_and_keeps_saved_identity() {
        let secret = json!({ "apiKey": "k1", "userId": 42, "username": "bob", "nickname": "昵称" });
        assert_eq!(identity(&secret), "user-42");
        let named = json!({ "apiKey": "k1", "username": "bob", "nickname": "昵称" });
        assert_eq!(identity(&named), "user-bob");
        assert_eq!(identity(&json!({ "accountIdentity": "fixed", "username": "x" })), "fixed");
    }

    #[test]
    fn bundle_persists_token_sign_key_and_session_hints() {
        let mut payload = fixture_payload();
        payload["data"].as_object_mut().unwrap().remove("sid");
        let secret = bundle_with_session(&payload, None, true, "request-sid-123", "device-uuid-456").unwrap();
        assert_eq!(secret["sid"], "request-sid-123");
        assert_eq!(secret["deviceId"], "device-uuid-456");
        assert_eq!(secret["keyId"], "kid-1");
        assert_eq!(secret["signKey"], "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");
        assert_eq!(secret["accessToken"], "oauth-access-token-abc");
        assert_eq!(secret["tokenExpiresAt"], "1794119766000");
        assert_eq!(secret["signKeyExpireAt"], "2026-11-28 00:11:56");
        assert_eq!(secret["plan"], "Free Plan");
        assert_eq!(secret["models"], json!(["deepseek-v4-flash", "deepseek-flash"]));
        assert_eq!(identity(&secret), "user-alice");
        let public = view(&secret);
        assert_eq!(public["hasAccessToken"], true);
        assert!(!public.to_string().contains("oauth-access-token-abc"), "public 视图不得泄露 OAuth token");
        assert!(!public.to_string().contains("sk-test-key-123456"));
    }

    #[test]
    fn bundle_supports_official_aliases_and_does_not_clobber_with_empty() {
        let payload = json!({
            "code": 200,
            "data": {
                "status": "SUCCESS", "apikey": "fallback-apikey-99",
                "sign_key": { "key_id": "kid-9", "sign_key": "QUJD", "expire_at": "2027-01-01 00:00:00" },
                "access_token": "acc-9", "token_expires_at": "1794120000"
            }
        });
        let secret = bundle_with_session(&payload, None, true, "sid-9", "dev-9").unwrap();
        assert_eq!(secret["apiKey"], "fallback-apikey-99");
        assert_eq!(secret["keyId"], "kid-9");
        assert_eq!(secret["signKey"], "QUJD");
        assert_eq!(secret["signKeyExpireAt"], "2027-01-01 00:00:00");
        assert_eq!(secret["accessToken"], "acc-9");
        assert_eq!(secret["tokenExpiresAt"], "1794120000");

        // 空字段不得覆盖旧值
        let next = merge_refresh_payload(secret.clone(), &json!({
            "access_token": "acc-new", "token_expires_at": 1794120999000_i64,
            "signKey": { "keyId": "kid-10", "signKey": "", "expireAt": "" },
            "user": { "id": "u-42", "name": "Bob" }
        }));
        assert_eq!(next["accessToken"], "acc-new");
        assert_eq!(next["tokenExpiresAt"], "1794120999000");
        assert_eq!(next["keyId"], "kid-10");
        assert_eq!(next["signKey"], "QUJD", "空 signKey 不得覆盖旧密钥");
        assert_eq!(next["userId"], "u-42");
        assert_eq!(next["nickname"], "Bob");
        assert_eq!(next["apiKey"], "fallback-apikey-99", "续期不得覆盖长期 apiKey");
    }

    #[test]
    fn bundle_preserves_previous_device_id_and_identity_on_refresh() {
        let prev = json!({ "apiKey": "old-key", "deviceId": "dev-keep", "accountIdentity": "credential-keep" });
        let next = bundle_with_session(&fixture_payload(), Some(&prev), false, "", "").unwrap();
        assert_eq!(next["deviceId"], "dev-keep");
        assert_eq!(next["accountIdentity"], "credential-keep");
        assert_eq!(next["apiKey"], "sk-test-key-123456");
    }

    #[test]
    fn manual_normalize_accepts_sign_key_aliases_and_nested_object() {
        let out = normalize(&json!({ "source": { "kind": "manual", "payload": {
            "apiKey": "k", "signKey": { "keyId": "nested-id", "signKey": "nested-b64" }, "signKeyExpireAt": 1710000000
        } } })).unwrap();
        assert_eq!(out["secret"]["keyId"], "nested-id");
        assert_eq!(out["secret"]["signKey"], "nested-b64");
        assert_eq!(out["secret"]["signKeyExpireAt"], "1710000000");
    }

    #[test]
    fn expiring_only_for_oauth_accounts_near_token_expiry() {
        let now = 1_794_119_700_000_i64;
        let exp = now + 30_000;
        assert!(is_expiring_at(&json!({
            "accessToken": "tok", "deviceId": "d", "tokenExpiresAt": exp
        }), now, 60_000));
        assert!(!is_expiring_at(&json!({
            "accessToken": "tok", "deviceId": "d", "tokenExpiresAt": now + 3_600_000
        }), now, 60_000));
        assert!(!is_expiring_at(&json!({ "apiKey": "k", "tokenExpiresAt": exp }), now, 60_000));
        assert!(!is_expiring_at(&json!({
            "accessToken": "tok", "tokenExpiresAt": exp
        }), now, 60_000), "缺 deviceId 不触发后台刷新");
        // 秒级输入自动识别为秒
        assert!(is_expiring_at(&json!({
            "accessToken": "tok", "deviceId": "d", "tokenExpiresAt": (now + 30_000) / 1000
        }), now, 60_000));
    }

    #[test]
    fn web_token_input_accepts_json_bearer_and_raw_and_never_leaks_in_view() {
        assert_eq!(parse_web_token_input("{\"token\":\"eyJabc.def\",\"refreshToken\":\"r\"}"), "eyJabc.def");
        assert_eq!(parse_web_token_input("Bearer eyJabc.def"), "eyJabc.def");
        assert_eq!(parse_web_token_input("  eyJraw  "), "eyJraw");
        assert_eq!(parse_web_token_input("   "), "");

        let out = normalize(&json!({ "source": { "kind": "manual", "payload": {
            "apiKey": "k-123456789", "webToken": "{\"token\":\"secret-web-jwt-xyz\",\"refreshToken\":\"r\"}"
        } } })).unwrap();
        assert_eq!(out["secret"]["webToken"], "secret-web-jwt-xyz");
        assert_eq!(out["public"]["hasWebToken"], true);
        assert!(!out["public"].to_string().contains("secret-web-jwt-xyz"));
    }

    #[test]
    fn error_codes_do_not_accidentally_imply_relogin() {
        let unavail = credential_refresh_unavailable("no oauth token");
        assert_eq!(unavail.code.as_deref(), Some("credential_refresh_unavailable"));
        assert_ne!(unavail.code.as_deref(), Some("relogin_required"));
        let trans = refresh_transient("http 503");
        assert_eq!(trans.code.as_deref(), Some("inscode_refresh_transient"));
        assert_eq!(trans.account_semantic, None);
        assert_eq!(trans.credential_scope, None);
    }
}
