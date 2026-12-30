//! 账号凭据（secret）的打包、视图、身份与刷新。
//!
//! secret 字段（OAuth 会话与手动表单归一后）：
//! - `apiKey`：网关 Bearer Key；
//! - `keyId` / `signKey`：`X-Tt` 签名密钥对（`signKey` 为 base64 字符串）；
//! - `signKeyExpireAt`：签名密钥过期时间（字符串或数字文本）；
//! - `deviceId`：发起 OAuth 会话时使用的设备 id（登录后必须持久化复用）；
//! - `sid`：登录会话 id（优先取响应 `data.sid`，缺省回落本次请求的 `sid`）；
//! - `userId` / `username` / `nickname` / `plan` / `planTier` / `periodStart` / `periodEnd`：账号资料；
//! - `models` / `buckets`：登录/回读快照里的 `supportModels` 与 `buckets`。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};
use sha2::{Digest, Sha256};

use super::login;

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

/// 稳定账号身份：优先用户 ID / 用户名，否则用 API Key 的 SHA-256；绝不使用昵称或备注名。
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

pub fn bundle(payload: &Value, previous: Option<&Value>, fresh: bool) -> Result<Value> {
    bundle_with_session(payload, previous, fresh, "", "")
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
    let api_key = text(data, &["apiKey"]);
    if api_key.is_empty() {
        let status = text(data, &["status"]);
        if fresh || previous.is_none() {
            return Err(Error::http(502, if status.is_empty() {
                "InsCode 会话端点未返回 apiKey".to_string()
            } else {
                format!("InsCode 会话状态为 {status}，尚未取得 apiKey")
            }));
        }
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
    let sign_key = &data["signKey"];
    if sign_key.is_object() {
        let key_id = text(sign_key, &["keyId"]);
        let sign_key_value = text(sign_key, &["signKey"]);
        if !key_id.is_empty() { secret["keyId"] = json!(key_id); }
        if !sign_key_value.is_empty() { secret["signKey"] = json!(sign_key_value); }
        let expire_at = scalar_text(&sign_key["expireAt"]);
        if !expire_at.is_empty() { secret["signKeyExpireAt"] = json!(expire_at); }
    }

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

    let key_id = {
        let direct = text(&payload, &["keyId", "key_id"]);
        if direct.is_empty() { text(&payload["signKey"], &["keyId", "key_id"]) } else { direct }
    };
    if !key_id.is_empty() { secret["keyId"] = json!(key_id); }

    let sign_key = if payload["signKey"].is_object() {
        text(&payload["signKey"], &["signKey", "sign_key"])
    } else {
        text(&payload, &["signKey", "signKeyB64", "sign_key"])
    };
    if !sign_key.is_empty() { secret["signKey"] = json!(sign_key); }

    let nickname = text(&payload, &["nickname"]);
    if !nickname.is_empty() { secret["nickname"] = json!(nickname); }
    let name = text(params, &["name"]);
    if !name.is_empty() { secret["nickname"] = json!(name); }
    Ok(normalized(secret))
}

pub fn ensure() -> Result<String> { access(&sdk::account()?["secret"]) }

fn session_not_ready_error(message: impl Into<String>) -> Error {
    Error::http(503, message.into()).with_code("inscode_session_not_ready")
}

/// 借 session-complete 端点尽力刷新 signKey / 套餐快照（仅在回读 `status == SUCCESS` 时更新）。
///
/// OAuth 会话状态（`WAITING`/`EXPIRED` 或会话端点 401/403）**不等于长期 `apiKey` 失效**，
/// 因此刷新无法完成时返回普通 `inscode_session_not_ready`（HTTP 503）Err：
/// - 不携带 `relogin_required` 语义，避免误把可用账号标记为「需要重新登录」；
/// - 绝不返回 `Ok(旧 token)` 冒充刷新成功（那会触发宿主 `note_refresh_success` 清掉失败计数）；
/// - 只有 secret 实际变化时才 CAS 写回，避免无谓推进宿主 `credential_stamp`。
pub fn refresh() -> Result<String> {
    let initial = sdk::account()?;
    if text(&initial["secret"], &["sid"]).is_empty() {
        return Err(session_not_ready_error(
            "当前账号没有 OAuth 会话 sid，无法通过会话端点刷新签名密钥（现有 API Key 不受影响）",
        ));
    }
    let _lock = AccountLock::acquire()?;
    for attempt in 0..2 {
        let current = sdk::account()?;
        let current_secret = current["secret"].clone();
        let sid = text(&current_secret, &["sid"]);
        if sid.is_empty() {
            return Err(session_not_ready_error("OAuth 会话 sid 已不存在，无法刷新签名密钥"));
        }
        let device_id = text(&current_secret, &["deviceId"]);
        let payload = match login::fetch_session_once_timeout(&sid, &device_id, 8_000) {
            Ok(value) => value,
            Err(error) if error.code.as_deref() == Some("inscode_bind_unauthorized") => {
                return Err(session_not_ready_error(
                    "会话端点拒绝了回读请求（源语义为端点/设备头被拒），未刷新签名密钥；不代表 API Key 已失效",
                ));
            }
            Err(error) => return Err(error),
        };
        let data = if payload["data"].is_object() { &payload["data"] } else { &payload };
        let status = text(data, &["status"]).to_ascii_uppercase();
        if status != "SUCCESS" {
            let shown = if status.is_empty() { "空".to_string() } else { status };
            return Err(session_not_ready_error(
                format!("会话回读当前状态为 {shown}，暂未返回可刷新的密钥（OAuth 会话状态不代表 API Key 失效）"),
            ));
        }
        let next = bundle_with_session(&payload, Some(&current_secret), false, &sid, &device_id)?;
        let next_access = access(&next)?;
        if next == current_secret { return Ok(next_access); }
        let public = view(&next);
        let result = sdk::host("account.update", json!({
            "expect": current_secret, "secret": next, "public": public
        }))?;
        if result["updated"] == true { return Ok(next_access); }
        if attempt == 0 { continue; }
        return Err(Error::http(409, "InsCode 账号凭据正在被其他任务更新，请稍后重试").with_code("inscode_cas_conflict"));
    }
    Err(Error::http(409, "InsCode 账号凭据并发更新冲突").with_code("inscode_cas_conflict"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_payload() -> Value {
        // 形状取自 magpie-inscode test/oauth.test.mjs 标注的真实端点夹具。
        json!({
            "code": 200, "msg": "success",
            "data": {
                "sid": "server-sid", "status": "SUCCESS", "apiKey": "sk-test-key-123456",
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
    fn bundle_persists_session_sid_and_device_id_hints_and_reads_fixture_fields() {
        let mut payload = fixture_payload();
        // 模拟上游响应不回传 sid：用请求时的 sid 兜底。
        payload["data"].as_object_mut().unwrap().remove("sid");
        let secret = bundle_with_session(&payload, None, true, "request-sid-123", "device-uuid-456").unwrap();
        assert_eq!(secret["sid"], "request-sid-123");
        assert_eq!(secret["deviceId"], "device-uuid-456");
        assert_eq!(secret["keyId"], "kid-1");
        assert_eq!(secret["signKey"], "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");
        assert_eq!(secret["signKeyExpireAt"], "2026-11-28 00:11:56");
        assert_eq!(secret["plan"], "Free Plan");
        assert_eq!(secret["models"], json!(["deepseek-v4-flash", "deepseek-flash"]));
        assert_eq!(identity(&secret), "user-alice");
    }

    #[test]
    fn bundle_preserves_previous_device_id_and_identity_on_refresh() {
        let prev = json!({ "apiKey": "old-key", "deviceId": "dev-keep", "accountIdentity": "credential-keep" });
        let next = bundle(&fixture_payload(), Some(&prev), false).unwrap();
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
    fn session_refresh_miss_is_not_marked_as_relogin() {
        let err = session_not_ready_error("会话状态为 WAITING");
        assert_eq!(err.status, Some(503));
        assert_eq!(err.code.as_deref(), Some("inscode_session_not_ready"));
        assert_eq!(err.credential_scope, None);
        assert_eq!(err.account_semantic, None);
    }
}
