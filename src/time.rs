//! 上游时间字段解析（纯函数，便于原生单元测试）。
//!
//! 已观察到的形态：
//! - 数字毫秒时间戳（如 `tokenExpiresAt`）；
//! - 秒级时间戳（如本机快照 `expire_at`）；
//! - 字符串形式数字时间戳；
//! - RFC 3339（带时区）；
//! - 无时区字符串 `"YYYY-MM-DD HH:MM:SS"`（taotoken 的 `endTime` / `signKey.expireAt`，按北京时间 UTC+8 解释）。

use agent2api_wasm_sdk::Value;
use chrono::{DateTime, FixedOffset, NaiveDateTime};

/// 2100-01-01T00:00:00Z：任何真实额度重置/过期时间都小于它，且确保宿主 chrono 能解析、低于 2^53-1。
pub const MAX_REASONABLE_MS: i64 = 4_102_444_800_000;

pub fn parse_time_ms(value: &Value) -> Option<i64> {
    let raw_ms = if let Some(n) = value.as_i64() {
        from_numeric_ms(n)
    } else if let Some(n) = value.as_u64() {
        i64::try_from(n).ok().and_then(from_numeric_ms)
    } else if let Some(n) = value.as_f64().filter(|n| n.is_finite()) {
        if n > 0.0 && n <= MAX_REASONABLE_MS as f64 { from_numeric_ms(n as i64) } else { None }
    } else if let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = text.parse::<i64>() {
            from_numeric_ms(n)
        } else {
            from_text_ms(text)
        }
    } else {
        None
    };
    raw_ms.filter(|ms| *ms > 0 && *ms <= MAX_REASONABLE_MS)
}

fn from_numeric_ms(n: i64) -> Option<i64> {
    if n <= 0 { return None; }
    // 1e11 秒约合公元 5138 年；小于它按秒级 epoch 处理，否则按毫秒。
    let ms = if n < 100_000_000_000 { n.checked_mul(1000)? } else { n };
    Some(ms)
}

fn from_text_ms(text: &str) -> Option<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.timestamp_millis());
    }
    let offset = FixedOffset::east_opt(8 * 3600)?;
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, fmt) {
            if let Some(dt) = naive.and_local_timezone(offset).single() {
                return Some(dt.timestamp_millis());
            }
        }
    }
    None
}

/// 解析并过滤出可安全交给宿主的未来重置时间戳（毫秒）。
pub fn reset_at_ms(body: &Value, now_ms: i64) -> Option<i64> {
    for value in [
        &body["reset_at"], &body["resetAt"],
        &body["error"]["reset_at"], &body["error"]["resetAt"],
        &body["detail"]["reset_at"], &body["detail"]["resetAt"],
    ] {
        if let Some(ms) = parse_time_ms(value) {
            if ms <= MAX_REASONABLE_MS && (now_ms <= 0 || ms > now_ms) {
                return Some(ms);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent2api_wasm_sdk::json;

    #[test]
    fn handles_seconds_millis_and_numeric_strings() {
        assert_eq!(parse_time_ms(&json!(1_710_000_000)), Some(1_710_000_000_000));
        assert_eq!(parse_time_ms(&json!("1710000000")), Some(1_710_000_000_000));
        assert_eq!(parse_time_ms(&json!(1_794_119_766_000_i64)), Some(1_794_119_766_000));
        assert_eq!(parse_time_ms(&json!(0)), None);
        assert_eq!(parse_time_ms(&json!(-5)), None);
        assert_eq!(parse_time_ms(&json!(99_999_999_999_999_999_i64)), None);
    }

    #[test]
    fn parses_beijing_naive_and_rfc3339_consistently() {
        let naive = parse_time_ms(&json!("2026-10-29 03:30:05")).unwrap();
        let rfc = parse_time_ms(&json!("2026-10-28T19:30:05Z")).unwrap();
        let offset_rfc = parse_time_ms(&json!("2026-10-29T03:30:05+08:00")).unwrap();
        assert_eq!(naive, rfc);
        assert_eq!(naive, offset_rfc);
        assert_eq!(parse_time_ms(&json!("2026-11-28 00:11:56")).is_some(), true);
        assert_eq!(parse_time_ms(&json!("2026-10-29 03:30")), Some(parse_time_ms(&json!("2026-10-29 03:30:00")).unwrap()));
        assert_eq!(parse_time_ms(&json!("2026-10-29T03:30")), Some(parse_time_ms(&json!("2026-10-29 03:30:00")).unwrap()));
        assert_eq!(parse_time_ms(&json!("not a time")), None);
    }

    #[test]
    fn reset_at_filters_past_and_overflow_values() {
        let now = 1_800_000_000_000;
        let good = now + 60_000;
        assert_eq!(reset_at_ms(&json!({ "reset_at": good }), now), Some(good));
        assert_eq!(reset_at_ms(&json!({ "reset_at": now - 1000 }), now), None);
        assert_eq!(reset_at_ms(&json!({ "reset_at": (1_i64 << 53) + 100 }), now), None);
        assert_eq!(reset_at_ms(&json!({ "error": { "resetAt": good } }), now), Some(good));
    }
}
