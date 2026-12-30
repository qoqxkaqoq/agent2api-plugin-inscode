//! 免费额度查询：`codingPlan.buckets` → 5 小时滚动窗口。
//!
//! 只上报 `quotaCode == "5_hour"` 的桶（与源一致，`1_week` / `1_month` 不进入主展示）。
//! `usagePercent` 是已用百分比（可超过 100），`remaining` / `balance` 截断在 0..=100。
//!
//! 重要上游事实（与源 `magpie-inscode/index.mjs` 的 `refreshBind` 策略一致）：
//! session-complete 是 OAuth 授权会话认领端点，登录完成后该会话在服务端仍可能回到 `WAITING`。
//! 账户持有的 `apiKey` / `signKey` 长期有效，OAuth 会话 `WAITING` **不代表 API Key 失效**。
//! 因此：
//! - 回读确认 `status == "SUCCESS"`：返回实时（或合并快照）数据 `Ok` 并缓存 60 秒；
//! - 回读非 SUCCESS 或失败，但本地有 5 小时桶快照且账号未被标记 `needsRelogin`：回退返回快照 `Ok`
//!   （`status: "unknown"` + `note`/`warnings` 明示非实时，缓存 30 秒），与源插件一致；
//! - 没有可用快照、账号已标 `needsRelogin`（返回 `Ok` 会被宿主清除重登标记）或无 `sid`：
//!   返回宿主内置标准码 `usage_unavailable`（HTTP 503）。宿主将其识别为 usage notice（`unqueried`
//!   而非 `failed`），内置 `NoUsageRetry` 语义禁止 1s/2s/4s 重试，非 403 状态也不会清除 `needsRelogin`。
//! 本函数只读，不写 `account.update`（不抢 `token.refresh` 的 CAS 与 `credential_stamp`）。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{account, login, time};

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

fn five_hour_buckets(buckets: &Value) -> Vec<&Value> {
    buckets.as_array().into_iter().flatten()
        .filter(|bucket| bucket["quotaCode"].as_str().unwrap_or("") == FIVE_HOUR_CODE)
        .collect()
}

pub(crate) fn has_five_hour_window(buckets: &Value) -> bool {
    five_hour_buckets(buckets).into_iter().any(|bucket| num(&bucket["usagePercent"]).is_some())
}

fn usage_unavailable(message: impl Into<String>) -> Error {
    Error::http(503, message.into()).with_code(USAGE_UNAVAILABLE_CODE)
}

pub(crate) fn shape(secret: &Value, buckets: Option<&Value>, stale_note: Option<&str>) -> Value {
    let mut wallets: Vec<Value> = Vec::new();
    let mut window_cards: Vec<Value> = Vec::new();
    let mut first_reset_ms: Option<i64> = None;

    if let Some(buckets) = buckets {
        for bucket in five_hour_buckets(buckets) {
            // 缺失或非有限 usagePercent 时不编造“剩余 100%”，跳过该未知读数。
            let Some(raw_used) = num(&bucket["usagePercent"]) else { continue };
            let used = raw_used.max(0.0);
            let remaining = (100.0 - used).clamp(0.0, 100.0);
            let reset_ms = time::parse_time_ms(&bucket["endTime"]);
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
            if let Some(text) = bucket["endTime"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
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
        subscription["note"] = json!("回读成功但暂未返回 5 小时额度桶（该桶通常在窗口产生用量后出现）");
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
    errors_truncate(error_message, 160)
}

fn errors_truncate(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max { return trimmed.to_string(); }
    trimmed.chars().take(max).collect()
}

pub fn query() -> Result<Value> {
    let record = sdk::account()?;
    let secret = &record["secret"];
    let identity = account::text(&record, &["id"]);
    let cache_identity = if identity.is_empty() { account::identity(secret) } else { identity };
    if cache_identity.is_empty() { return Err(Error::new("InsCode 账号标识缺失")); }
    let cache_key = format!("usage:{cache_identity}");
    let marked_relogin = record["needsRelogin"] == true
        || record["secret"]["needsRelogin"] == true
        || record["public"]["needsRelogin"] == true;
    if !marked_relogin {
        if let Ok(cached) = sdk::session_get(&cache_key) {
            if cached.is_object() { return Ok(cached); }
        }
    }

    let snapshot_buckets = secret.get("buckets").filter(|v| v.as_array().is_some_and(|list| !list.is_empty()));
    let snapshot_has_5h = snapshot_buckets.is_some_and(has_five_hour_window);
    let device_id = account::text(secret, &["deviceId"]);
    let sid = account::text(secret, &["sid"]);

    // 有 sid 时尽力做一次会话回读（与源 refreshBind 一致）；无 sid 直接走快照/提示路径。
    let mut miss_reason = if sid.is_empty() {
        "当前账号没有 OAuth 会话 sid（如手动 API Key 登录）".to_string()
    } else {
        match login::fetch_session_once_timeout(&sid, &device_id, 10_000) {
            Ok(payload) => {
                let data = if payload["data"].is_object() { &payload["data"] } else { &payload };
                let status = account::text(data, &["status"]).to_ascii_uppercase();
                if status == "SUCCESS" {
                    let coding_plan = &data["codingPlan"];
                    let fresh_buckets = coding_plan["buckets"].as_array().filter(|list| !list.is_empty());
                    // 与源 index.mjs 一致：fresh buckets 非空才替换旧 buckets；内存合并仅用于展示，不写 account.update。
                    let display_secret = account::bundle_with_session(
                        &payload, Some(secret), false, &sid, &device_id,
                    ).unwrap_or_else(|_| secret.clone());
                    let chosen = fresh_buckets.map(|_| &coding_plan["buckets"]).or(snapshot_buckets);
                    let result = shape(&display_secret, chosen, None);
                    let _ = sdk::session_put(&cache_key, result.clone(), CACHE_TTL_MS);
                    return Ok(result);
                }
                if status == "WAITING" {
                    "上游会话回读当前返回 WAITING（OAuth 会话未处于成功态，不代表 API Key 失效）".to_string()
                } else if status.is_empty() {
                    "上游会话回读未返回状态字段".to_string()
                } else {
                    format!("上游会话回读当前状态为 {status}（会话状态不代表 API Key 失效）")
                }
            }
            Err(error) => format!("会话回读未完成（{}）", short_reason(&error.message)),
        }
    };

    // 非实时成功回读：与源 refreshBind 一致回退快照，但绝不返回会让已标 needsRelogin 的账号被宿主清除标记的 Ok。
    if !marked_relogin && snapshot_has_5h {
        let note = format!("{miss_reason}；以下为上次保存的额度快照（非实时）");
        let result = shape(secret, snapshot_buckets, Some(&note));
        let _ = sdk::session_put(&cache_key, result.clone(), STALE_CACHE_TTL_MS);
        return Ok(result);
    }

    if miss_reason.len() > 400 { miss_reason = short_reason(&miss_reason); }
    let message = if marked_relogin {
        format!("{miss_reason}；实时回读未确认会话成功，未清除现有账号状态标记")
    } else if sid.is_empty() {
        "手动 API Key 账号没有 OAuth 会话 sid，暂不支持实时 5 小时额度查询（不影响正常对话）".to_string()
    } else {
        format!("{miss_reason}；暂时还没有可用的 5 小时额度读数（该桶通常在窗口产生用量后出现，不影响正常对话）")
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
        let out = shape(&json!({}), Some(&snapshot), Some("会话回读返回 WAITING，非实时快照"));
        assert_eq!(out["subscription"]["status"], "unknown");
        assert_eq!(out["subscription"]["note"], "会话回读返回 WAITING，非实时快照");
        assert_eq!(out["warnings"][0], "会话回读返回 WAITING，非实时快照");
        assert_eq!(out["available"].as_f64(), Some(90.0));
        assert_eq!(out["wallets"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn usage_unavailable_uses_builtin_host_notice_code_and_503() {
        let err = usage_unavailable("暂无可读额度");
        assert_eq!(err.code.as_deref(), Some("usage_unavailable"));
        assert_eq!(err.status, Some(503), "必须是 503 而非 403，避免宿主误判清除 needsRelogin");
        assert_eq!(err.credential_scope, None);
    }
}
