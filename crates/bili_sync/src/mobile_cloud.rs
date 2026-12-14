//! 中国移动云盘（139）直连客户端。
//!
//! 从 rust-em-cf 的 `scripts/scrape/lib/drive/d139.mjs` 1:1 移植，该实现已在真实账号
//! 实测（上传 15B 文件落地、移动任务 Succeed）。签名算法为 mcloud-sign：
//! urlencode(body) → 字符排序 → base64 → md5(md5(sorted) + md5(ts:rand))，大写。
//!
//! 关键坑（来自实测）：
//! - 请求头必须齐全（mcloud-version 7.14.0 + 完整 x-yun-* 头），否则报 04000003
//! - 移动/删除目标必须是目录 fileId，传路径报 04000010
//! - 移动/删除是异步任务，需轮询 /task/get 到 status=Succeed
//! - 上传收尾 /file/complete 必须带 contentHashAlgorithm: 'SHA256'
//!
//! 注：客户端能力已实现，接入下载/删除流程分阶段进行，未接入前允许 dead_code。
#![allow(dead_code)]

use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::Client;
use sha2::{Digest as ShaDigest, Sha256};
use tracing::{debug, warn};

const BASE: &str = "https://personal-kd-njs.yun.139.com/hcy";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120.0.0.0 Safari/537.36";
const X_DEVICE_INFO: &str = "||9|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||";
const X_YUN_CLIENT_INFO: &str = "||9|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||dW5kZWZpbmVk||";

/// 从 Authorization（base64 的 `pc:手机号:token`，可带 Basic 前缀）解析手机号。
pub fn phone_from_auth(auth: &str) -> Result<String> {
    let raw = auth.trim().strip_prefix("Basic ").unwrap_or(auth.trim()).trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .context("139 Authorization 不是合法 base64")?;
    let text = String::from_utf8(decoded).context("139 Authorization 解码不是 UTF-8")?;
    let parts: Vec<&str> = text.splitn(3, ':').collect();
    if parts.len() < 2 || parts[1].trim().is_empty() {
        bail!("139 凭据解析不出手机号（应为 base64(pc:手机号:token)）");
    }
    Ok(parts[1].trim().to_string())
}

/// 模拟 JS encodeURIComponent + Go QueryEscape 的差异（对齐 d139.mjs 的 goEscape）。
pub(crate) fn go_escape(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    // JS encodeURIComponent 会保留 ! * ' ( )，goEscape 把它们转成 %21 %2A %27 %28 %29，
    // 上面按字节已经全部转义，这里无需再处理（! 的 ASCII 0x21 已被转成 %21）。
    out
}

pub(crate) fn md5_hex(s: &str) -> String {
    format!("{:x}", md5::compute(s.as_bytes()))
}

pub(crate) fn random_str(n: usize) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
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

/// 北京时间时间戳 `YYYY-MM-DD HH:MM:SS`。
fn beijing_now() -> String {
    let beijing = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    beijing.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 计算 mcloud-sign 头：`ts,rand,HASH`。
/// sign_body 是"用于签名的 body"（d139.mjs 用固定的 getDisk body），不是实际请求 body。
fn mcloud_sign(body: &str, ts: &str, rand: &str) -> String {
    let enc = go_escape(body);
    let mut chars: Vec<char> = enc.chars().collect();
    chars.sort_unstable();
    let sorted: String = chars.into_iter().collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(sorted.as_bytes());
    let hash = md5_hex(&format!("{}{}", md5_hex(&b64), md5_hex(&format!("{}:{}", ts, rand))));
    hash.to_uppercase()
}

/// 用于签名的固定 getDisk body（d139.mjs 的 signFor）。
fn sign_body(catalog_id: &str, phone: &str) -> String {
    // 字段顺序无关（签名会把转义后的字符串按字符排序），用 serde_json 保证格式稳定。
    let body = serde_json::json!({
        "catalogID": if catalog_id.is_empty() { "/" } else { catalog_id },
        "sortDirection": 1,
        "startNumber": 1,
        "endNumber": 100,
        "filterType": 0,
        "catalogSortType": 0,
        "contentSortType": 0,
        "commonAccountInfo": { "account": phone, "accountType": 1 },
    });
    serde_json::to_string(&body).unwrap_or_default()
}

/// 移动云盘客户端。
pub struct MobileCloud {
    client: Client,
    auth: String, // 已去掉 Basic 前缀的 base64
    phone: String,
}

impl MobileCloud {
    pub fn new(authorization: &str) -> Result<Self> {
        let auth = authorization
            .trim()
            .strip_prefix("Basic ")
            .unwrap_or(authorization.trim())
            .trim()
            .to_string();
        if auth.is_empty() {
            bail!("移动云盘 Authorization 为空");
        }
        let phone = phone_from_auth(&auth)?;
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("创建 HTTP 客户端失败")?;
        Ok(Self { client, auth, phone })
    }

    fn build_headers(&self, sign_catalog: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        let insert = |h: &mut HeaderMap, k: &'static str, v: String| {
            if let Ok(val) = HeaderValue::from_str(&v) {
                h.insert(k, val);
            }
        };
        insert(&mut h, "Accept", "application/json, text/plain, */*".into());
        insert(&mut h, "Authorization", format!("Basic {}", self.auth));
        insert(&mut h, "CMS-DEVICE", "default".into());
        insert(&mut h, "Content-Type", "application/json;charset=UTF-8".into());
        insert(&mut h, "Inner-Hcy-Router-Https", "1".into());
        insert(&mut h, "Caller", "web".into());
        insert(&mut h, "mcloud-channel", "1000101".into());
        insert(&mut h, "mcloud-client", "10701".into());
        insert(&mut h, "mcloud-route", "001".into());
        insert(&mut h, "mcloud-version", "7.14.0".into());
        insert(&mut h, "Origin", "https://yun.139.com".into());
        insert(&mut h, "Referer", "https://yun.139.com/w/".into());
        insert(&mut h, "User-Agent", UA.into());
        insert(&mut h, "x-DeviceInfo", X_DEVICE_INFO.into());
        insert(&mut h, "x-huawei-channelSrc", "10000034".into());
        insert(&mut h, "x-inner-ntwk", "2".into());
        insert(&mut h, "x-m4c-caller", "PC".into());
        insert(&mut h, "x-m4c-src", "10002".into());
        insert(&mut h, "x-SvcType", "1".into());
        insert(&mut h, "x-yun-api-version", "v1".into());
        insert(&mut h, "x-yun-app-channel", "10000034".into());
        insert(&mut h, "x-yun-channel-source", "10000034".into());
        insert(&mut h, "x-yun-client-info", X_YUN_CLIENT_INFO.into());
        insert(&mut h, "x-yun-module-type", "100".into());
        insert(&mut h, "x-yun-svc-type", "1".into());
        // mcloud-sign 用北京时间
        let ts = beijing_now();
        let rand = random_str(16);
        let sign = mcloud_sign(&sign_body(sign_catalog, &self.phone), &ts, &rand);
        insert(&mut h, "mcloud-sign", format!("{},{},{}", ts, rand, sign));
        h
    }

    /// 调用 139 API，带网络抖动重试（对齐 d139.mjs 的 8 次重试）。
    async fn call(&self, path: &str, body: &serde_json::Value, sign_catalog: &str) -> Result<serde_json::Value> {
        let url = format!("{}{}", BASE, path);
        let raw = serde_json::to_string(body)?;
        let mut last_err = String::new();
        for attempt in 0..8 {
            match self
                .client
                .post(&url)
                .headers(self.build_headers(sign_catalog))
                .body(raw.clone())
                .send()
                .await
            {
                Ok(resp) => {
                    let text = resp.text().await?;
                    let j: serde_json::Value = serde_json::from_str(&text)
                        .with_context(|| format!("139 {} 返回非 JSON: {}", path, &text[..text.len().min(120)]))?;
                    let code = j.get("code").and_then(|v| v.as_str()).unwrap_or("");
                    if code != "0000" {
                        let desc = j
                            .get("desc")
                            .or_else(|| j.get("message"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        bail!("139 {} 失败 [{}]: {}", path, code, desc);
                    }
                    return Ok(j.get("data").cloned().unwrap_or(serde_json::Value::Null));
                }
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < 7 {
                        tokio::time::sleep(Duration::from_millis(2500 * (attempt + 1) as u64)).await;
                    }
                }
            }
        }
        bail!("139 {} 网络失败: {}", path, last_err);
    }

    /// 列出目录内容，返回 (name, is_dir, id)。
    pub async fn list_dir(&self, handle: &str) -> Result<Vec<(String, bool, String)>> {
        let parent = if handle.is_empty() { "/" } else { handle };
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..100 {
            let body = serde_json::json!({
                "parentFileId": parent,
                "pageInfo": { "pageCursor": cursor, "pageSize": 100 },
                "orderBy": "updated_at",
                "orderDirection": "DESC",
            });
            let data = self.call("/file/list", &body, parent).await?;
            let items = data
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for it in items {
                let name = it
                    .get("name")
                    .or_else(|| it.get("catalogName"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let is_dir = it
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .eq_ignore_ascii_case("folder");
                let id = it
                    .get("fileId")
                    .or_else(|| it.get("catalogId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                out.push((name, is_dir, id));
            }
            cursor = data
                .get("nextPageCursor")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// 路径 → 目录 fileId（逐级按名字找）。
    pub async fn resolve_dir(&self, path: &str) -> Result<String> {
        let parts: Vec<&str> = path.split('/').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        let mut id = "/".to_string();
        for part in parts {
            let list = self.list_dir(&id).await?;
            let hit = list.iter().find(|(name, is_dir, _)| *is_dir && name == part);
            match hit {
                Some((_, _, fid)) => id = fid.clone(),
                None => bail!("139 目录不存在: {}", part),
            }
        }
        Ok(id)
    }

    /// 创建目录，返回 fileId。
    pub async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let parent = if parent_id.is_empty() { "/" } else { parent_id };
        let body = serde_json::json!({
            "parentFileId": parent,
            "name": name,
            "type": "folder",
        });
        let data = self.call("/file/create", &body, parent).await?;
        let id = data
            .get("fileId")
            .or_else(|| data.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok(id)
    }

    /// 等待异步任务完成（移动/删除）。
    async fn wait_task(&self, task_id: &str) -> Result<bool> {
        if task_id.is_empty() {
            return Ok(true);
        }
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let body = serde_json::json!({ "taskId": task_id });
            let data = self
                .call("/task/get", &body, "/")
                .await
                .unwrap_or(serde_json::Value::Null);
            let status = data
                .get("taskInfo")
                .and_then(|v| v.get("status"))
                .or_else(|| data.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if status.eq_ignore_ascii_case("Succeed") {
                return Ok(true);
            }
            if status.eq_ignore_ascii_case("Fail")
                || status.eq_ignore_ascii_case("Failed")
                || status.eq_ignore_ascii_case("Error")
            {
                bail!("139 异步任务失败: {}", status);
            }
        }
        warn!("139 任务 {} 轮询超时（继续，稍后可自行校验）", task_id);
        Ok(false)
    }

    /// 删除（走回收站）。
    pub async fn remove(&self, file_ids: &[String]) -> Result<usize> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let body = serde_json::json!({ "fileIds": file_ids });
        let data = self.call("/recyclebin/batchTrash", &body, "/").await?;
        let task_id = data
            .get("taskId")
            .or_else(|| data.get("taskInfo").and_then(|v| v.get("taskId")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        self.wait_task(&task_id).await?;
        Ok(file_ids.len())
    }

    /// 上传文件（小文件单分片；大文件按 100MB 分片）。
    /// 返回 (fileId, mode)。
    pub async fn upload(&self, dir_id: &str, file_name: &str, data: &[u8]) -> Result<(String, String)> {
        let parent = if dir_id.is_empty() { "/" } else { dir_id };
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = format!("{:x}", hasher.finalize());
        let size = data.len();

        // 分片策略（对齐 aether）：100MB/片，>30GB 用 512MB/片
        let part_size: usize = if size > 30 * 1024 * 1024 * 1024 {
            512 * 1024 * 1024
        } else {
            100 * 1024 * 1024
        };
        let mut parts = Vec::new();
        let mut offset = 0usize;
        loop {
            let psize = part_size.min(size.saturating_sub(offset));
            parts.push(serde_json::json!({
                "partNumber": parts.len() + 1,
                "partSize": psize,
                "parallelHashCtx": { "partOffset": offset },
            }));
            offset += psize;
            if offset >= size {
                break;
            }
        }
        if parts.is_empty() {
            parts.push(serde_json::json!({
                "partNumber": 1,
                "partSize": 0,
                "parallelHashCtx": { "partOffset": 0 },
            }));
        }

        let create_body = serde_json::json!({
            "parentFileId": parent,
            "name": file_name,
            "type": "file",
            "contentHash": hash,
            "contentHashAlgorithm": "SHA256",
            "contentType": "application/octet-stream",
            "size": size,
            "fileRenameMode": "auto_rename",
            "partInfos": &parts[..parts.len().min(100)],
        });
        let created = self.call("/file/create", &create_body, parent).await?;
        let file_id = created.get("fileId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let rapid = created.get("rapidUpload").and_then(|v| v.as_bool()).unwrap_or(false);
        if rapid {
            debug!("139 {} 秒传完成", file_name);
            return Ok((file_id, "rapid".into()));
        }
        let upload_id = created
            .get("uploadId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let upload_url = created
            .get("partInfos")
            .and_then(|v| v.get(0))
            .and_then(|v| v.get("uploadUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if upload_url.is_empty() {
            bail!("139 上传未拿到 uploadUrl（{}）", file_name);
        }

        // 单分片直接 PUT（d139.mjs 路径）
        if parts.len() == 1 {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_LENGTH, HeaderValue::from_str(&size.to_string())?);
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
            let resp = self
                .client
                .put(&upload_url)
                .headers(headers)
                .body(data.to_vec())
                .send()
                .await?;
            if !resp.status().is_success() {
                bail!("139 OSS PUT 失败: HTTP {}", resp.status());
            }
        } else {
            // 多分片：每片用 partInfos 里的 uploadUrl 上传
            let part_urls: Vec<String> = created
                .get("partInfos")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|p| p.get("uploadUrl").and_then(|v| v.as_str()).unwrap_or("").to_string())
                .collect();
            for (i, p) in parts.iter().enumerate() {
                let part_size = p.get("partSize").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let part_offset = p
                    .get("parallelHashCtx")
                    .and_then(|v| v.get("partOffset"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let url = part_urls.get(i).cloned().unwrap_or_default();
                if url.is_empty() {
                    bail!("139 分片 {} 未拿到 uploadUrl（{}）", i + 1, file_name);
                }
                let chunk = &data[part_offset..(part_offset + part_size).min(data.len())];
                let resp = self.client.put(&url).body(chunk.to_vec()).send().await?;
                if !resp.status().is_success() {
                    bail!("139 分片 {} PUT 失败: HTTP {}", i + 1, resp.status());
                }
            }
        }

        let complete_body = serde_json::json!({
            "fileId": file_id,
            "uploadId": upload_id,
            "contentHash": hash,
            "contentHashAlgorithm": "SHA256",
            "size": size,
        });
        self.call("/file/complete", &complete_body, parent).await?;
        Ok((file_id, "oss".into()))
    }

    /// 取下载直链。
    pub async fn direct_url(&self, file_id: &str) -> Result<String> {
        let body = serde_json::json!({ "fileId": file_id });
        let data = self.call("/file/getDownloadUrl", &body, "/").await?;
        let url = data
            .get("cdnUrl")
            .or_else(|| data.get("url"))
            .or_else(|| data.get("downloadUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        Ok(url.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_from_auth_works() {
        let auth = base64::engine::general_purpose::STANDARD.encode("pc:13800138000:token123");
        assert_eq!(phone_from_auth(&auth).unwrap(), "13800138000");
        assert_eq!(phone_from_auth(&format!("Basic {}", auth)).unwrap(), "13800138000");
    }

    #[test]
    fn phone_from_auth_rejects_invalid() {
        assert!(phone_from_auth("not-base64!!!").is_err());
        let auth = base64::engine::general_purpose::STANDARD.encode("pc::token");
        assert!(phone_from_auth(&auth).is_err());
    }

    #[test]
    fn mcloud_sign_is_stable() {
        // 相同输入必须产生相同签名（字符排序 + base64 + 双层 md5）
        let s1 = mcloud_sign("{\"a\":1}", "2026-01-01 00:00:00", "abcdefghijklmnop");
        let s2 = mcloud_sign("{\"a\":1}", "2026-01-01 00:00:00", "abcdefghijklmnop");
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 32);
        assert_eq!(s1, s1.to_uppercase(), "签名应为大写");
    }

    #[test]
    fn go_escape_matches_js_encode_uri_component() {
        assert_eq!(go_escape("abc-_.~"), "abc-_.~");
        assert_eq!(go_escape("a b/c"), "a%20b%2Fc");
        assert_eq!(go_escape("!*'()"), "%21%2A%27%28%29");
        assert_eq!(go_escape("中文"), "%E4%B8%AD%E6%96%87");
    }
}
