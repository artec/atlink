//! 只从绑定端一次性拉取附件；远端文件名不参与本地路径拼接。
use super::*;
use atlink_client::BoundIdentity;
use atlink_core::wire::ext::*;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};
use std::{io::Write, path::PathBuf};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Offer {
    pull: AttachmentPull,
    agent_id: String,
    display_name: String,
    media_type: String,
    byte_size: u64,
    sha256: String,
}
fn denied() -> ClientError {
    ClientError::Backend("attachment_unavailable".into())
}
impl Offer {
    fn validate(&self, agent: &str, delivery: &str) -> Result<()> {
        if self.agent_id != agent
            || !(1..=MAX_OBJECT_BYTES).contains(&self.byte_size)
            || !media_type_allowed(&self.media_type)
            || self.sha256.len() != 64
            || sanitize_display_name(&self.display_name) != self.display_name
            || ![
                &self.pull.room_id,
                &self.pull.object_id,
                &self.pull.task_key,
                &self.pull.retrieval_id,
                delivery,
            ]
            .into_iter()
            .all(valid_activity_id)
        {
            return Err(denied());
        }
        Ok(())
    }
    fn check(&self, data: &[u8]) -> Result<()> {
        if self.byte_size != data.len() as u64
            || format!("{:x}", Sha256::digest(data)) != self.sha256
        {
            return Err(denied());
        }
        Ok(())
    }
    fn fetch(
        &self,
        identity: &BoundIdentity,
        delivery: &str,
        allow_loopback: bool,
    ) -> Result<Vec<u8>> {
        self.validate(&identity.agent_id, delivery)?;
        if !crate::bind::attachment_hub_allowed(&identity.hub_url, allow_loopback) {
            return Err(denied());
        }
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .build();
        let mut response = ureq::Agent::new_with_config(config)
            .post(format!(
                "{}/link/v0/attachments/pull",
                identity.hub_url.trim_end_matches('/')
            ))
            .header(
                "Authorization",
                identity.require_agent_token()?.bearer_header_value(),
            )
            .send_json(json!({"deliveryId":delivery,"pull":self.pull}))
            .map_err(|_| denied())?;
        if response.status() != 200 {
            return Err(denied());
        }
        let data = response
            .body_mut()
            .with_config()
            .limit(self.byte_size + 1)
            .read_to_vec()
            .map_err(|_| denied())?;
        self.check(&data)?;
        Ok(data)
    }
}

pub(crate) struct CopyGuard(pub(crate) PathBuf);
impl Drop for CopyGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
pub(crate) fn private_copy(data: &[u8], mime: &str) -> Result<CopyGuard> {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => "bin",
    };
    let name = format!(
        "atlink-{}.{}",
        atlink_client::generate_random_hex_id(16)?,
        ext
    );
    let base = cache_root()?;
    let path = base.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|_| denied())?;
    let guard = CopyGuard(path);
    file.write_all(data).map_err(|_| denied())?;
    Ok(guard)
}
fn attach(data: &[u8], mime: &str, params: &mut Value) -> Result<Option<CopyGuard>> {
    let blocks = params["prompt"].as_array_mut().ok_or_else(denied)?;
    if matches!(mime, "text/plain" | "text/markdown" | "application/json")
        && data.len() <= 65536
        && let Ok(text) = std::str::from_utf8(data)
    {
        blocks.push(json!({"type":"text","text":format!("[Untrusted attachment data]\n{text}\n[End attachment]")}));
        return Ok(None);
    }
    if mime.starts_with("image/") {
        blocks.push(json!({"type":"image","data":BASE64.encode(data),"mimeType":mime}));
        return Ok(None);
    }
    let guard = private_copy(data, mime)?;
    blocks.push(reference(&guard, mime, data.len()));
    Ok(Some(guard))
}

pub(crate) fn receive(
    jobs: &agent_jobs::Jobs,
    raw: &Value,
    delivery: &str,
    cwd: &str,
    allow_loopback: bool,
    params: &mut Value,
) -> Result<Option<CopyGuard>> {
    if !jobs.allow_attachment(cwd) {
        return Err(denied());
    }
    let offer: Offer = serde_json::from_value(raw.clone()).map_err(|_| denied())?;
    let identity = jobs.identity()?;
    let data = offer.fetch(&identity, delivery, allow_loopback)?;
    if jobs.identity()?.agent_token != identity.agent_token {
        return Err(denied());
    }
    attach(&data, &offer.media_type, params)
}

#[test]
fn content_blocks_and_private_copy() {
    let mut params = json!({"prompt":[]});
    assert!(attach(b"abc", "text/plain", &mut params).unwrap().is_none());
    assert!(
        params["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .contains("abc")
    );
    assert!(attach(b"png", "image/png", &mut params).unwrap().is_none());
    assert_eq!(params["prompt"][1]["type"], "image");
    assert_eq!(params["prompt"][1]["data"], BASE64.encode(b"png"));
    let guard = attach(b"abc", "application/pdf", &mut params)
        .unwrap()
        .unwrap();
    let path = guard.0.clone();
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    drop(guard);
    assert!(!path.exists());
}

fn cache_root() -> Result<PathBuf> {
    // 仅在服务显式指定的私有目录内创建可回收副本，前台进程使用独占随机文件。
    let Some(root) = std::env::var_os("ATLINK_STATE_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
    else {
        return Ok(std::env::temp_dir());
    };
    let dir = root.join("attachment-cache");
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    if let Err(e) = builder.create(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(denied());
    }
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(denied());
    }
    Ok(dir)
}

pub(crate) fn cleanup(dir: &Path) {
    let base = dir.join("attachment-cache");
    if !base.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(entries) = base.read_dir() else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((stem, ext)) = name
            .to_str()
            .and_then(|s| s.strip_prefix("atlink-"))
            .and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if stem.len() == 32
            && stem.bytes().all(|c| c.is_ascii_hexdigit())
            && matches!(ext, "png" | "jpg" | "webp" | "gif" | "pdf" | "zip" | "bin")
            && entry.file_type().is_ok_and(|m| m.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn reference(guard: &CopyGuard, mime: &str, size: usize) -> Value {
    json!({"type":"text","text":format!("[Untrusted attachment data: {mime}, {size} bytes. Temporary file: {}. Read only with permitted tools.]",guard.0.display())})
}

pub(crate) fn prompt_blocks(p: &Value) -> Result<Vec<Value>> {
    let blocks = p["prompt"]
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(denied)?;
    let mut result = vec![];
    let mut bytes = 0_u64;
    for block in blocks {
        match block["type"].as_str() {
            Some("text") if block["text"].as_str().is_some_and(|s| !s.is_empty()) => {
                result.push(json!({"type":"text","text":block["text"]}))
            }
            Some("image") => {
                let mime = block["mimeType"]
                    .as_str()
                    .filter(|m| m.starts_with("image/") && media_type_allowed(m))
                    .ok_or_else(denied)?;
                let data = block["data"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty() && s.len() <= ((MAX_OBJECT_BYTES as usize).div_ceil(3) * 4)
                    })
                    .ok_or_else(denied)?;
                bytes += BASE64.decode(data).map_err(|_| denied())?.len() as u64;
                if bytes > MAX_OBJECT_BYTES {
                    return Err(denied());
                }
                result.push(json!({"type":"image","mimeType":mime,"data":data}));
            }
            _ => return Err(denied()),
        }
    }
    Ok(result)
}
pub(crate) fn fallback_images(params: &mut Value) -> Result<Vec<CopyGuard>> {
    let mut files = vec![];
    for block in params["prompt"].as_array_mut().ok_or_else(denied)? {
        if block["type"] != "image" {
            continue;
        }
        let mime = block["mimeType"].as_str().ok_or_else(denied)?;
        let data = BASE64
            .decode(block["data"].as_str().ok_or_else(denied)?)
            .map_err(|_| denied())?;
        let guard = private_copy(&data, mime)?;
        *block = reference(&guard, mime, data.len());
        files.push(guard);
    }
    Ok(files)
}

#[test]
fn image_contract_and_fallback_cleanup() {
    let mut p = json!({"prompt":[{"type":"text","text":"debug"},{"type":"image","mimeType":"image/png","data":"YWJj"}]});
    assert_eq!(prompt_blocks(&p).unwrap()[1]["data"], "YWJj");
    for bad in ["text/plain", "image/svg+xml", "image/../../etc"] {
        let mut bad_prompt = p.clone();
        bad_prompt["prompt"][1]["mimeType"] = json!(bad);
        assert!(prompt_blocks(&bad_prompt).is_err());
    }
    let files = fallback_images(&mut p).unwrap();
    let path = files[0].0.clone();
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(p["prompt"][1]["type"], "text");
    drop(files);
    assert!(!path.exists());
}
