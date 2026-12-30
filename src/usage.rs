//! 额度查询（当前版本只展示官方 5 小时套餐窗口；网页「模型赠送免费 Tokens」已停止查询与展示）。
//!
//! 说明：按模型赠送的 100,000 Tokens 额度太小、且需要额外网页 token / 多次 model_detail 请求，
//! 用户明确要求「不显示了」。因此 `usage.query` 不再请求 `model_detail`、不再生成免费 Tokens
//! 卡片，也不再消费 `webToken`；5 小时窗口成为主余额展示。下方保留原设计记录与解析函数，
//! 仅作为历史实现与离线解析测试，不会被运行时调用。
//!
//! 1. **（已停用）各模型赠送免费 Tokens**（用户看到的「当前模型剩余免费 Tokens：100,000 / 100,000」）：
//!    - 来源接口：网页模型体验配额条 `ModelExperienceQuotaBar` 同源
//!      **`POST https://api.taotoken.net/v1/goods/models/model_detail`**（请求体 `{"modelName": "<model_id>"}`）。
//!      网页公开 JS 已证实：`data.goods` 经 `Jn()` 提取——先取 `goods.ext`（`left`/`free`），缺失的从
//!      `goods` 顶层补 `left`/`free`/`expireTime`；UI 计算函数 `zn()` 读取 `left` 与 `free` 显示 `left / free`。
//!    - 认证方式：网页 axios 拦截器（非 admin 接口）发 `Authorization: <token>`（裸 token）+ `x-auth-type: taotoken`。
//!      插件依次尝试：`webToken`（用户可选粘贴网页 `userInfo.token` 或整段 JSON）→ OAuth `accessToken`（Bearer + 裸 token
//!      两种格式）→ `apiKey`（`Bearer` 不带 `x-auth-type`）。401/403 才换下一种凭据格式；首个返回合法 `goods` 的凭据
//!      会锁定给本次剩余模型复用，避免反复重试。仅在 `left` 非空时生成剩余额度读数，绝不把 `free` 模板值冒充剩余。
//!    - `unit` 用 `"Tokens"`，卡片同时放入 `wallets`（`displayName`/`balance`）与 `quotaSources`（`label`/`remaining`/`total`），
//!      顶部 `available` 为首个免费模型剩余 Tokens（宿主前端 `F()` 按 `available` + `unit` 显示余额）。
//!
//! 2. **5 小时套餐滚动窗口**（`codingPlan`）：
//!    - `GET https://api.taotoken.net/v1/codex/coding_plan/overview`（Bearer OAuth `accessToken` + `x-inscode-tt-request-id`），
//!      `buckets[]` 中 `quotaCode == "5_hour"` 的 `usagePercent`（已用百分比）。
//!    - 插件内部处理 OAuth 临期/401 续期重试；**绝不向宿主返回 401 或 `relogin_required`**，失败只走快照或标准 `usage_unavailable`。
//!
//! 通用安全约束：
//! - 常规查询只读、不写 `account.update`（内部 OAuth 续期由 `account::refresh_secret` 自身 CAS 更新）。
//! - 已标 `needsRelogin` 时不返回快照 `Ok`（避免宿主清除标记）。
//! - 当前只展示 5h：实时 5h 成功即返回；失败时若有 5h 快照回退快照，否则返回 `usage_unavailable`。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::{account, errors, time, upstream};

const FIVE_HOUR_CODE: &str = "5_hour";
const FIVE_HOUR_SECONDS: i64 = 5 * 3600;
const CACHE_TTL_MS: i64 = 60_000;
const STALE_CACHE_TTL_MS: i64 = 30_000;
/// 宿主标准码：account_error_semantics.rs 中同时映射 NoUsageRetry 与 usage notice（unqueried）。
const USAGE_UNAVAILABLE_CODE: &str = "usage_unavailable";
/// 单次 usage.query 内部软预算（宿主 network 超时 60~120s，留足余量）。
const FREE_TOKEN_BUDGET_MS: i64 = 18_000;
const MAX_FREE_MODELS: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FreeTokenEntry {
    pub model_id: String,
    pub left: f64,
    pub free: Option<f64>,
    pub expire_ms: Option<i64>,
}

fn num(value: &Value) -> Option<f64> {
    let n = value.as_f64().or_else(|| value.as_str().and_then(|raw| raw.trim().parse().ok()))?;
    if n.is_finite() { Some(n) } else { None }
}

fn non_negative_num(value: &Value) -> Option<f64> {
    num(value).filter(|n| *n >= 0.0)
}

fn bucket_code(bucket: &Value) -> String {
    // 官方桌面端解析器（0x14103dc0f）与网页读 `quotaCode` / `quota_code`；
    // 后者是 TaoToken 网页 `buckets[]` 的真实键名，不能只认 camelCase。
    ["quotaCode", "quota_code"]
        .iter()
        .find_map(|key| bucket.get(*key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn bucket_value<'a>(bucket: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    bucket.get(camel).or_else(|| bucket.get(snake)).filter(|v| !v.is_null())
}

fn bucket_used_percent(bucket: &Value) -> Option<f64> {
    // 官方网页 `usage_percent` 可能是字符串或数字；`num` 两种都收。
    bucket_value(bucket, "usagePercent", "usage_percent").and_then(num)
}

fn bucket_end_time(bucket: &Value) -> Value {
    bucket_value(bucket, "endTime", "end_time").cloned().unwrap_or(Value::Null)
}

fn is_five_hour_code(code: &str) -> bool {
    matches!(code, "5_hour" | "5h" | "5hours" | "5_hours" | "5-hour" | "5_hours_window")
}

fn five_hour_buckets(buckets: &Value) -> Vec<&Value> {
    buckets.as_array().into_iter().flatten()
        .filter(|bucket| is_five_hour_code(&bucket_code(bucket)))
        .collect()
}

pub(crate) fn has_five_hour_window(buckets: &Value) -> bool {
    five_hour_buckets(buckets).into_iter().any(|bucket| bucket_used_percent(bucket).is_some())
}

/// 仅用于诊断：实时概览成功但没解析出 5 小时桶时，把上游实际返回的桶代码/键名写进提示。
fn bucket_diagnostics(buckets: Option<&Value>) -> String {
    let Some(list) = buckets.and_then(Value::as_array) else {
        return "上游未返回 buckets 数组".to_string();
    };
    if list.is_empty() {
        return "上游 buckets 为空数组".to_string();
    }
    let mut codes: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for bucket in list.iter().take(8) {
        let code = bucket_code(bucket);
        if code.is_empty() {
            let object_keys = bucket.as_object().map(|map| {
                let mut ks: Vec<String> = map.keys().cloned().collect();
                ks.sort();
                ks.join(",")
            }).unwrap_or_else(|| "non-object".to_string());
            if !keys.contains(&object_keys) { keys.push(object_keys); }
        } else if !codes.contains(&code) {
            codes.push(code);
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if !codes.is_empty() { parts.push(format!("已返回桶：{}", codes.join("、"))); }
    if !keys.is_empty() { parts.push(format!("未识别的桶字段：{}", keys.join("；"))); }
    if parts.is_empty() { "上游未返回可识别的桶".to_string() } else { parts.join("；") }
}

fn usage_unavailable(message: impl Into<String>) -> Error {
    Error::http(503, message.into()).with_code(USAGE_UNAVAILABLE_CODE)
}

fn missing_oauth_hint(legacy_oauth: bool) -> &'static str {
    if legacy_oauth {
        "当前账号由旧版本插件登录，未保存 OAuth accessToken；重新用浏览器登录一次即可查询实时额度与自动续签签名密钥（现有 API Key 仍可正常对话）"
    } else {
        "当前为手动 API Key 账号，5 小时套餐额度接口未接受 apiKey 凭据（不影响正常对话）"
    }
}

/// 与网页端 `Jn()` 等价：从 `data.goods` 提取免费 Tokens（优先 `goods.ext` 内 left/free，缺失从 `goods` 顶层补）。
/// 已停止展示，仅保留给离线解析测试；`fetch_free_tokens` / `merge_free_tokens` 等同样不再接入 `usage.query`。
#[allow(dead_code)]
pub(crate) fn extract_goods_free_tokens(goods: &Value) -> (Option<f64>, Option<f64>, Option<i64>) {
    if !goods.is_object() { return (None, None, None); }
    let ext_owned: Value = if goods["ext"].is_object() {
        goods["ext"].clone()
    } else if let Some(raw) = goods["ext"].as_str() {
        serde_json::from_str::<Value>(raw).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let ext = if ext_owned.is_object() { &ext_owned } else { &Value::Null };
    let free = non_negative_num(&ext["free"]).or_else(|| non_negative_num(&goods["free"]));
    let left = non_negative_num(&ext["left"]).or_else(|| non_negative_num(&goods["left"]));
    let exp_val = if !ext["expireTime"].is_null() { &ext["expireTime"] } else { &goods["expireTime"] };
    let expire_ms = time::parse_time_ms(exp_val).filter(|ms| *ms > 0);
    (left, free, expire_ms)
}

fn fmt_tokens(n: f64) -> String {
    if n.fract().abs() < 1e-9 {
        let int_val = n as i64;
        let s = int_val.to_string();
        // 千分位分组，和官方 `mt()` 展示风格一致（仅用于文本 summary）
        let bytes = s.as_bytes();
        let mut out = String::new();
        for (i, ch) in bytes.iter().enumerate() {
            if i > 0 && (bytes.len() - i) % 3 == 0 { out.push(','); }
            out.push(*ch as char);
        }
        out
    } else {
        format!("{n:.2}")
    }
}

#[allow(dead_code)]
pub(crate) fn free_token_entries_to_wallets(entries: &[FreeTokenEntry]) -> (Vec<Value>, Vec<Value>) {
    let mut wallets = Vec::new();
    let mut sources = Vec::new();
    for entry in entries {
        let free_opt = entry.free.filter(|f| *f > 0.0);
        let pct = free_opt.map(|f| (entry.left / f * 100.0).clamp(0.0, 100.0));
        let view_text = match free_opt {
            Some(f) => format!("剩余 {} / {} Tokens", fmt_tokens(entry.left), fmt_tokens(f)),
            None => format!("剩余 {} Tokens", fmt_tokens(entry.left)),
        };
        let label = format!("{} 免费 Tokens", entry.model_id);

        let mut wallet = json!({
            "type": "free_token_quota",
            "displayName": label,
            "name": label,
            "unit": "Tokens",
            "balance": entry.left,
            "remaining": entry.left,
            "exhausted": entry.left <= 0.0,
            "balanceView": view_text,
        });
        let mut source = json!({
            "id": format!("free-tokens:{}", entry.model_id),
            "provider": "inscode",
            "label": label,
            "unit": "Tokens",
            "remaining": entry.left,
        });
        if let Some(f) = entry.free {
            let used = (f - entry.left).max(0.0);
            wallet["total"] = json!(f);
            wallet["limit"] = json!(f);
            wallet["used"] = json!(used);
            source["total"] = json!(f);
            source["limit"] = json!(f);
            source["used"] = json!(used);
        }
        if let Some(p) = pct {
            wallet["remainingPercent"] = json!(p);
            source["remainingPercent"] = json!(p);
        }
        if let Some(ms) = entry.expire_ms {
            wallet["expireAt"] = json!(ms);
            wallet["expiresAt"] = json!(ms);
            source["expireAt"] = json!(ms);
            source["expiresAt"] = json!(ms);
        }
        wallets.push(wallet);
        sources.push(source);
    }
    (wallets, sources)
}

/// 把免费 Tokens 读数合并进 usage 结果；若 `base` 为空则从零构造免费 Tokens 结果。
#[allow(dead_code)]
pub(crate) fn merge_free_tokens(base: Option<Value>, secret: &Value, entries: &[FreeTokenEntry], extra_note: Option<&str>) -> Value {
    let (wallets_new, sources_new) = free_token_entries_to_wallets(entries);
    let mut result = base.unwrap_or_else(|| {
        json!({
            "wallets": [], "windows": [], "quotaSources": [],
            "subscription": { "planName": "InsCode 免费套餐" }
        })
    });
    if !result["wallets"].is_array() { result["wallets"] = json!([]); }
    if !result["quotaSources"].is_array() { result["quotaSources"] = json!([]); }
    if let Some(arr) = result["wallets"].as_array_mut() {
        for w in wallets_new { arr.push(w); }
    }
    if let Some(arr) = result["quotaSources"].as_array_mut() {
        for s in sources_new { arr.push(s); }
    }

    let first_left = entries[0].left;
    result["unit"] = json!("Tokens");
    result["available"] = json!(first_left);
    result["freeTokens"] = json!(entries.iter().map(|e| {
        let mut o = json!({
            "modelId": e.model_id, "remainingTokens": e.left,
            "remaining": e.left, "unit": "Tokens",
        });
        if let Some(f) = e.free {
            o["totalTokens"] = json!(f);
            o["total"] = json!(f);
            if f > 0.0 { o["remainingPercent"] = json!((e.left / f * 100.0).clamp(0.0, 100.0)); }
        }
        if let Some(ms) = e.expire_ms { o["expireAt"] = json!(ms); }
        o
    }).collect::<Vec<_>>());

    // 构造摘要文本（最多列 6 个模型 + 计数）
    let mut parts: Vec<String> = Vec::new();
    for e in entries.iter().take(6) {
        parts.push(match e.free.filter(|f| *f > 0.0) {
            Some(f) => format!("{} {}/{}", e.model_id, fmt_tokens(e.left), fmt_tokens(f)),
            None => format!("{} 剩余 {}", e.model_id, fmt_tokens(e.left)),
        });
    }
    let more = if entries.len() > 6 { format!(" 等 {} 个模型", entries.len()) } else { String::new() };
    let mut note = format!("各模型免费 Tokens 独立额度（非通用钱包）：{}{}（单位 Tokens）", parts.join("；"), more);
    if let Some(extra) = extra_note.filter(|s| !s.trim().is_empty()) {
        note.push_str(&format!("；{extra}"));
    }

    let plan_fallback = account::text(secret, &["plan", "planTier"]);
    let sub = &mut result["subscription"];
    if !sub.is_object() { *sub = json!({}); }
    if sub["planName"].as_str().unwrap_or("").is_empty() {
        sub["planName"] = json!(if plan_fallback.is_empty() { "InsCode 免费套餐" } else { &plan_fallback });
    }
    sub["status"] = json!("active");
    sub["remainQuota"] = json!(first_left);
    sub["note"] = json!(note);
    result
}

pub(crate) fn shape(secret: &Value, buckets: Option<&Value>, stale_note: Option<&str>, empty_bucket_note: Option<&str>) -> Value {
    let mut wallets: Vec<Value> = Vec::new();
    let mut window_cards: Vec<Value> = Vec::new();
    let mut first_reset_ms: Option<i64> = None;

    if let Some(buckets) = buckets {
        for bucket in five_hour_buckets(buckets) {
            let Some(raw_used) = bucket_used_percent(bucket) else { continue };
            let used = raw_used.max(0.0);
            let remaining = (100.0 - used).clamp(0.0, 100.0);
            let end_time = bucket_end_time(bucket);
            let reset_ms = time::parse_time_ms(&end_time);
            if wallets.is_empty() { first_reset_ms = reset_ms; }

            let mut wallet = json!({
                "type": "rolling_window", "windowHours": 5, "windowSeconds": FIVE_HOUR_SECONDS,
                "displayName": "5 小时窗口", "unit": "%",
                "used": used, "limit": 100, "total": 100,
                "remaining": remaining, "balance": remaining, "remainingPercent": remaining,
                "exhausted": remaining <= 0.0
            });
            let mut card = json!({
                "window": "5h", "windowCode": "5h", "label": "5 小时窗口",
                "type": "rolling_window", "windowHours": 5, "windowSeconds": FIVE_HOUR_SECONDS,
                "unit": "%", "used": used, "limit": 100, "total": 100,
                "remaining": remaining, "remainingPercent": remaining,
                "exhausted": remaining <= 0.0
            });
            if let Some(text) = end_time.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                wallet["resetAt"] = json!(text);
            }
            if let Some(ms) = reset_ms {
                wallet["resetsAt"] = json!(ms);
                card["resetsAt"] = json!(ms);
            }
            wallets.push(wallet);
            window_cards.push(card);
        }
    }

    let plan = account::text(secret, &["plan", "planTier"]);
    let plan_name = if plan.is_empty() { "InsCode 免费套餐".to_string() } else { plan };
    let period_end = account::text(secret, &["periodEnd"]);
    let mut subscription = json!({ "planName": plan_name });
    if !period_end.is_empty() {
        subscription["planExpiresAt"] = json!(period_end);
        if let Some(ms) = time::parse_time_ms(&json!(period_end)) {
            subscription["expireAt"] = json!(ms);
        }
    }

    let quota_sources = wallets.first()
        .map(|first| five_hour_sources(first, first_reset_ms))
        .unwrap_or_else(|| json!([]));
    let has_wallets = !wallets.is_empty();
    let mut result = json!({ "unit": "%" });
    if let Some(first) = wallets.first() {
        subscription["status"] = json!(if stale_note.is_some() { "unknown" } else { "active" });
        subscription["remainQuota"] = first["remaining"].clone();
        subscription["totalQuota"] = json!(100);
        subscription["usedQuota"] = first["used"].clone();
        result["available"] = first["remaining"].clone();
    } else {
        subscription["status"] = json!("unknown");
        result["available"] = Value::Null;
    }
    result["wallets"] = json!(wallets);
    result["windows"] = json!(window_cards);
    if let Some(note) = stale_note {
        subscription["note"] = json!(note);
        result["warnings"] = json!([note]);
    } else if !has_wallets {
        let detail = empty_bucket_note.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("上游未返回桶详情");
        subscription["note"] = json!(format!("实时额度概览成功，但未解析到 5 小时额度窗口（{detail}）"));
    }
    result["subscription"] = subscription;
    result["quotaSources"] = quota_sources;
    result
}

fn five_hour_sources(window: &Value, reset_ms: Option<i64>) -> Value {
    let mut source = json!({
        "id": "calls:5h", "provider": "inscode", "label": "5 小时滚动窗口",
        "unit": "%", "remaining": window["remaining"], "total": 100, "limit": 100,
        "used": window["used"], "remainingPercent": window["remainingPercent"],
        "window": { "reset": "rolling", "seconds": FIVE_HOUR_SECONDS }
    });
    if let Some(ms) = reset_ms { source["resetsAt"] = json!(ms); }
    Value::Array(vec![source])
}

fn short_reason(error_message: &str) -> String {
    errors_truncate(error_message, 180)
}

fn errors_truncate(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max { return trimmed.to_string(); }
    trimmed.chars().take(max).collect()
}

fn scalar_text(value: &Value) -> String {
    if let Some(s) = value.as_str() { return s.trim().to_string(); }
    if let Some(n) = value.as_i64() { return n.to_string(); }
    if let Some(n) = value.as_u64() { return n.to_string(); }
    String::new()
}

fn error_detail(value: &Value) -> String {
    for key in ["msg", "message", "err"] {
        if let Some(s) = value[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    if let Some(s) = value["error"]["message"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    if let Some(s) = value["error"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    String::new()
}

fn fetch_overview_once(bearer_token: &str) -> std::result::Result<Value, (u16, String)> {
    if bearer_token.trim().is_empty() {
        return Err((0, "当前账号没有可用于额度查询的凭据".to_string()));
    }
    let headers = match upstream::with_request_id(upstream::headers(Some(bearer_token))) {
        Ok(h) => h,
        Err(error) => return Err((0, short_reason(&error.message))),
    };
    let response = match http::open_timeout("GET", upstream::CODING_PLAN_OVERVIEW_URL, headers, None, 8_000) {
        Ok(r) => r,
        Err(error) => return Err((0, format!("额度请求未完成（{}）", short_reason(&error.message)))),
    };
    let status = response.status;
    let bytes = match response.bytes(4 * 1024 * 1024) {
        Ok(b) => b,
        Err(error) => return Err((status, format!("额度响应读取失败（{}）", short_reason(&error.message)))),
    };
    if !(200..300).contains(&status) {
        let detail = serde_json::from_slice::<Value>(&bytes).ok()
            .map(|v| error_detail(&v)).filter(|s| !s.is_empty())
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().chars().take(120).collect());
        let msg = if detail.trim().is_empty() {
            format!("额度接口返回 HTTP {status}")
        } else {
            format!("额度接口 HTTP {status}（{}）", errors_truncate(&detail, 120))
        };
        return Err((status, msg));
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Err((status, "额度接口未返回有效 JSON".to_string())),
    };
    if value.get("code").is_some() {
        let code = scalar_text(&value["code"]);
        if code != "200" {
            let detail = error_detail(&value);
            let msg = if detail.is_empty() {
                format!("额度接口业务码 {code}")
            } else {
                format!("额度接口业务码 {code}（{}）", errors_truncate(&detail, 120))
            };
            return Err((status, msg));
        }
    }
    if !value["data"].is_object() {
        return Err((status, "额度接口响应缺少 data 对象".to_string()));
    }
    Ok(value["data"].clone())
}

fn merge_plan_display(secret: &Value, data: &Value) -> Value {
    let mut out = secret.clone();
    let plan = account::text(data, &["goodsName", "planName", "plan_name", "showPlanTier", "planTier", "plan_tier"]);
    if !plan.is_empty() { out["plan"] = json!(plan); }
    let tier = account::text(data, &["planTier", "plan_tier"]);
    if !tier.is_empty() { out["planTier"] = json!(tier); }
    let period_end = account::text(data, &["periodEnd", "period_end"]);
    if !period_end.is_empty() { out["periodEnd"] = json!(period_end); }
    out
}

/// 5 小时套餐窗口结果：Live(渲染好的 5h shape) 或 Miss(原因)。
enum FiveHourOutcome {
    Live(Value),
    Miss(String),
}

fn fetch_5h_window(secret_in: &Value, marked_relogin: bool) -> FiveHourOutcome {
    let mut secret = secret_in.clone();
    let oauth = account::oauth_token(&secret);
    let using_oauth = !oauth.is_empty();
    let mut bearer = if using_oauth { oauth } else { account::text(&secret, &["apiKey"]) };
    let mut already_refreshed = false;

    if using_oauth && !marked_relogin && account::oauth_expiring_soon(&secret) {
        if let Ok(new_secret) = account::refresh_secret() {
            already_refreshed = true;
            secret = new_secret;
            bearer = account::oauth_token(&secret);
        }
    }

    let mut first = fetch_overview_once(&bearer);
    if let Err((401, _)) = &first {
        if using_oauth && !marked_relogin && !already_refreshed {
            match account::refresh_secret() {
                Ok(new_secret) => {
                    secret = new_secret;
                    bearer = account::oauth_token(&secret);
                    first = fetch_overview_once(&bearer);
                }
                Err(err) => {
                    first = Err((401, format!("额度接口返回 401 且自动续期未完成（{}）", short_reason(&err.message))));
                }
            }
        }
    }

    match first {
        Ok(data) => {
            let display_secret = merge_plan_display(&secret, &data);
            let chosen = data.get("buckets").filter(|v| v.is_array());
            let empty_note = if has_five_hour_window(chosen.unwrap_or(&Value::Null)) {
                None
            } else {
                Some(bucket_diagnostics(chosen))
            };
            // 若实时概览成功但完全没有桶（含5h/周/月全空），视为 Miss 让上层回退，而不是用空卡片盖掉可用免费 Tokens。
            FiveHourOutcome::Live(shape(&display_secret, chosen, None, empty_note.as_deref()))
        }
        Err((_status, reason)) => FiveHourOutcome::Miss(reason),
    }
}

/// 单次 `model_detail` 查询：成功（HTTP 2xx + code==200 + data.goods 对象）返回 `Ok(goods)`，供凭据变体锁定。
#[allow(dead_code)]
fn fetch_model_detail_goods(model_id: &str, headers: Value) -> std::result::Result<Value, (u16, String)> {
    let body = json!({ "modelName": model_id });
    let response = match http::open_timeout("POST", upstream::MODEL_DETAIL_URL, headers, Some(&body), 6_000) {
        Ok(r) => r,
        Err(error) => return Err((0, format!("模型详情请求未完成（{}）", short_reason(&error.message)))),
    };
    let status = response.status;
    let bytes = match response.bytes(2 * 1024 * 1024) {
        Ok(b) => b,
        Err(error) => return Err((status, format!("模型详情响应读取失败（{}）", short_reason(&error.message)))),
    };
    if !(200..300).contains(&status) {
        return Err((status, format!("model_detail HTTP {status}")));
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Err((status, "model_detail 未返回有效 JSON".to_string())),
    };
    if value.get("code").is_some() && scalar_text(&value["code"]) != "200" {
        return Err((status, format!("model_detail 业务码 {}", scalar_text(&value["code"]))));
    }
    if !value["data"]["goods"].is_object() {
        return Err((status, "model_detail 响应缺少 data.goods 对象".to_string()));
    }
    Ok(value["data"]["goods"].clone())
}

struct AuthVariant {
    label: &'static str,
    headers: Value,
}

#[allow(dead_code)]
fn base_detail_headers() -> Value {
    json!({
        "accept": "application/json",
        "content-type": "application/json",
        "user-agent": upstream::USER_AGENT
    })
}

#[allow(dead_code)]
fn build_auth_variants(secret: &Value) -> Vec<AuthVariant> {
    let mut out = Vec::new();
    let web = account::web_token(secret);
    if !web.is_empty() {
        let mut h = base_detail_headers();
        h["authorization"] = json!(web);
        h["x-auth-type"] = json!("taotoken");
        out.push(AuthVariant { label: "网页 token", headers: h });
    }
    let oauth = account::oauth_token(secret);
    if !oauth.is_empty() {
        let mut h_bearer = base_detail_headers();
        h_bearer["authorization"] = json!(format!("Bearer {oauth}"));
        h_bearer["x-auth-type"] = json!("taotoken");
        out.push(AuthVariant { label: "OAuth accessToken（Bearer）", headers: h_bearer });

        let mut h_raw = base_detail_headers();
        h_raw["authorization"] = json!(oauth);
        h_raw["x-auth-type"] = json!("taotoken");
        out.push(AuthVariant { label: "OAuth accessToken（原生）", headers: h_raw });
    }
    let api_key = account::text(secret, &["apiKey"]);
    if !api_key.is_empty() {
        let mut h = base_detail_headers();
        h["authorization"] = json!(format!("Bearer {api_key}"));
        out.push(AuthVariant { label: "API Key（Bearer）", headers: h });
    }
    out
}

#[allow(dead_code)]
fn candidate_model_ids(params: &Value, secret: &Value) -> Vec<String> {
    let explicit = account::text(params, &["model"]);
    if !explicit.is_empty() {
        return vec![explicit];
    }
    let mut raw_ids: Vec<Value> = Vec::new();
    if let Ok(list) = sdk::catalog::cached() {
        if let Some(models) = list["models"].as_array() {
            for m in models {
                if let Some(id) = m["id"].as_str() { raw_ids.push(json!(id)); }
            }
        }
    }
    if let Some(models) = secret["models"].as_array() {
        for m in models {
            if let Some(id) = m.as_str() { raw_ids.push(json!(id)); }
        }
    }
    let mut ids = account::clean_model_ids(&raw_ids);
    if ids.is_empty() {
        // 无目录时的保底候选（官方公开目录中 free=100000 的模型）
        ids = vec!["deepseek-flash".to_string(), "deepseek-v4-flash".to_string()];
    }
    ids.truncate(MAX_FREE_MODELS);
    ids
}

/// 拉取各模型赠送免费 Tokens（只在 `left` 非空时产生剩余读数，绝不拿 `free` 模板值冒充剩余）。
#[allow(dead_code)]
pub(crate) fn fetch_free_tokens(
    secret: &Value,
    params: &Value,
    marked_relogin: bool,
    budget_deadline_ms: i64,
) -> (Vec<FreeTokenEntry>, String) {
    let ids = candidate_model_ids(params, secret);
    let variants = build_auth_variants(secret);
    if variants.is_empty() {
        return (Vec::new(), "当前账号没有可用于 model_detail 查询的凭据".to_string());
    }

    let mut entries: Vec<FreeTokenEntry> = Vec::new();
    let mut locked_variant: Option<usize> = None;
    let mut last_reason = String::new();
    let mut saw_template_only = false;

    for model_id in &ids {
        if sdk::now() > budget_deadline_ms { break; }
        let order: Vec<usize> = match locked_variant {
            Some(vi) => vec![vi],
            None => (0..variants.len()).collect(),
        };
        for vi in order {
            if sdk::now() > budget_deadline_ms { break; }
            match fetch_model_detail_goods(model_id, variants[vi].headers.clone()) {
                Ok(goods) => {
                    locked_variant = Some(vi);
                    let (left, free, expire_ms) = extract_goods_free_tokens(&goods);
                    if let Some(l) = left {
                        entries.push(FreeTokenEntry {
                            model_id: model_id.clone(), left: l, free, expire_ms,
                        });
                    } else {
                        saw_template_only = true;
                        last_reason = format!("{} 的 goods 未返回剩余 left", model_id);
                    }
                    break; // 该模型已成功返回 goods，不再换其它凭据格式重试
                }
                Err((status, reason)) => {
                    last_reason = format!("{}（{}：{}）", reason, variants[vi].label, model_id);
                    // 只有鉴权类失败（401/403）才尝试下一种凭据格式；超时/400/500 换凭据没意义，换下一个模型。
                    if status != 401 && status != 403 {
                        break;
                    }
                }
            }
        }
    }

    if entries.is_empty() {
        let hint = if !account::web_token(secret).is_empty() {
            if locked_variant.is_some() && saw_template_only {
                "；接口返回了免费总量但 left 为空，请确认所用 token 对应该模型的赠送额度"
            } else {
                "；请确认网页 token 未过期（网页 token 可在 taotoken.net 重新登录后从 userInfo.token 复制）"
            }
        } else {
            "；若你的免费 Tokens 是网页端赠送额度，可在「手动填写 API Key」表单的「网页 token」栏粘贴网页 userInfo.token（支持直接粘贴含 token 的 JSON）后再试"
        };
        let reason = if last_reason.is_empty() {
            format!("暂未从 model_detail 取得免费 Tokens 剩余读数{hint}")
        } else {
            format!("{last_reason}{hint}")
        };
        let _ = marked_relogin;
        return (Vec::new(), reason);
    }
    (entries, String::new())
}

pub fn query(params: &Value) -> Result<Value> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let identity = account::text(&record, &["id"]);
    let cache_identity = if identity.is_empty() { account::identity(&secret) } else { identity };
    if cache_identity.is_empty() { return Err(Error::new("InsCode 账号标识缺失")); }
    let explicit_model = account::text(params, &["model"]);
    let cache_key = if explicit_model.is_empty() {
        errors::truncate_utf8(&format!("usage:{cache_identity}"), 120)
    } else {
        errors::truncate_utf8(&format!("usage:{cache_identity}:m:{explicit_model}"), 120)
    };
    let marked_relogin = record["needsRelogin"] == true
        || secret["needsRelogin"] == true
        || record["public"]["needsRelogin"] == true;
    if !marked_relogin {
        if let Ok(cached) = sdk::session_get(&cache_key) {
            if cached.is_object() { return Ok(cached); }
        }
    }

    // 只查官方 5 小时套餐窗口；按模型赠送的 100,000 Tokens 已按用户要求停止展示，
    // 不再请求 model_detail（也避免浪费 18s 软预算和网页 token）。
    let five_outcome = fetch_5h_window(&secret, marked_relogin);

    match five_outcome {
        FiveHourOutcome::Live(v) => {
            let _ = sdk::session_put(&cache_key, v.clone(), CACHE_TTL_MS);
            Ok(v)
        }
        FiveHourOutcome::Miss(overview_miss) => {
            // 实时失败：优先回退上次登录保存的 5h 快照；已标 needsRelogin 时不返回快照 Ok。
            let snapshot_buckets = secret.get("buckets")
                .filter(|v| v.as_array().is_some_and(|list| !list.is_empty())).cloned();
            let snapshot_has_5h = snapshot_buckets.as_ref().is_some_and(has_five_hour_window);

            if !marked_relogin && snapshot_has_5h {
                let note = format!("{overview_miss}；以下为上次保存的 5 小时额度快照（非实时）");
                let result = shape(&secret, snapshot_buckets.as_ref(), Some(&note), None);
                let _ = sdk::session_put(&cache_key, result.clone(), STALE_CACHE_TTL_MS);
                return Ok(result);
            }

            let message = if marked_relogin {
                format!("{overview_miss}；实时额度未确认成功，未改变现有账号状态标记")
            } else {
                overview_miss
            };
            Err(usage_unavailable(errors::truncate_utf8(&message, 900)))
        }
    }
}

/// `admin.action quota.sources`：静态来源返回空表，动态来源随 `usage.query` 返回。
pub fn quota_sources() -> Value { json!([]) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(dead_code)]
    fn extract_goods_free_follows_web_jn_priority_rules() {
        // ext 优先，缺失从 goods 顶层补；支持字符串形式的 ext
        let goods = json!({
            "ext": { "free": 100000, "contextLen": 1000000 },
            "left": 87000, "free": 999999, "expireTime": "2027-01-31 23:59:59"
        });
        let (left, free, exp) = extract_goods_free_tokens(&goods);
        assert_eq!(left, Some(87_000.0));
        assert_eq!(free, Some(100_000.0), "ext.free 优先于 goods 顶层 free");
        assert!(exp.unwrap() > 1_700_000_000_000);

        let goods_str_ext = json!({ "ext": "{\"left\":\"0\"}", "free": 20000 });
        let (left2, free2, _) = extract_goods_free_tokens(&goods_str_ext);
        assert_eq!(left2, Some(0.0), "left=0 是有效读数（已用尽），不能被当成空值");
        assert_eq!(free2, Some(20_000.0));

        let missing_left = json!({ "free": 100000, "left": null });
        let (left3, _, _) = extract_goods_free_tokens(&missing_left);
        assert_eq!(left3, None);
    }

    #[test]
    #[allow(dead_code)]
    fn free_tokens_merge_produces_host_readable_cards_and_summary() {
        let entries = vec![
            FreeTokenEntry { model_id: "deepseek-flash".to_string(), left: 100_000.0, free: Some(100_000.0), expire_ms: None },
            FreeTokenEntry { model_id: "qwen3.8-27b".to_string(), left: 8_500.0, free: Some(10_000.0), expire_ms: None },
        ];
        let out = merge_free_tokens(None, &json!({}), &entries, None);
        assert_eq!(out["unit"], "Tokens");
        assert_eq!(out["available"], 100_000.0);
        assert_eq!(out["subscription"]["status"], "active");
        assert_eq!(out["wallets"].as_array().unwrap().len(), 2);
        assert_eq!(out["wallets"][0]["unit"], "Tokens");
        assert_eq!(out["wallets"][0]["balance"], 100_000.0);
        assert_eq!(out["wallets"][1]["remainingPercent"], 85.0);
        assert_eq!(out["quotaSources"][0]["label"], "deepseek-flash 免费 Tokens");
        assert_eq!(out["quotaSources"][0]["id"], "free-tokens:deepseek-flash");
        assert_eq!(out["quotaSources"][1]["remaining"], 8_500.0);
        assert_eq!(out["quotaSources"][1]["total"], 10_000.0);
        assert_eq!(out["freeTokens"].as_array().unwrap().len(), 2);
        assert!(out["subscription"]["note"].as_str().unwrap().contains("deepseek-flash 100,000/100,000"));
    }

    #[test]
    #[allow(dead_code)]
    fn merge_free_tokens_keeps_existing_5h_window_cards() {
        let base5h = shape(&json!({ "plan": "Free Plan" }), Some(&json!([{ "quotaCode": "5_hour", "usagePercent": 40, "endTime": "2026-10-29 03:30:05" }])), None, None);
        let entries = vec![FreeTokenEntry { model_id: "deepseek-flash".to_string(), left: 90_000.0, free: Some(100_000.0), expire_ms: None }];
        let out = merge_free_tokens(Some(base5h), &json!({}), &entries, Some("另附 5 小时窗口剩余 60%"));
        assert_eq!(out["windows"].as_array().unwrap().len(), 1, "5h 窗口卡片保留");
        assert_eq!(out["wallets"].as_array().unwrap().len(), 2, "5h 钱包 + 免费 Token 钱包");
        assert_eq!(out["available"], 90_000.0, "顶部主余额优先展示免费 Tokens");
        assert_eq!(out["unit"], "Tokens");
    }

    #[test]
    fn five_hour_usage_maps_to_host_wallet_and_window_fields() {
        let secret = json!({ "plan": "Free Plan", "periodEnd": "2026-12-31 23:59:59" });
        let buckets = json!([
            { "quotaCode": "5_hour", "startTime": "2026-10-28 22:30:05", "endTime": "2026-10-29 03:30:05", "usagePercent": 43.33 },
            { "quotaCode": "1_week", "usagePercent": 80 }
        ]);
        let out = shape(&secret, Some(&buckets), None, None);
        assert_eq!(out["unit"], "%");
        assert_eq!(out["subscription"]["status"], "active");
        assert_eq!(out["subscription"]["planName"], "Free Plan");
        assert_eq!(out["subscription"]["planExpiresAt"], "2026-12-31 23:59:59");
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1);
        let wallet = &out["wallets"][0];
        assert!((wallet["used"].as_f64().unwrap() - 43.33).abs() < 1e-9);
        assert!((wallet["balance"].as_f64().unwrap() - 56.67).abs() < 1e-9);
        assert_eq!(wallet["total"], 100);
        assert_eq!(wallet["limit"], 100);
        assert_eq!(out["windows"][0]["remainingPercent"], wallet["remaining"]);
        assert!(out["windows"][0]["resetsAt"].as_i64().unwrap() > 1_700_000_000_000);
        assert_eq!(wallet["resetAt"], "2026-10-29 03:30:05");
    }

    #[test]
    fn snake_case_buckets_and_minute_precision_end_time_supported() {
        let buckets = json!([
            { "quota_code": "5_hour", "usage_percent": "12.5", "end_time": "2026-10-29 03:30" },
            { "quota_code": "1_month", "usage_percent": 3 }
        ]);
        assert!(has_five_hour_window(&buckets));
        let out = shape(&json!({}), Some(&buckets), None, None);
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1);
        assert!((out["wallets"][0]["remaining"].as_f64().unwrap() - 87.5).abs() < 1e-9);
        assert_eq!(out["wallets"][0]["resetAt"], "2026-10-29 03:30");
        assert!(out["wallets"][0]["resetsAt"].as_i64().unwrap() > 0);
    }

    #[test]
    fn empty_bucket_diagnostics_explain_upstream_shape() {
        let out = shape(&json!({}), Some(&json!([])), None, Some("上游 buckets 为空数组"));
        let note = out["subscription"]["note"].as_str().unwrap();
        assert!(note.contains("未解析到 5 小时额度窗口"), "{note}");
        assert!(note.contains("上游 buckets 为空数组"), "{note}");
        assert_eq!(out["subscription"]["status"], "unknown");
        assert!(out["available"].is_null());

        // 上游只返回了无法识别的桶时，提示应带上实际代码/字段名，便于现场定位。
        let buckets = json!([{ "quota_code": "1_week", "usage_percent": 20 }]);
        let diag = bucket_diagnostics(Some(&buckets));
        assert!(diag.contains("1_week"), "{diag}");
        let out2 = shape(&json!({}), Some(&buckets), None, Some(&diag));
        let note2 = out2["subscription"]["note"].as_str().unwrap();
        assert!(note2.contains("1_week"), "{note2}");
        assert!(note2.contains("未解析到 5 小时额度窗口"), "{note2}");
    }

    #[test]
    fn missing_oauth_hints_distinguish_legacy_oauth_from_manual_key() {
        assert!(missing_oauth_hint(true).contains("重新用浏览器登录"));
        assert!(missing_oauth_hint(false).contains("手动 API Key"));
    }

    #[test]
    fn usage_unavailable_uses_builtin_host_notice_code_and_503() {
        let err = usage_unavailable("暂无可读额度");
        assert_eq!(err.code.as_deref(), Some("usage_unavailable"));
        assert_eq!(err.status, Some(503));
        assert_eq!(err.credential_scope, None);
        assert_eq!(err.account_semantic, None);
    }
}
