//! Taotoken `X-Tt` 客户端签名（对话 POST 请求）。
//!
//! 与官方 InsCode v2.4.5 签名器（`0x1407f8a5b`）逐指令对齐：
//! - HMAC 密钥：`signKey` trim 后 base64 解码（我们宽松兼容空白/url-safe/无 padding，为官方输入超集）；
//! - 规范串：`POST\n{canonical_path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha256_hex}`（无尾换行）；
//! - 官方签名闭包 canonical_path 硬编码为 `/coding/v1/chat/completions`（`0x14103260c` / `0x140631c1e`），
//!   因此调用方必须显式传入该常量，而不是任意 URL 的 `.path()`；
//! - `ts` 为 Unix 毫秒十进制字符串，`nonce` 为 16 字节随机数的 24 字符标准 base64（带 padding）；
//! - `body_sha256` 与 `X-Tt-Sign` 均为小写 hex。
//!
//! 签名器输出 6 个头：`X-Tt-KeyId`、`X-Tt-Ts`、`X-Tt-Nonce`、`X-Tt-Sign`、`X-Tt-Sign-Version: v1`、
//! `X-Tt-Device-Id`；外层 wrapper（`0x1407f1eff`）在签名后**再追加第 7 个头** `x-inscode-tt-request-id`（UUID v4）。
//! GET `/models` 等查询接口不签名，纯 Bearer。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::{engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD}, Engine};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::{account, upstream};

pub const SIGN_VERSION: &str = "v1";

type HmacSha256 = Hmac<Sha256>;

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn canonical(canonical_path: &str, ts_ms: &str, nonce_b64: &str, key_id: &str, body_sha_hex: &str) -> String {
    format!("POST\n{canonical_path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha_hex}")
}

fn sign_hex(key: &[u8], canonical: &str) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| Error::new("InsCode 请求签名初始化失败"))?;
    mac.update(canonical.as_bytes());
    Ok(hex(&mac.finalize().into_bytes()))
}

/// 兼容宽松 base64 输入：去全部空白、兼容标准/url-safe、补齐或省略 padding（官方合法密钥的输入超集）。
fn decode_sign_key(raw: &str) -> Option<Vec<u8>> {
    let cleaned: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    if cleaned.is_empty() { return None; }
    for engine in [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(cleaned.as_bytes()) {
            if !bytes.is_empty() { return Some(bytes); }
        }
    }
    None
}

/// 为一次上游 POST 生成 6 个 `X-Tt-*` 头以及 wrapper 追加的 `x-inscode-tt-request-id`。
///
/// `canonical_path` 显式传入官方签名的规范路径（对话固定 `upstream::CHAT_CANONICAL_PATH`）。
/// 缺少 keyId/signKey 或密钥无法解码时本地提前返回明确错误，避免把请求打成无效签名风暴。
pub fn headers(canonical_path: &str, body: &[u8], mut headers: Value) -> Result<Value> {
    if !canonical_path.starts_with('/') || canonical_path.len() > 512 {
        return Err(Error::http(400, "InsCode 签名规范路径无效").with_code("inscode_sign_path_invalid"));
    }
    let record = sdk::account()?;
    let secret = &record["secret"];
    let key_id = account::text(secret, &["keyId", "key_id"]);
    let sign_key_b64 = account::text(secret, &["signKey", "sign_key"]);
    let device_id = account::text(secret, &["deviceId", "device_id"]);
    if key_id.is_empty() || sign_key_b64.is_empty() {
        return Err(Error::http(401, "InsCode 账号缺少签名密钥（keyId/signKey），对话请求会被网关拒绝；请重新用浏览器登录以获取签名密钥，或在账号中补填签名密钥")
            .with_code("inscode_sign_key_missing"));
    }
    let Some(key) = decode_sign_key(&sign_key_b64) else {
        return Err(Error::http(401, "InsCode 签名密钥（signKey）不是有效的 base64，请重新登录或检查粘贴格式")
            .with_code("inscode_sign_key_invalid"));
    };
    let ts_ms = sdk::now();
    if ts_ms <= 0 { return Err(Error::new("InsCode 未取得有效签名时间")); }
    let random = sdk::host("random.bytes", json!({ "length": 16 }))?;
    let nonce = STANDARD.decode(random.as_str().unwrap_or(""))
        .map_err(|_| Error::new("InsCode 签名随机数无效"))?;
    if nonce.len() != 16 { return Err(Error::new("InsCode 签名随机数长度无效")); }
    let nonce_b64 = STANDARD.encode(&nonce);
    let body_sha = hex(&Sha256::digest(body));
    let canonical = canonical(canonical_path, &ts_ms.to_string(), &nonce_b64, &key_id, &body_sha);
    let signature = sign_hex(&key, &canonical)?;
    let fields = headers.as_object_mut().ok_or_else(|| Error::new("InsCode 请求头无效"))?;
    fields.retain(|name, _| {
        let lower = name.to_ascii_lowercase();
        !lower.starts_with("x-tt-") && lower != "x-inscode-tt-request-id"
    });
    fields.insert("x-tt-keyid".into(), json!(key_id));
    fields.insert("x-tt-ts".into(), json!(ts_ms.to_string()));
    fields.insert("x-tt-nonce".into(), json!(nonce_b64));
    fields.insert("x-tt-sign".into(), json!(signature));
    fields.insert("x-tt-sign-version".into(), json!(SIGN_VERSION));
    fields.insert("x-tt-device-id".into(), json!(device_id));
    // 官方 wrapper 在签名之后追加 x-inscode-tt-request-id，不进入 canonical。
    fields.insert("x-inscode-tt-request-id".into(), json!(upstream::uuid_v4()?));
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="; // 32 字节 0x00..0x1f
    const KEY_ID: &str = "0123456789abcdef0123456789abcdef";
    const TS: &str = "1700000000000";
    const NONCE: &str = "AAAAAAAAAAAAAAAAAAAAAA=="; // 16 个 0 字节的 base64
    const PATH: &str = crate::upstream::CHAT_CANONICAL_PATH;

    fn sign_for(body: &[u8]) -> String {
        let key = STANDARD.decode(KEY_B64).unwrap();
        let body_sha = hex(&Sha256::digest(body));
        sign_hex(&key, &canonical(PATH, TS, NONCE, KEY_ID, &body_sha)).unwrap()
    }

    #[test]
    fn matches_independent_vector_with_body() {
        assert_eq!(sign_for(b"{\"hello\":\"world\"}"),
            "1cfd1ac7c8ee2d54dae9567eaa3d2c4da494f3abda286742f2b83d49308f5539");
    }

    #[test]
    fn matches_independent_vector_empty_body() {
        assert_eq!(hex(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sign_for(b""), "ccccb5baeb00eaab2fb6d385c203fa062e6075826923a82ecc53226af577d92d");
    }

    #[test]
    fn matches_independent_vector_chat_body() {
        let body = "{\"model\":\"deepseek-v4-flash\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"你好\"}]}".as_bytes();
        assert_eq!(sign_for(body), "63ea88e62c10ba80866b48fe2cd71ec9aaa5d0aba0b3ccfc6a5a6a2d6b0f0aa0");
    }

    #[test]
    fn canonical_shape_matches_official_client() {
        assert_eq!(canonical(PATH, TS, NONCE, KEY_ID, "abc"),
            format!("POST\n{PATH}\n{TS}\n{NONCE}\n{KEY_ID}\nabc"));
        assert_eq!(canonical(PATH, TS, NONCE, KEY_ID, "abc").matches('\n').count(), 5);
    }

    #[test]
    fn uuid_like_inputs_do_not_panic() {
        let key = STANDARD.decode(KEY_B64).unwrap();
        assert_eq!(key.len(), 32);
        let out = sign_hex(&key, "x").unwrap();
        assert_eq!(out.len(), 64);
    }

    #[test]
    fn sign_key_decoder_accepts_whitespace_url_safe_and_missing_padding() {
        let raw_bytes = [0xfb, 0xff, 0xbf, 0xee, 0x00, 0xff, 0x10, 0x20];
        let standard = STANDARD.encode(raw_bytes);
        assert!(standard.contains('+') || standard.contains('/'));
        let url_safe_no_pad = URL_SAFE_NO_PAD.encode(raw_bytes);
        assert_eq!(decode_sign_key(&standard), Some(raw_bytes.to_vec()));
        assert_eq!(decode_sign_key(&url_safe_no_pad), Some(raw_bytes.to_vec()));
        let wrapped = format!("  {}\n{}\t", &standard[..8], &standard[8..]);
        assert_eq!(decode_sign_key(&wrapped), Some(raw_bytes.to_vec()));
        assert_eq!(decode_sign_key("   \n"), None);
        assert_eq!(decode_sign_key("!!!not-base64@@@"), None);
    }
}
