//! Taotoken `X-Tt` 客户端签名（对话等 POST 请求）。
//!
//! 网关对只带 Bearer 的 POST 回 `401 invalid_client_signature`：
//!
//! - HMAC 密钥：账号 `signKey` **base64 解码**后的原始字节（兼容空白、url-safe 与无 padding）；
//! - 规范串：`POST\n{path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha256_hex}`；
//! - `X-Tt-Sign` = HMAC-SHA256 小写十六进制。
//!
//! 签名头发送 `x-tt-keyid`、`x-tt-ts`、`x-tt-nonce`、`x-tt-sign`、`x-tt-sign-version`（`v1`）
//! 以及非空时的 `x-tt-device-id`；GET 端点（如 `/api/v1/models`）纯 Bearer 不签名。
//! 算法与 magpie-inscode `sign.mjs`（对应 InsCode 客户端 `signer.rs` / `inscode2api/signer.py`）一致。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::{engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD}, Engine};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::account;

pub const SIGN_VERSION: &str = "v1";

type HmacSha256 = Hmac<Sha256>;

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn canonical(path: &str, ts_ms: &str, nonce_b64: &str, key_id: &str, body_sha_hex: &str) -> String {
    format!("POST\n{path}\n{ts_ms}\n{nonce_b64}\n{key_id}\n{body_sha_hex}")
}

fn sign_hex(key: &[u8], canonical: &str) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| Error::new("InsCode 请求签名初始化失败"))?;
    mac.update(canonical.as_bytes());
    Ok(hex(&mac.finalize().into_bytes()))
}

/// 与源 `Buffer.from(..., 'base64')` 的宽松输入习惯对齐：去全部空白、兼容标准/url-safe、补齐或省略 padding。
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

/// 为一次上游 POST 生成 `X-Tt-*` 签名头。
///
/// 缺少 keyId/signKey 或密钥无法解码时本地提前返回明确错误（源插件会发裸 Bearer，但 taotoken 网关
/// 对未签名 POST 必回 `401 invalid_client_signature`，本地 fail-fast 能直接告诉用户要补什么）。
pub fn headers(url: &str, body: &[u8], mut headers: Value) -> Result<Value> {
    let parsed = url::Url::parse(url).map_err(|_| Error::http(400, "InsCode 网关地址无效"))?;
    if parsed.scheme() != "https" { return Err(Error::http(400, "InsCode 网关地址必须是 https")); }
    let path = parsed.path().to_string();
    let record = sdk::account()?;
    let secret = &record["secret"];
    let key_id = account::text(secret, &["keyId"]);
    let sign_key_b64 = account::text(secret, &["signKey"]);
    let device_id = account::text(secret, &["deviceId"]);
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
    let canonical = canonical(&path, &ts_ms.to_string(), &nonce_b64, &key_id, &body_sha);
    let signature = sign_hex(&key, &canonical)?;
    let fields = headers.as_object_mut().ok_or_else(|| Error::new("InsCode 请求头无效"))?;
    fields.retain(|name, _| !name.to_ascii_lowercase().starts_with("x-tt-"));
    fields.insert("x-tt-keyid".into(), json!(key_id));
    fields.insert("x-tt-ts".into(), json!(ts_ms.to_string()));
    fields.insert("x-tt-nonce".into(), json!(nonce_b64));
    fields.insert("x-tt-sign".into(), json!(signature));
    fields.insert("x-tt-sign-version".into(), json!(SIGN_VERSION));
    if !device_id.is_empty() { fields.insert("x-tt-device-id".into(), json!(device_id)); }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="; // 32 字节 0x00..0x1f
    const KEY_ID: &str = "0123456789abcdef0123456789abcdef";
    const TS: &str = "1700000000000";
    const NONCE: &str = "AAAAAAAAAAAAAAAAAAAAAA=="; // 16 个 0 字节的 base64
    const PATH: &str = "/api/v1/chat/completions";

    fn sign_for(body: &[u8]) -> String {
        let key = STANDARD.decode(KEY_B64).unwrap();
        let body_sha = hex(&Sha256::digest(body));
        sign_hex(&key, &canonical(PATH, TS, NONCE, KEY_ID, &body_sha)).unwrap()
    }

    #[test]
    fn matches_independent_vector_with_body() {
        assert_eq!(sign_for(b"{\"hello\":\"world\"}"),
            "9767d716cee17edef4ff22f92dc33d29324c2ff3286b795eea5391dd8b4e2d54");
    }

    #[test]
    fn matches_independent_vector_empty_body() {
        assert_eq!(hex(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sign_for(b""),
            "0eb5ca8f7cf618f0be4b670bf02e80ba69416d32e09f8a7ce8b47dee7a025199");
    }

    #[test]
    fn matches_independent_vector_chat_body() {
        let body = "{\"model\":\"deepseek-v4-flash\",\"stream\":true,\"messages\":[{\"role\":\"user\",\"content\":\"你好\"}]}".as_bytes();
        assert_eq!(sign_for(body),
            "f07c6fabaf977c81364b3acfced0a3f96c395e740db6502384af3b60f747fa9b");
    }

    #[test]
    fn canonical_shape_matches_official_client() {
        assert_eq!(canonical(PATH, TS, NONCE, KEY_ID, "abc"),
            format!("POST\n{PATH}\n{TS}\n{NONCE}\n{KEY_ID}\nabc"));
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
