//! 模型目录：按套餐 `supportModels` 过滤可用模型 + 官方公开模型目录补充富元数据，`/models` 兜底。
//!
//! 官方 v2.4.5 事实：
//! - 可用模型集合：套餐 `supportModels`（Coding Plan 下发）是该账号权威可用范围，不能拿全局目录越权放开；
//! - 富元数据公开目录（`taotoken_model_catalog`，`0x140da4f89`）：
//!   `GET https://api.taotoken.net/v1/open/model/model_list` —— 完全免鉴权（只有 Accept: application/json 与
//!   `x-inscode-tt-request-id`），官方缓存 TTL 为 600 秒，失败回落旧缓存；
//!   线上真实响应（已实测公开接口）：`{"code":200,"msg":"success","data":[...]}`，每项含
//!   `id`、`name`、`desc`、`ext.contextLen`（camelCase！如 1000000）、`ext.maxTokens`、
//!   `supportedModalities`（如 `["text","image_url"]`）、`ext.capabilities.{thinking,vision,function_calling}` 与
//!   `ext.tags`（如 `深度思考`、`图片理解`）。
//! - 按 API Key 拉模型：`GET https://api.taotoken.net/coding/v1/models`（官方登录 SUCCESS 自动装配 `0x140dfec36`）
//!   与 `GET https://api.taotoken.net/v1/models`（`taotoken_fetch_models` `0x140dfdf47`）——均 GET、纯
//!   `Bearer <apiKey>`、不签名、带 `x-inscode-tt-request-id`；响应 `data` 数组（兼容 `models` 数组/根数组），
//!   条目含 `id`、`context_len`、`modalities`。
//! - 上下文窗口纪律（用户明确要求）：**上游确实没给窗口时省略 `maxInputTokens`**，绝不硬写 128K 或 1M。

use std::collections::BTreeMap;

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::{account, upstream};

const DEFAULT_OUTPUT: i64 = 8192;
const MAX_TOKEN_VALUE: i64 = 100_000_000;
const REFRESH_INTERVAL_MS: i64 = 10 * 60_000;
const PUBLIC_CACHE_KEY: &str = "inscode:model-catalog:v1";
const PUBLIC_CACHE_TTL_MS: i64 = 600_000; // 与官方 taotoken_catalog 缓存 600s 对齐

pub fn fallback_models() -> Value {
    // 未声明上下文窗口时不写 maxInputTokens，让主程序 models.dev 补全层或用户覆盖决定真实窗口。
    // id 取官方 InsCode 客户端实际下发的 `deepseek-flash`（本机 taotoken.json enabled_models 亦为它）；
    // 旧版本内置的 `deepseek-v4-flash` 在部分账号上会命中上游 "requires active Coding Plan quota"。
    json!([
        { "id": "deepseek-flash", "name": "DeepSeek-Flash",
          "supportsToolCall": true, "supportsImages": true, "supportsVideo": false,
          "supportsReasoning": true, "maxOutputTokens": DEFAULT_OUTPUT }
    ])
}

/// 历史内置模型 id 到当前官方模型 id 的别名映射。
///
/// 0.1.x/0.2.0 静态兜底曾使用 `deepseek-v4-flash`；官方客户端与本机
/// `taotoken.json` 的 `enabled_models` 实际使用 `deepseek-flash`。仅在上游明确
/// 拒绝旧 id（模型需要有效 Coding Plan）时由调用方按账号映射重试一次，
/// 不改变账号 `supportModels` 的权威范围，也不静默篡改用户显式选择的模型。
pub(crate) fn legacy_alias_id(requested: &str) -> Option<&'static str> {
    match requested.trim().to_ascii_lowercase().as_str() {
        "deepseek-v4-flash" | "deepseek-v4.1-flash" | "deepseek-v4.1-flash-1017" => Some("deepseek-flash"),
        _ => None,
    }
}

fn positive_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite() && *n > 0.0).map(|n| n as i64))
        .or_else(|| value.as_str().and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n > 0.0).map(|n| n as i64))
        .filter(|n| *n >= 1 && *n <= MAX_TOKEN_VALUE)
}

fn lookup_field<'a>(raw: &'a Value, ext: Option<&'a Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(v) = raw.get(*key).filter(|v| !v.is_null()) { return Some(v); }
        if let Some(v) = ext.and_then(|e| e.get(*key)).filter(|v| !v.is_null()) { return Some(v); }
    }
    None
}

fn lookup_text(raw: &Value, ext: Option<&Value>, keys: &[&str]) -> String {
    lookup_field(raw, ext, keys).and_then(Value::as_str).map(str::trim)
        .filter(|s| !s.is_empty()).unwrap_or("").to_string()
}

fn string_list(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten()
        .filter_map(Value::as_str).map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty())
        .collect()
}

fn normalize_row(raw: &Value) -> Option<Value> {
    let id = raw["id"].as_str().or_else(|| raw["model"].as_str())
        .map(str::trim).filter(|id| !id.is_empty() && id.len() <= 512)?;
    let ext = raw.get("ext").filter(|v| v.is_object());
    let mut name = lookup_text(raw, ext, &["name", "display_name", "displayName"]);
    if name.is_empty() { name = id.to_string(); }

    // 上下文窗口：优先官方模型接口 context_len / 公开目录 ext.contextLen，再兼容其它常见键。
    let context = ["context_len", "contextLen", "context_window", "contextWindow", "context_length",
        "contextLength", "max_input_tokens", "maxInputTokens"]
        .iter().filter_map(|key| lookup_field(raw, ext, &[*key]).and_then(positive_i64)).next();
    let output = lookup_field(raw, ext, &["max_tokens", "maxTokens", "max_output_tokens", "maxOutputTokens"])
        .and_then(positive_i64).unwrap_or(DEFAULT_OUTPUT);

    let modalities = [
        string_list(&raw["supportedModalities"]),
        string_list(&raw["modalities"]),
        ext.map(|e| string_list(&e["modalities"])).unwrap_or_default(),
    ].concat();
    let caps = raw.get("capabilities").filter(|v| v.is_object())
        .or_else(|| ext.and_then(|e| e.get("capabilities")).filter(|v| v.is_object()));
    let tags_joined = [
        ext.map(|e| e["tags"].as_array().cloned().unwrap_or_default()).unwrap_or_default(),
        raw["tags"].as_array().cloned().unwrap_or_default(),
    ].concat().into_iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect::<Vec<_>>().join("|").to_ascii_lowercase();

    let tool_call = raw["supportsToolCall"].as_bool()
        .or_else(|| caps.and_then(|c| c["function_calling"].as_bool())).unwrap_or(true);
    let images_by_meta = modalities.iter().any(|m| m == "image" || m == "image_url" || m.starts_with("image/"))
        || caps.and_then(|c| c["vision"].as_bool()).unwrap_or(false)
        || ["图片理解", "视觉理解", "视觉模型", "多模态"].iter().any(|tag| tags_joined.contains(&tag.to_ascii_lowercase()))
        || ["vision", "vl", "visual"].contains(&lookup_text(raw, ext, &["model_type", "modelType"]).to_ascii_lowercase().as_str());
    let supports_images = raw["supportsImages"].as_bool().or_else(|| raw["supports_images"].as_bool()).unwrap_or(images_by_meta);
    let supports_video = raw["supportsVideo"].as_bool().or_else(|| raw["supports_video"].as_bool())
        .unwrap_or_else(|| modalities.iter().any(|m| m == "video" || m == "video_url" || m.starts_with("video/")));
    let reasoning_by_meta = caps.and_then(|c| c["thinking"].as_bool()).unwrap_or(false)
        || ["深度思考", "推理", "reasoning"].iter().any(|tag| tags_joined.contains(&tag.to_ascii_lowercase()));
    let supports_reasoning = raw["supportsReasoning"].as_bool().unwrap_or(reasoning_by_meta);

    let mut row = json!({
        "id": id, "name": name,
        "supportsToolCall": tool_call, "supportsImages": supports_images,
        "supportsVideo": supports_video, "supportsReasoning": supports_reasoning,
        "maxOutputTokens": output
    });
    // 只有上游明确给出有效窗口时才声明 maxInputTokens（否则留给宿主 models.dev / 用户覆盖）。
    if let Some(context) = context { row["maxInputTokens"] = json!(context); }
    Some(row)
}

fn models_from_support_ids(value: &Value) -> Vec<Value> {
    let ids = value.as_array().map(|arr| account::clean_model_ids(arr)).unwrap_or_default();
    ids.iter().filter_map(|id| normalize_row(&json!({ "id": id }))).collect()
}

/// 用公开目录规范化后的元数据按 `supportModels` 顺序生成模型行；目录里没有的 id 保持无窗口声明的基础行。
fn enrich_support_ids(ids: &[String], public: &BTreeMap<String, Value>) -> Vec<Value> {
    ids.iter().map(|id| {
        if let Some(row) = public.get(id).filter(|r| r.is_object()) {
            row.clone()
        } else {
            normalize_row(&json!({ "id": id })).unwrap_or_else(|| json!({ "id": id }))
        }
    }).collect()
}

fn cached_public_map() -> BTreeMap<String, Value> {
    if let Ok(cached) = sdk::session_get(PUBLIC_CACHE_KEY) {
        if let Some(obj) = cached.as_object() {
            return obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
    }
    BTreeMap::new()
}

/// 拉取免鉴权公开模型目录 `GET /v1/open/model/model_list` 并缓存规范化行 600 秒；失败回落旧缓存或空表。
fn public_map(force: bool) -> BTreeMap<String, Value> {
    if !force {
        let cached = cached_public_map();
        if !cached.is_empty() { return cached; }
    }
    let fetched: Result<BTreeMap<String, Value>> = (|| {
        let headers = upstream::with_request_id(upstream::headers(None))?;
        let response = http::open_timeout("GET", upstream::MODEL_CATALOG_URL, headers, None, 15_000)?;
        let payload = upstream::response_json(response)?;
        let rows = payload["data"].as_array()
            .or_else(|| payload["models"].as_array())
            .or_else(|| payload.as_array())
            .ok_or_else(|| Error::http(502, "InsCode 公开模型目录缺少 data 数组"))?;
        let mut map = BTreeMap::new();
        for raw in rows {
            if let Some(row) = normalize_row(raw) {
                if let Some(id) = row["id"].as_str() { map.insert(id.to_string(), row); }
            }
        }
        Ok(map)
    })();
    match fetched {
        Ok(map) if !map.is_empty() => {
            let obj: serde_json::Map<String, Value> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let _ = sdk::session_put(PUBLIC_CACHE_KEY, Value::Object(obj), PUBLIC_CACHE_TTL_MS);
            map
        }
        _ => cached_public_map(),
    }
}

pub fn cached() -> Result<Value> {
    // catalog.get 在按账号模式下尚未写入时返回 null；无账号上下文调用时也会 Err，两者都要安全回退。
    if let Ok(list) = sdk::catalog::cached() {
        if list.is_object() && list["models"].as_array().is_some_and(|rows| !rows.is_empty()) {
            return Ok(list);
        }
    }
    if let Ok(record) = sdk::account() {
        let ids = record["secret"]["models"].as_array().map(|arr| account::clean_model_ids(arr)).unwrap_or_default();
        if !ids.is_empty() {
            let rows = enrich_support_ids(&ids, &cached_public_map());
            return Ok(json!({ "models": rows, "meta": { "remote": false, "refreshed_at": 0 } }));
        }
    }
    Ok(json!({ "models": fallback_models(), "meta": { "remote": false, "refreshed_at": 0 } }))
}

fn fetch_models_from_url(url: &str, token: &str) -> Result<Vec<Value>> {
    let headers = upstream::with_request_id(upstream::headers(Some(token)))?;
    let response = http::open_timeout("GET", url, headers, None, 20_000)?;
    let payload = upstream::response_json(response)?;
    let rows = payload["data"].as_array()
        .or_else(|| payload["models"].as_array())
        .or_else(|| payload.as_array())
        .ok_or_else(|| Error::http(502, "InsCode 模型目录缺少 data/models 数组"))?;
    let models: Vec<Value> = rows.iter().filter_map(normalize_row).collect();
    if models.is_empty() {
        return Err(Error::http(502, "InsCode 模型目录返回了空列表，未用静态兜底覆盖真实目录"));
    }
    Ok(models)
}

pub fn fetch(token: &str) -> Result<Vec<Value>> {
    match fetch_models_from_url(upstream::MODELS_CODING_URL, token) {
        Ok(models) => Ok(models),
        Err(first_err) => fetch_models_from_url(upstream::MODELS_V1_URL, token)
            .map_err(|second_err| Error::http(502, format!(
                "InsCode 模型目录拉取失败（coding/v1：{}；/v1：{}）",
                first_err.message.chars().take(120).collect::<String>(),
                second_err.message.chars().take(120).collect::<String>(),
            )).with_code("inscode_models_unavailable")),
    }
}

fn refresh_outcome(models: Vec<Value>) -> Value {
    let count = models.len();
    json!({
        "models": models, "count": count, "refreshed": true,
        "meta": { "remote": true, "refreshed_at": sdk::now() }
    })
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

    // 1. 账号 `supportModels` 快照优先：保留套餐可用集合过滤，并用官方公开目录补充 contextLen/模态等富元数据。
    if let Ok(record) = sdk::account() {
        let ids = record["secret"]["models"].as_array().map(|arr| account::clean_model_ids(arr)).unwrap_or_default();
        if !ids.is_empty() {
            let meta = public_map(force);
            let rows = enrich_support_ids(&ids, &meta);
            return Ok(refresh_outcome(rows));
        }
    }

    // 2. 无 supportModels 快照：走官方按 Key 拉模型接口（GET、Bearer apiKey、不签名）。
    let token = account::ensure()?;
    match fetch(&token) {
        Ok(models) => Ok(refresh_outcome(models)),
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

        for key in ["context_len", "contextLen", "context_window", "contextWindow", "context_length",
            "contextLength", "max_input_tokens", "maxInputTokens"] {
            let r = normalize_row(&json!({ "id": "m", key: 200_000 })).unwrap();
            assert_eq!(r["maxInputTokens"], 200_000, "别名 {key} 未识别");
        }

        // 未给窗口或给了无效窗口：省略 maxInputTokens，不硬写 128_000 或 1_000_000。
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
    fn public_catalog_shape_maps_ext_context_len_tokens_and_modalities() {
        // 结构取自公开接口 /v1/open/model/model_list 真实返回（已去掉价格/icon 等无关字段）。
        let raw = json!({
            "id": "deepseek-flash", "name": "DeepSeek-Flash", "type": "modelv2",
            "supportedModalities": ["text", "image_url"],
            "ext": {
                "displayName": "deepseek-flash", "type": "chat",
                "contextLen": 1000000, "maxTokens": 384000,
                "tags": ["文本模型", "深度思考", "图片理解"]
            }
        });
        let row = normalize_row(&raw).unwrap();
        assert_eq!(row["id"], "deepseek-flash");
        assert_eq!(row["name"], "DeepSeek-Flash");
        assert_eq!(row["maxInputTokens"], 1_000_000);
        assert_eq!(row["maxOutputTokens"], 384_000);
        assert_eq!(row["supportsImages"], true);
        assert_eq!(row["supportsVideo"], false);
        assert_eq!(row["supportsReasoning"], true);

        let video_row = normalize_row(&json!({
            "id": "glm-5.4", "supportedModalities": ["text", "image", "video"],
            "ext": { "contextLen": 1000000, "maxTokens": 128000 }
        })).unwrap();
        assert_eq!(video_row["supportsVideo"], true);
        assert_eq!(video_row["supportsImages"], true);

        // /v1/models 与 /coding/v1/models 的 context_len + modalities 形态
        let per_key = normalize_row(&json!({
            "id": "vendor/model-x", "context_len": 64000, "modalities": ["text"], "max_tokens": 16384
        })).unwrap();
        assert_eq!(per_key["maxInputTokens"], 64000);
        assert_eq!(per_key["maxOutputTokens"], 16384);
        assert_eq!(per_key["supportsImages"], false);
    }

    #[test]
    fn enrich_support_ids_keeps_plan_filter_and_only_writes_real_windows() {
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), normalize_row(&json!({
            "id": "a", "contextLen": 200_000, "maxTokens": 16_384, "supportedModalities": ["text", "image_url"]
        })).unwrap());
        let ids = vec!["a".to_string(), "not-in-public-catalog".to_string()];
        let rows = enrich_support_ids(&ids, &map);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["maxInputTokens"], 200_000);
        assert_eq!(rows[0]["supportsImages"], true);
        assert!(rows[1].get("maxInputTokens").is_none(), "公开目录未收录的 supportModel 不得编造窗口");
        assert_eq!(rows[1]["id"], "not-in-public-catalog");
    }

    #[test]
    fn support_models_and_fallback_omit_unverified_context_window() {
        let rows = models_from_support_ids(&json!(["a", "b", "a", " "]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "a");
        assert_eq!(rows[1]["id"], "b");
        assert!(rows.iter().all(|r| r.get("maxInputTokens").is_none()));
        let fallback = fallback_models();
        assert_eq!(fallback[0]["id"], "deepseek-flash");
        assert_eq!(fallback[0]["maxOutputTokens"], 8192);
        assert!(fallback[0].get("maxInputTokens").is_none());
    }

    #[test]
    fn legacy_alias_maps_old_bundled_ids_to_official_model_only() {
        assert_eq!(legacy_alias_id("deepseek-v4-flash"), Some("deepseek-flash"));
        assert_eq!(legacy_alias_id("deepseek-v4.1-flash"), Some("deepseek-flash"));
        assert_eq!(legacy_alias_id("deepseek-flash"), None);
        assert_eq!(legacy_alias_id("qwen3-vl-8b-instruct"), None);
    }
}
