//! 中国移动云盘(139)扫码登录。
//!
//! 移植自 rust-em-cf 的 `src/drive139.ts`（qrStart / qrPoll），该实现已实测。
//! 流程：
//! 1. qrStart：生成本地 session（sid/vid），返回二维码 URL 给前端渲染。
//! 2. qrPoll：带签名请求 /user/thirdlogin，响应用 AES-256-CBC 加密（IV+密文），
//!    解密后从 data 里提取账号与令牌；data 可能是明文 JSON 或 AES-128-ECB 加密的 hex。
//! 3. 成功时构造 base64(pc:手机号:token) 作为 Authorization 凭据。

use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use anyhow::{bail, Context, Result};
use base64::Engine;
use md5::compute as md5_compute;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::Client;
use serde_json::Value;
use sha1::{Digest as Sha1Digest, Sha1};
use tracing::{debug, warn};

use crate::mobile_cloud::{go_escape, md5_hex, random_str};

const QR_THIRD_LOGIN: &str = "https://user-njs.yun.139.com/user/thirdlogin";
const QR_PAGE_PREFIX: &str = "https://yun.139.com/w/#/qrcLogin";
const QR_CLIENT_TYPE: i64 = 670;
const QR_CPID: i64 = 292;
const QR_PIN_TYPE: i64 = 21;
const QR_APP_VERSION: &str = "mCloud_4.3.0_536";
const QR_WEB_VERSION: &str = "7.17.9";
const QR_TRANSPORT_KEY: &[u8] = b"UqEZkrjCKfa02pP6jntzFmkzOz86zHUC"; // AES-256-CBC
const QR_DATA_KEY: &[u8] = b"qPqDw263XgFgL3u8"; // AES-128-ECB
const QR_TIMEOUT_SECS: u64 = 300;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120.0.0.0 Safari/537.36";

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes128EcbDec = aes::cipher::EcbDec<aes::Aes128>;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct QrSession {
    ts: u64,
    sid: String,
    vid: String,
}

fn b64url_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn b64url_decode(s: &str) -> Result<Vec<u8>> {
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s)?)
}

fn qr_random(n: usize) -> String {
    const CH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut x = seed as u64 ^ (std::process::id() as u64).wrapping_mul(0x9E3779B97F4A7C15);
    let mut s = String::with_capacity(n);
    for _ in 0..n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.push(CH[(x as usize) % CH.len()] as char);
    }
    s
}

fn sha1_hex(s: &str) -> String {
    let mut h = Sha1::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize()).to_uppercase()
}

/// 发起扫码，返回 (token, qr_url, expires_in)。
pub fn qr_start() -> Result<serde_json::Value> {
    let sid = qr_random(16);
    let vid = qr_random(32);
    let qr_url = format!("{}?sID={}&dID={}&cType=9", QR_PAGE_PREFIX, sid, vid);
    let sess = QrSession {
        ts: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        sid,
        vid,
    };
    let json = serde_json::to_vec(&sess)?;
    let token = b64url_encode(&json);
    Ok(serde_json::json!({
        "token": token,
        "qr_url": qr_url,
        "expires_in": QR_TIMEOUT_SECS,
    }))
}

fn parse_session(token: &str) -> Result<QrSession> {
    let bytes = b64url_decode(token)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// 计算 mcloud-sign（qrPoll 用 plain body 签名）。
fn qr_sign(plain: &str, ts: &str, rand: &str) -> String {
    let enc = go_escape(plain);
    let mut chars: Vec<char> = enc.chars().collect();
    chars.sort_unstable();
    let sorted: String = chars.into_iter().collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(sorted.as_bytes());
    let hash = md5_hex(&format!("{}{}", md5_hex(&b64), md5_hex(&format!("{}:{}", ts, rand))));
    hash.to_uppercase()
}

fn pkcs7_unpad(mut data: Vec<u8>) -> Vec<u8> {
    if let Some(&n) = data.last() {
        let n = n as usize;
        if n > 0 && n <= 16 && n <= data.len() {
            let len = data.len() - n;
            data.truncate(len);
        }
    }
    data
}

/// AES-256-CBC 解密传输层：前 16 字节 IV + 密文。
fn decrypt_transport(text: &str) -> Option<String> {
    let s = text.trim().trim_matches('"');
    let raw = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
    if raw.len() < 16 || raw.len() % 16 != 0 {
        return None;
    }
    let (iv, ct) = raw.split_at(16);
    let cipher = Aes256CbcDec::new_from_slices(QR_TRANSPORT_KEY, iv).ok()?;
    let buf = ct.to_vec();
    let plain = cipher.decrypt_padded_vec_mut::<Pkcs7>(&buf).ok()?;
    String::from_utf8(plain).ok()
}

/// AES-128-ECB 解密 data（hex 编码）。用 CBC(iv=0) 解密后按块异或还原 ECB，对齐 drive139.ts。
fn decrypt_data_ecb(hex_str: &str) -> Option<String> {
    let clean = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let bytes = (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    if bytes.is_empty() || bytes.len() % 16 != 0 {
        return None;
    }
    let cipher = Aes128EcbDec::new_from_slices(QR_DATA_KEY).ok()?;
    let plain = cipher.decrypt_padded_vec_mut::<Pkcs7>(&bytes).ok()?;
    String::from_utf8(plain).ok()
}

fn scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// 深度递归查找字段名（支持嵌套 map/array）。
fn find_deep<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let want: Vec<String> = keys.iter().map(|k| k.to_lowercase()).collect();
    match obj {
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_deep(v, keys) {
                    return Some(found);
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if want.contains(&k.to_lowercase()) && !scalar_to_string(v).is_empty() {
                    return Some(v);
                }
            }
            for v in map.values() {
                if let Some(found) = find_deep(v, keys) {
                    return Some(found);
                }
            }
        }
        _ => {}
    }
    None
}

fn parse_qr_data(raw: &Value) -> Value {
    if raw.is_object() {
        return raw.clone();
    }
    let s = scalar_to_string(raw);
    if s.is_empty() {
        return Value::Null;
    }
    if s.starts_with('{') {
        if let Ok(v) = serde_json::from_str(&s) {
            return v;
        }
    }
    if let Some(decrypted) = decrypt_data_ecb(&s) {
        if let Ok(v) = serde_json::from_str(&decrypted) {
            return v;
        }
    }
    Value::Null
}

/// 轮询扫码状态：waiting / success（带 authorization）/ expired / failed。
pub async fn qr_poll(token: &str) -> Result<serde_json::Value> {
    let sess = match parse_session(token) {
        Ok(s) => s,
        Err(_) => {
            return Ok(serde_json::json!({ "status": "failed", "message": "会话无效" }));
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if sess.sid.is_empty() || now.saturating_sub(sess.ts) > QR_TIMEOUT_SECS {
        return Ok(serde_json::json!({ "status": "expired", "message": "二维码已过期" }));
    }

    let body = serde_json::json!({
        "msisdn": "",
        "random": "",
        "dycpwd": sess.sid,
        "cpid": QR_CPID,
        "clienttype": QR_CLIENT_TYPE,
        "version": QR_APP_VERSION,
        "pintype": QR_PIN_TYPE,
        "secinfo": sha1_hex(&format!("fetion.com.cn:{}", sess.sid)),
        "loginMode": "0",
        "extInfo": {},
    });
    let plain = serde_json::to_string(&body)?;

    // 传输层加密：IV(16) + AES-256-CBC(body)
    let iv: [u8; 16] = {
        let mut arr = [0u8; 16];
        let bytes = random_str(16);
        arr.copy_from_slice(bytes.as_bytes());
        arr
    };
    let cipher = Aes256CbcEnc::new_from_slices(QR_TRANSPORT_KEY, &iv)?;
    let mut buf = plain.as_bytes().to_vec();
    // PKCS#7 padding
    let pad = 16 - (buf.len() % 16);
    buf.extend(std::iter::repeat(pad as u8).take(pad));
    let encrypted = cipher.encrypt_padded_vec_mut::<Pkcs7>(&buf)?;
    let mut payload = iv.to_vec();
    payload.extend_from_slice(&encrypted);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&payload);

    // 签名
    let beijing = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    let ts = beijing.format("%Y-%m-%d %H:%M:%S").to_string();
    let rand = random_str(16);
    let sign = qr_sign(&plain, &ts, &rand);

    let device = format!(
        "||9|{}|chrome|120.0.0.0|{}||windows 10||zh-CN|||",
        QR_WEB_VERSION, sess.vid
    );
    let mut headers = HeaderMap::new();
    let insert = |h: &mut HeaderMap, k: &'static str, v: String| {
        if let Ok(val) = HeaderValue::from_str(&v) {
            h.insert(k, val);
        }
    };
    insert(&mut headers, "Accept", "application/json, text/plain, */*".into());
    insert(&mut headers, "CMS_DEVICE", "default".into());
    insert(&mut headers, "Content-Type", "application/json;charset=UTF-8".into());
    insert(&mut headers, "Inner-Hcy-Router-Https", "1".into());
    insert(&mut headers, "Caller", "web".into());
    insert(&mut headers, "mcloud-channel", "1000101".into());
    insert(&mut headers, "mcloud-client", "10701".into());
    insert(&mut headers, "mcloud-route", "001".into());
    insert(&mut headers, "mcloud-sign", format!("{},{},{}", ts, rand, sign));
    insert(&mut headers, "mcloud-version", QR_WEB_VERSION.into());
    insert(&mut headers, "Origin", "https://yun.139.com".into());
    insert(&mut headers, "Referer", "https://yun.139.com/w/".into());
    insert(&mut headers, "User-Agent", UA.into());
    insert(&mut headers, "x-DeviceInfo", device.clone());
    insert(&mut headers, "x-yun-client-info", format!("{}dW5kZWZpbmVk||", device));
    insert(&mut headers, "hcy-cool-flag", "1".into());

    let client = Client::builder().timeout(std::time::Duration::from_secs(20)).build()?;
    let resp = client
        .post(QR_THIRD_LOGIN)
        .headers(headers)
        .body(serde_json::to_string(&b64)?)
        .send()
        .await?;
    let text = resp.text().await?;
    if text.trim().is_empty() {
        return Ok(serde_json::json!({ "status": "waiting", "message": "等待扫码" }));
    }

    // 解析响应：先尝试 CBC 解密，再尝试直接 JSON
    let envelope: Value = if let Some(decrypted) = decrypt_transport(&text) {
        serde_json::from_str(&decrypted).unwrap_or(Value::Null)
    } else {
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    if envelope.is_null() {
        return Ok(serde_json::json!({ "status": "waiting", "message": "等待扫码" }));
    }

    let success = envelope.get("success").and_then(|v| v.as_bool()).unwrap_or(false)
        || envelope.get("success").and_then(|v| v.as_str()) == Some("true");
    let code = scalar_to_string(envelope.get("code").unwrap_or(&Value::Null));
    let status_code = scalar_to_string(envelope.get("statusCode").unwrap_or(&Value::Null));
    let data = parse_qr_data(envelope.get("data").unwrap_or(&Value::Null));

    let has_creds = find_deep(
        &data,
        &[
            "account",
            "msisdn",
            "phoneNumber",
            "encryptAccount",
            "authToken",
            "token",
            "accessToken",
        ],
    )
    .is_some();
    if has_creds || success || code == "0" || code == "0000" || status_code == "200" {
        let phone = find_deep(&data, &["account", "msisdn", "phoneNumber"])
            .map(scalar_to_string)
            .filter(|s| !s.is_empty());
        let enc_acc = find_deep(&data, &["encryptAccount"])
            .map(scalar_to_string)
            .unwrap_or_default();
        let real_account = phone.or_else(|| {
            if !enc_acc.is_empty() {
                base64::engine::general_purpose::STANDARD
                    .decode(&enc_acc)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .map(|s| s.trim().to_string())
            } else {
                None
            }
        });
        let token2 = find_deep(&data, &["authToken", "token", "accessToken"])
            .map(scalar_to_string)
            .unwrap_or_default();
        if let (Some(acct), tok) = (real_account, token2) {
            if !tok.is_empty() {
                let auth = base64::engine::general_purpose::STANDARD.encode(format!("pc:{}:{}", acct, tok));
                return Ok(serde_json::json!({
                    "status": "success",
                    "message": "登录成功",
                    "authorization": auth,
                }));
            }
        }
        return Ok(serde_json::json!({ "status": "failed", "message": "扫码成功但未返回账号或令牌" }));
    }

    let expired = code == "200059542" || now.saturating_sub(sess.ts) > QR_TIMEOUT_SECS;
    if expired {
        return Ok(serde_json::json!({ "status": "expired", "message": "二维码已过期" }));
    }
    if ["200059549", "200059543", "200059545", "200059546", "200059547", "9101"].contains(&code.as_str()) {
        let msg = scalar_to_string(envelope.get("message").unwrap_or(&Value::Null));
        return Ok(
            serde_json::json!({ "status": "failed", "message": if msg.is_empty() { "登录失败" } else { &msg } }),
        );
    }
    Ok(serde_json::json!({ "status": "waiting", "message": "请用移动云盘 App 扫码并在手机上确认" }))
}
