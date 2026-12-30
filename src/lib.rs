//! InsCode（CSDN TaoToken）Agent2API WASM 提供商插件（协议对齐官方 InsCode 桌面客户端 v2.4.5）。
//!
//! 协议事实经官方 v2.4.5 二进制（`InsCode.exe`，Authenticode 签名有效）纯静态反汇编与前端明文交叉核验，
//! 并参考 `https://github.com/KmBase/magpie-inscode`（MIT）；宿主接口遵循 `ProvidersPlugin/Agent2Providers`。
//!
//! - **登录**：浏览器 OAuth `https://taotoken.net/oauth?sid=<uuid4>` 后轮询
//!   `POST https://api.taotoken.net/v1/codex/session/{sid}/complete?deviceId=...`（仅登录期间调用；
//!   只把 `EXPIRED`/`CONSUMED` 判终态），SUCCESS 持久化 `apiKey`、OAuth `token`（存为 `accessToken`）、
//!   `tokenExpiresAt`、`signKey`/`keyId` 与 `deviceId`；另提供手动 API Key 表单。
//! - **对话**：`POST https://api.taotoken.net/coding/v1/chat/completions`，Bearer `apiKey` +
//!   6 个 `X-Tt-*` 签名头（canonical path 为 `/coding/v1/chat/completions`）+ `x-inscode-tt-request-id`，SSE 首段缓冲。
//! - **续期**：`POST https://api.taotoken.net/v1/codex/auth/token/refresh?deviceId=...`（Bearer OAuth `accessToken`），
//!   轮换 `accessToken` 与 `signKey`；401 才报 `relogin_required`，`token.expiring` 按 `tokenExpiresAt` 判定。
//! - **模型**：账号 `supportModels` 定范围 + 官方公开目录 `/v1/open/model/model_list` 补 `contextLen` 等元数据，
//!   `/coding/v1/models`（回落 `/v1/models`）按 Key 拉取兜底，经 `catalog.accounts.v1` 按账号隔离；
//!   上游未给窗口时省略 `maxInputTokens`。
//! - **用量**：`GET https://api.taotoken.net/v1/codex/coding_plan/overview`（Bearer OAuth `accessToken`，不依赖 sid），
//!   映射 5 小时窗口 `buckets`（60 秒会话缓存，只读不写凭据；失败回退快照或标准 `usage_unavailable`）。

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
            // 模型级不可用（如上游 429 要求有效 Coding Plan）：宿主识别的
            // account_model_unavailable 走模型级冷却 + 换账号，不套额度窗口冷却。
            class("unsupported", &[], &["account_model_unavailable"]),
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
        // 仅当 secret 含 OAuth accessToken/deviceId 且 tokenExpiresAt 临近时触发后台续期（手动 API Key 永不触发）。
        "token.expiring" => Ok(json!(account::expiring(&params))),
        "login.start" => login::start(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => login::cancel(),
        "models.list" => models::cached(),
        "models.refresh" => models::refresh(&params),
        "usage.query" => usage::query(&params),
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
