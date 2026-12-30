//! 免费额度查询：官方 Coding Plan 套餐概览 `codingPlan.buckets` → 5 小时滚动窗口。
//!
//! 官方 v2.4.5 事实（反汇编 + 无凭据路由探测双重确认）：
//! - 账户菜单「近 5 小时 / 本周 / 本月」来自 Tauri 命令 `coding_plan_overview`：
//!   **`GET https://api.taotoken.net/v1/codex/coding_plan/overview`**（HTTP 状态函数 `0x140df9c5b`）；
//! - 请求头为 `Authorization: Bearer <OAuth access_token>` + `x-inscode-tt-request-id`（UUID v4）+ 官方 UA；
//!   **不带 sid、不带 X-Tt 签名、不带 X-Tt-Device-Id、无 body**；
//! - 官方 `/complete` 只用于登录轮询，SUCCESS 后再也不调用；服务端会话事后回 `WAITING` 对官方毫无影响；
//! - 响应为 `{"code":200,"data":{...}}`：`data.buckets[]` 键名为 `quotaCode`、`usagePercent`（已用百分比）、
//!   `endTime`（`YYYY-MM-DD HH:mm` 或带秒），桶码 `"5_hour"` / `"1_week"` / `"1_month"`；
//!   `data` 还含 `goodsName`、`planTier`、`showPlanTier`、`periodEnd`、`supportModels`；
//! - 官方凭据失效策略：access_token 临期 60 秒先刷新，401 时刷新后重试一次；刷新/重试仍失败时前端保留旧值。
//!
//! 宿主集成安全约束：
//! - `usage.query` **绝不向宿主返回 HTTP 401 或 `relogin_required`**（宿主 `usage_query.rs` 会把 401 交给全局续期链，
//!   失败时拼成红字报错；`relogin_required` 会直接标记 `needsRelogin`）。内部处理刷新重试，仍失败只走：
//!   1) 有 5h 快照且账号未标 `needsRelogin` → 回退快照 `Ok`（`status: unknown` + `note`/`warnings`）；
//!   2) 否则返回宿主标准码 `usage_unavailable`（HTTP 503）→ 宿主按 usage notice（unqueried）+ NoUsageRetry 处理。
//! - 只有实时概览成功才返回 `status: "active"`（会清 `needsRelogin`，语义正确）；已标 `needsRelogin` 时不返回快照 `Ok`。
//! - 只读 `usage.query` 不写 `account.update`（内部调用 `account::refresh_secret` 时会由它自身原子 CAS 更新 OAuth 凭据）。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::{account, time, upstream};

const FIVE_HOUR_CODE: &str = "5_hour";
const FIVE_HOUR_SECONDS: i64 = 5 * 3600;
const CACHE_TTL_MS: i64 = 60_000;
const STALE_CACHE_TTL_MS: i64 = 30_000;
/// 宿主标准码：account_error_semantics.rs 中同时映射 NoUsageRetry 与 usage notice（unqueried）。
const USAGE_UNAVAILABLE_CODE: &str = "usage_unavailable";

fn num(value: &Value) -> Option<f64> {
    let n = value.as_f64().or_else(|| value.as_str().and_then(|raw| raw.trim().parse().ok()))?;
    if n.is_finite() { Some(n) } else { None }
}

fn bucket_code(bucket: &Value) -> &str {
    bucket["quotaCode"].as_str().or_else(|| bucket["quota_code"].as_str()).unwrap_or("")
}

fn bucket_used_percent(bucket: &Value) -> Option<f64> {
    num(&bucket["usagePercent"]).or_else(|| num(&bucket["usage_percent"]))
}

fn bucket_end_time(bucket: &Value) -> Value {
    let v = if !bucket["endTime"].is_null() { &bucket["endTime"] } else { &bucket["end_time"] };
    v.clone()
}

fn five_hour_buckets(buckets: &Value) -> Vec<&Value> {
    buckets.as_array().into_iter().flatten()
        .filter(|bucket| bucket_code(bucket) == FIVE_HOUR_CODE)
        .collect()
}

pub(crate) fn has_five_hour_window(buckets: &Value) -> bool {
    five_hour_buckets(buckets).into_iter().any(|bucket| bucket_used_percent(bucket).is_some())
}

fn usage_unavailable(message: impl Into<String>) -> Error {
    Error::http(503, message.into()).with_code(USAGE_UNAVAILABLE_CODE)
}

fn missing_oauth_hint(legacy_oauth: bool) -> &'static str {
    if legacy_oauth {
        "当前账号由旧版本插件登录，未保存 OAuth accessToken；重新用浏览器登录一次即可查询实时额度与自动续签签名密钥（现有 API Key 仍可正常对话）"
    } else {
        "当前为手动 API Key 账号，实时套餐额度接口未接受 apiKey 凭据（不影响正常对话）"
    }
}

pub(crate) fn shape(secret: &Value, buckets: Option<&Value>, stale_note: Option<&str>) -> Value {
    let mut wallets: Vec<Value> = Vec::new();
    let mut window_cards: Vec<Value> = Vec::new();
    let mut first_reset_ms: Option<i64> = None;

    if let Some(buckets) = buckets {
        for bucket in five_hour_buckets(buckets) {
            // 缺失或非有限 usagePercent 时不编造“剩余 100%”，跳过该未知读数。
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
        subscription["note"] = json!("实时额度概览成功，但暂未返回 5 小时额度桶（该桶通常在窗口产生用量后出现）");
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

/// 单次拉取套餐概览；返回 `Ok(data)` 或 `Err((http_status, 简短原因))`（http_status 为上游 HTTP 状态，本地错误为 0）。
fn fetch_overview_once(bearer_token: &str) -> std::result::Result<Value, (u16, String)> {
    if bearer_token.trim().is_empty() {
        return Err((0, "当前账号没有可用于额度查询的凭据".to_string()));
    }
    let headers = match upstream::with_request_id(upstream::headers(Some(bearer_token))) {
        Ok(h) => h,
        Err(error) => return Err((0, short_reason(&error.message))),
    };
    let response = match http::open_timeout("GET", upstream::CODING_PLAN_OVERVIEW_URL, headers, None, 10_000) {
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

pub fn query() -> Result<Value> {
    let record = sdk::account()?;
    let mut secret = record["secret"].clone();
    let identity = account::text(&record, &["id"]);
    let cache_identity = if identity.is_empty() { account::identity(&secret) } else { identity };
    if cache_identity.is_empty() { return Err(Error::new("InsCode 账号标识缺失")); }
    let cache_key = format!("usage:{cache_identity}");
    let marked_relogin = record["needsRelogin"] == true
        || secret["needsRelogin"] == true
        || record["public"]["needsRelogin"] == true;
    if !marked_relogin {
        if let Ok(cached) = sdk::session_get(&cache_key) {
            if cached.is_object() { return Ok(cached); }
        }
    }

    // 拥有所有权快照，避免内部 OAuth 刷新替换 secret 时产生借用冲突。
    let snapshot_buckets = secret.get("buckets")
        .filter(|v| v.as_array().is_some_and(|list| !list.is_empty())).cloned();
    let snapshot_has_5h = snapshot_buckets.as_ref().is_some_and(has_five_hour_window);
    let oauth = account::oauth_token(&secret);
    let using_oauth = !oauth.is_empty();
    let mut bearer = if using_oauth { oauth } else { account::text(&secret, &["apiKey"]) };
    let mut already_refreshed = false;

    // 官方主动续期策略：OAuth access_token 距过期不足 60 秒时先走 /auth/token/refresh。
    if using_oauth && !marked_relogin && account::oauth_expiring_soon(&secret) {
        if let Ok(new_secret) = account::refresh_secret() {
            already_refreshed = true;
            secret = new_secret;
            bearer = account::oauth_token(&secret);
        }
    }

    let mut first = fetch_overview_once(&bearer);
    // 与官方一致：额度接口 401 时刷新 OAuth 令牌后重试一次（在插件内部完成，不把 401 抛给宿主全局链）。
    if let Err((401, _)) = &first {
        if using_oauth && !marked_relogin && !already_refreshed {
            match account::refresh_secret() {
                Ok(new_secret) => {
                    secret = new_secret;
                    bearer = account::oauth_token(&secret);
                    first = fetch_overview_once(&bearer);
                }
                Err(err) => {
                    // 刷新失败不直接上抛重登或 401：优先回退快照 / usage_unavailable。
                    first = Err((401, format!("额度接口返回 401 且自动续期未完成（{}）", short_reason(&err.message))));
                }
            }
        }
    }

    let miss_reason = match first {
        Ok(data) => {
            let display_secret = merge_plan_display(&secret, &data);
            // 实时概览成功即以接口返回的 buckets 为准（空数组也是真实空读数，由 shape 给出说明而不编造）。
            let chosen = data.get("buckets").filter(|v| v.is_array());
            let result = shape(&display_secret, chosen, None);
            let _ = sdk::session_put(&cache_key, result.clone(), CACHE_TTL_MS);
            return Ok(result);
        }
        Err((_status, reason)) => reason,
    };

    // 非实时成功：与官方“失败保留上次内存值不清空”一致回退快照，但绝不返回 Ok 给已标 needsRelogin 的账号清标记。
    if !marked_relogin && snapshot_has_5h {
        let note = format!("{miss_reason}；以下为上次保存的额度快照（非实时）");
        let result = shape(&secret, snapshot_buckets.as_ref(), Some(&note));
        let _ = sdk::session_put(&cache_key, result.clone(), STALE_CACHE_TTL_MS);
        return Ok(result);
    }

    let miss_reason = if miss_reason.len() > 320 { short_reason(&miss_reason) } else { miss_reason };
    let message = if marked_relogin {
        format!("{miss_reason}；实时额度未确认成功，未改变现有账号状态标记")
    } else if snapshot_has_5h || snapshot_buckets.is_some() {
        format!("{miss_reason}；本地快照暂不可直接展示")
    } else if !using_oauth {
        let legacy_oauth = !account::text(&secret, &["sid"]).is_empty();
        format!("{miss_reason}；{}", missing_oauth_hint(legacy_oauth))
    } else {
        format!("{miss_reason}；暂时还没有可用的 5 小时额度读数（不影响正常对话）")
    };
    Err(usage_unavailable(message))
}

/// `admin.action quota.sources`：静态来源返回空表，动态来源随 `usage.query` 返回。
pub fn quota_sources() -> Value { json!([]) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_hour_usage_maps_to_host_wallet_and_window_fields() {
        let secret = json!({ "plan": "Free Plan", "periodEnd": "2026-12-31 23:59:59" });
        let buckets = json!([
            { "quotaCode": "5_hour", "startTime": "2026-10-28 22:30:05", "endTime": "2026-10-29 03:30:05", "usagePercent": 43.33 },
            { "quotaCode": "1_week", "usagePercent": 80 }
        ]);
        let out = shape(&secret, Some(&buckets), None);
        assert_eq!(out["unit"], "%");
        assert_eq!(out["subscription"]["status"], "active");
        assert_eq!(out["subscription"]["planName"], "Free Plan");
        assert_eq!(out["subscription"]["planExpiresAt"], "2026-12-31 23:59:59");
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1, "周桶必须过滤掉");
        let wallet = &out["wallets"][0];
        assert!((wallet["used"].as_f64().unwrap() - 43.33).abs() < 1e-9);
        assert!((wallet["balance"].as_f64().unwrap() - 56.67).abs() < 1e-9);
        assert!((out["available"].as_f64().unwrap() - 56.67).abs() < 1e-9);
        assert_eq!(wallet["total"], 100);
        assert_eq!(wallet["limit"], 100);
        assert_eq!(out["windows"][0]["remainingPercent"], wallet["remaining"]);
        assert!(out["windows"][0]["resetsAt"].as_i64().unwrap() > 1_700_000_000_000);
        assert_eq!(wallet["resetAt"], "2026-10-29 03:30:05");
        assert_eq!(wallet["exhausted"], false);
        assert_eq!(out["quotaSources"][0]["remainingPercent"], wallet["remaining"]);
    }

    #[test]
    fn snake_case_buckets_and_minute_precision_end_time_supported() {
        let secret = json!({ "goodsName": "unused", "plan": "Token Plan" });
        let buckets = json!([
            { "quota_code": "5_hour", "usage_percent": "12.5", "end_time": "2026-10-29 03:30" },
            { "quota_code": "1_month", "usage_percent": 3 }
        ]);
        assert!(has_five_hour_window(&buckets));
        let out = shape(&secret, Some(&buckets), None);
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1);
        assert!((out["wallets"][0]["remaining"].as_f64().unwrap() - 87.5).abs() < 1e-9);
        assert_eq!(out["wallets"][0]["resetAt"], "2026-10-29 03:30");
        assert!(out["wallets"][0]["resetsAt"].as_i64().unwrap() > 0);
    }

    #[test]
    fn merge_plan_display_prefers_goods_name_and_period_end() {
        let base = json!({ "plan": "old" });
        let data = json!({ "goodsName": "InsCode Free", "planTier": "free", "periodEnd": "2026-12-31 23:59:59" });
        let out = merge_plan_display(&base, &data);
        assert_eq!(out["plan"], "InsCode Free");
        assert_eq!(out["periodEnd"], "2026-12-31 23:59:59");
    }

    #[test]
    fn overused_bucket_clamps_remaining_to_zero_and_missing_usage_is_unknown() {
        let over = json!([{ "quotaCode": "5_hour", "usagePercent": 120 }]);
        let out = shape(&json!({}), Some(&over), None);
        assert_eq!(out["wallets"][0]["used"].as_f64(), Some(120.0));
        assert_eq!(out["wallets"][0]["remaining"].as_f64(), Some(0.0));
        assert_eq!(out["available"].as_f64(), Some(0.0));
        assert_eq!(out["wallets"][0]["exhausted"], true);

        let missing = shape(&json!({}), Some(&json!([{ "quotaCode": "5_hour" }])), None);
        assert_eq!(missing["subscription"]["status"], "unknown");
        assert_eq!(missing["available"], Value::Null);
        assert!(missing["wallets"].as_array().unwrap().is_empty());
        assert_eq!(has_five_hour_window(&json!([{ "quotaCode": "5_hour" }])), false);
        assert_eq!(has_five_hour_window(&json!([{ "quotaCode": "1_week", "usagePercent": 20 }])), false);
    }

    #[test]
    fn stale_snapshot_keeps_numbers_but_marks_unknown_and_warnings() {
        let snapshot = json!([{ "quotaCode": "5_hour", "usagePercent": 10 }]);
        let out = shape(&json!({}), Some(&snapshot), Some("额度接口暂时失败，非实时快照"));
        assert_eq!(out["subscription"]["status"], "unknown");
        assert_eq!(out["subscription"]["note"], "额度接口暂时失败，非实时快照");
        assert_eq!(out["warnings"][0], "额度接口暂时失败，非实时快照");
        assert_eq!(out["available"].as_f64(), Some(90.0));
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1);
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
        assert_eq!(err.status, Some(503), "必须是 503 而非 401/403，避免宿主走 401 红错链或清除 needsRelogin");
        assert_eq!(err.credential_scope, None);
        assert_eq!(err.account_semantic, None);
    }
}
