//! magpie-inscode 业务规则 → Agent2API 独立 WASM 提供商插件移植与适配。
//!
//! 协议事实来源：`https://github.com/KmBase/magpie-inscode`（MIT）及其参照的 `inscode2api`；
//! 宿主接口与工程结构参照 `ProvidersPlugin/Agent2Providers`（AGPL-3.0-only）及官方 `atomcode` 插件。
//!
//! - **登录**：浏览器 OAuth（UUID `sid` + 持久化 `deviceId`），需 `login.interaction.v1` 获取宿主 `flow`；
//!   另提供手动 API Key（含可选 keyId/signKey）表单。
//! - **对话**：`POST https://taotoken.net/api/v1/chat/completions`，Bearer + `X-Tt` 签名头，SSE 首段缓冲。
//! - **模型**：账号 `supportModels` 优先、`GET /api/v1/models` 兜底，经 `catalog.accounts.v1` 按账号隔离。
//! - **用量**：幂等 session-complete 回读 `codingPlan.buckets` 的 5 小时窗口（60 秒会话缓存，只读不写凭据）。

mod account;
mod chat;
mod errors;
mod i18n;
mod login;
mod models;
mod sign;
mod time;
mod upstream;
mod usage;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{attach, class};
    let meta = json!({
        "id": "inscode", "label": "InsCode", "order": 100,
        "capabilities": {
            "chat": true, "stateful": false, "refresh": true, "model_refresh": true,
            "usage": true, "checkin": false, "claims": false, "web_login": true,
            "sse_model_rewrite": false, "sse_strip_newline_chunks": false,
            "anonymous_default_session": false, "system_proxy_when_unset": false,
            "refresh_uses_account": true, "supports_default_model": false,
            "env_credentials": false
        },
        "login_methods": [{ "kind": "browser", "button": "浏览器登录" }],
        "account_features": { "identifier": ["username", "userId"], "long_lived": true, "usage": true },
        "default_models": models::fallback_models(),
        "refusal_finishes": ["content_filter", "safety"]
    });
    attach(
        meta,
        vec![
            class("bad_request", &[400, 413, 422], &["inscode_request_rejected"]),
            class("auth", &[401], &["inscode_token_expired", "inscode_sign_rejected",
                "inscode_sign_key_missing", "inscode_sign_key_invalid"]),
            class("quota", &[429], &["inscode_quota_limited"]),
            class("content", &[403], &["content_filter"]),
        ],
        vec![],
    )
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "admin.action" if params["action"] == "auth.methods" => Ok(i18n::login_methods(
            login::methods(),
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "admin.action" if params["action"] == "quota.sources" => Ok(usage::quota_sources()),
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"]))),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.refresh" => Ok(json!(account::refresh()?)),
        // 不做后台定时续期：OAuth /complete 会话在登录后常回 WAITING，定时刷新只会累计失败。
        "token.expiring" => Ok(json!(false)),
        "login.start" => login::start(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => login::cancel(),
        "models.list" => models::cached(),
        "models.refresh" => models::refresh(&params),
        "usage.query" => usage::query(),
        "conversation" => { chat::forward(params)?; Ok(Value::Null) }
        "classify" => Ok(errors::classify(
            params["status"].as_u64().unwrap_or(502) as u16,
            &params["body"],
        )),
        "is_error_response" => Ok(json!(
            params["status"].as_u64().unwrap_or(502) >= 400 || errors::business_error(&params["body"])
        )),
        "error.policy" => Ok(json!({ "stop": false })),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "reasoning_patch" => Ok(json!({ "action": "skip", "reason": "InsCode 网关为 OpenAI 兼容透传，保持原请求" })),
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        _ => Err(Error::unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_matches_pack_manifest_without_overdeclaring_relogin_semantics() {
        let pack: Value = serde_json::from_str(include_str!("../pack.json")).unwrap();
        let meta = metadata();
        assert_eq!(meta["id"], pack["providers"][0]["id"]);
        assert_eq!(meta["label"], pack["providers"][0]["label"]);
        assert_eq!(meta["order"], pack["providers"][0]["order"]);
        assert_eq!(meta["capabilities"]["web_login"], true);
        assert_eq!(meta["capabilities"]["refresh"], true);
        assert_eq!(meta["capabilities"]["usage"], true);
        assert!(meta["error_classifications"].as_array().is_some());
        // usage_unavailable 由宿主 standard_semantic_for_code 内置映射 NoUsageRetry，无需 error_semantics。
        assert!(meta.get("error_semantics").is_none());
    }

    #[test]
    fn manifest_declares_required_login_and_per_account_capabilities() {
        let wasm: Value = serde_json::from_str(include_str!("../wasm.json")).unwrap();
        let req: Vec<&str> = wasm["requires"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        for required in ["login.interaction.v1", "login.forms.v1", "state.v1", "catalog.accounts.v1",
            "catalog.v1", "accounts.cas.v1", "http.timeout.v1", "http.v1"] {
            assert!(req.contains(&required), "wasm.json 缺少 {required}");
        }
        assert_eq!(wasm["verified"], false, "未完成真实账号全链路验收前 verified 必须保持 false");
    }
}
