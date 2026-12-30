//! 模型目录：账号 `supportModels` 快照优先，`GET /api/v1/models`（纯 Bearer）兜底，内置静态回退。
//!
//! 与源 `magpie-inscode` 的 `index.mjs` 实际代码一致：`codingPlan.supportModels` 非空时它是该账号
//! 的权威可用模型列表（不调用 `/models`）；为空时才拉 `/api/v1/models`。
//! 声明 `catalog.accounts.v1` 后宿主按账号保存目录缓存，避免不同套餐账号互相覆盖目录。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{account, upstream};

const DEFAULT_OUTPUT: i64 = 8192;
const MAX_TOKEN_VALUE: i64 = 100_000_000;
const REFRESH_INTERVAL_MS: i64 = 10 * 60_000;

pub fn fallback_models() -> Value {
    // 未声明上下文窗口时不写 maxInputTokens，让主程序 models.dev 补全层或用户覆盖决定真实窗口。
    json!([
        { "id": "deepseek-v4-flash", "name": "DeepSeek V4 Flash",
          "supportsToolCall": true, "supportsImages": false, "supportsVideo": false,
          "supportsReasoning": false, "maxOutputTokens": DEFAULT_OUTPUT }
    ])
}

fn positive_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite() && *n > 0.0).map(|n| n as i64))
        .or_else(|| value.as_str().and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n > 0.0).map(|n| n as i64))
        .filter(|n| *n >= 1 && *n <= MAX_TOKEN_VALUE)
}

fn normalize_row(raw: &Value) -> Option<Value> {
    let id = raw["id"].as_str()
        .or_else(|| raw["model"].as_str())
        .map(str::trim).filter(|id| !id.is_empty() && id.len() <= 512)?;
    let name = raw["name"].as_str().map(str::trim).filter(|name| !name.is_empty())
        .unwrap_or(id);
    let context = ["context_window", "contextWindow", "context_length", "contextLength",
        "max_input_tokens", "maxInputTokens"]
        .iter().map(|key| positive_i64(&raw[*key])).find(Option::is_some).flatten();
    let output = positive_i64(&raw["max_output_tokens"])
        .or_else(|| positive_i64(&raw["maxOutputTokens"]))
        .unwrap_or(DEFAULT_OUTPUT);
    let mut row = json!({
        "id": id, "name": name,
        "supportsToolCall": true, "supportsImages": false, "supportsVideo": false,
        "supportsReasoning": false, "maxOutputTokens": output
    });
    // 只有上游明确给出有效窗口时才声明 maxInputTokens（否则留给宿主 models.dev / 用户覆盖）。
    if let Some(context) = context { row["maxInputTokens"] = json!(context); }
    Some(row)
}

fn models_from_support_ids(value: &Value) -> Vec<Value> {
    let ids = value.as_array().map(|arr| account::clean_model_ids(arr)).unwrap_or_default();
    ids.iter().filter_map(|id| normalize_row(&json!({ "id": id }))).collect()
}

pub fn cached() -> Result<Value> {
    // catalog.get 在按账号模式下尚未写入时返回 null；无账号上下文调用时也会 Err，两者都要安全回退。
    if let Ok(list) = sdk::catalog::cached() {
        if list.is_object() && list["models"].as_array().is_some_and(|rows| !rows.is_empty()) {
            return Ok(list);
        }
    }
    if let Ok(record) = sdk::account() {
        let snapshot = models_from_support_ids(&record["secret"]["models"]);
        if !snapshot.is_empty() {
            return Ok(json!({ "models": snapshot, "meta": { "remote": false, "refreshed_at": 0 } }));
        }
    }
    Ok(json!({ "models": fallback_models(), "meta": { "remote": false, "refreshed_at": 0 } }))
}

pub fn fetch(token: &str) -> Result<Value> {
    let payload = upstream::get("/models", token)?;
    let rows = payload["data"].as_array()
        .or_else(|| payload.as_array())
        .ok_or_else(|| Error::http(502, "InsCode 模型目录缺少模型数组"))?;
    let models: Vec<Value> = rows.iter().filter_map(normalize_row).collect();
    if models.is_empty() {
        return Err(Error::http(502, "InsCode 模型目录返回了空列表，未用静态兜底覆盖真实目录"));
    }
    Ok(json!({ "models": models, "meta": { "remote": true, "refreshed_at": sdk::now() } }))
}

pub fn refresh(params: &Value) -> Result<Value> {
    let force = params["force"].as_bool().unwrap_or(false);
    let previous = cached()?;
    if !force {
        let refreshed_at = previous["meta"]["refreshed_at"].as_i64().unwrap_or(0);
        let age = sdk::now().saturating_sub(refreshed_at);
        if previous["meta"]["remote"] == true && previous["models"].as_array().is_some_and(|m| !m.is_empty())
            && (0..REFRESH_INTERVAL_MS).contains(&age) {
            return Ok(json!({ "refreshed": false,
                "count": previous["models"].as_array().map(Vec::len).unwrap_or(0) }));
        }
    }
    let token = account::ensure()?;

    // 源插件行为：登录账号有 supportModels 时优先使用套餐快照，避免低套餐被全局 /models 越权列表误导。
    if let Ok(record) = sdk::account() {
        let snapshot = models_from_support_ids(&record["secret"]["models"]);
        if !snapshot.is_empty() {
            let count = snapshot.len();
            return Ok(json!({
                "models": snapshot, "count": count, "refreshed": true,
                "meta": { "remote": true, "refreshed_at": sdk::now() }
            }));
        }
    }

    match fetch(&token) {
        Ok(mut list) => {
            let count = list["models"].as_array().map(Vec::len).unwrap_or(0);
            list["refreshed"] = json!(true);
            list["count"] = json!(count);
            Ok(list)
        }
        Err(error) => {
            // 保留宿主已有清单，返回 refreshed:false（宿主不会把它误当远端实时快照持久化）。
            Ok(json!({
                "refreshed": false,
                "count": previous["models"].as_array().map(Vec::len).unwrap_or(0),
                "message": format!("模型目录拉取失败，已保留现有清单：{}", error.message)
            }))
        }
    }
}

fn lookup_id(list: &Value, needle: &str) -> Option<String> {
    list["models"].as_array().into_iter().flatten()
        .find(|model| model["id"] == needle || model["name"] == needle)
        .and_then(|model| model["id"].as_str())
        .map(str::to_string)
}

pub(crate) fn resolve_wire_id(list: &Value, requested: &str) -> String {
    let trimmed = requested.trim();
    if trimmed.is_empty() { return String::new(); }
    // 目录里的 id 原样保留（上游模型 id 本身可能含 `/`，不能 split('/') 取最后一段）。
    if let Some(id) = lookup_id(list, trimmed) { return id; }
    // 仅剥本插件自己的提供商前缀，不剥任意 vendor/ 命名空间。
    if let Some(rest) = trimmed.strip_prefix("inscode/") {
        if let Some(id) = lookup_id(list, rest.trim()) { return id; }
    }
    trimmed.to_string()
}

/// 宿主在传给 `conversation` 前已剥离提供商路由前缀，这里只做目录映射兜底。
pub fn wire_id(requested: &str) -> String {
    let list = cached().unwrap_or_else(|_| json!({}));
    resolve_wire_id(&list, requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_id_never_truncates_slashes_in_upstream_model_ids() {
        let list = json!({ "models": [
            { "id": "vendor/model-x", "name": "Model X" },
            { "id": "deepseek-v4-flash", "name": "DeepSeek V4 Flash" }
        ] });
        assert_eq!(resolve_wire_id(&list, "vendor/model-x"), "vendor/model-x");
        assert_eq!(resolve_wire_id(&list, "Model X"), "vendor/model-x");
        assert_eq!(resolve_wire_id(&list, "inscode/vendor/model-x"), "vendor/model-x");
        assert_eq!(resolve_wire_id(&list, "inscode/deepseek-v4-flash"), "deepseek-v4-flash");
        assert_eq!(resolve_wire_id(&list, "other/model-y"), "other/model-y");
    }

    #[test]
    fn context_is_only_written_when_explicitly_declared_by_upstream() {
        let row = normalize_row(&json!({ "model": "m1", "context_window": "64000" })).unwrap();
        assert_eq!(row["id"], "m1");
        assert_eq!(row["maxInputTokens"], 64_000);
        assert_eq!(row["maxOutputTokens"], 8192);

        for key in ["context_window", "contextWindow", "context_length", "contextLength", "max_input_tokens", "maxInputTokens"] {
            let r = normalize_row(&json!({ "id": "m", key: 200_000 })).unwrap();
            assert_eq!(r["maxInputTokens"], 200_000, "别名 {key} 未识别");
        }
        // 未给窗口或给了无效窗口：省略 maxInputTokens，不硬写 128_000，其他字段仍保留。
        for raw in [
            json!({ "id": "no-ctx" }),
            json!({ "id": "zero-ctx", "context_window": 0 }),
            json!({ "id": "neg-ctx", "context_window": -100 }),
            json!({ "id": "bad-ctx", "context_window": "unknown" }),
            json!({ "id": "huge-ctx", "context_window": 999_999_999_999_i64 }),
        ] {
            let r = normalize_row(&raw).unwrap();
            assert!(r.get("maxInputTokens").is_none(), "{raw} 不应写入 maxInputTokens");
            assert_eq!(r["maxOutputTokens"], 8192);
        }

        assert!(normalize_row(&json!({ "id": "   " })).is_none());
        assert!(normalize_row(&json!({ "id": "x".repeat(513) })).is_none());
    }

    #[test]
    fn support_models_and_fallback_omit_unverified_context_window() {
        let rows = models_from_support_ids(&json!(["a", "b", "a", " "]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "a");
        assert_eq!(rows[1]["id"], "b");
        assert!(rows.iter().all(|r| r.get("maxInputTokens").is_none()));
        let fallback = fallback_models();
        assert_eq!(fallback[0]["id"], "deepseek-v4-flash");
        assert_eq!(fallback[0]["maxOutputTokens"], 8192);
        assert!(fallback[0].get("maxInputTokens").is_none());
    }
}
