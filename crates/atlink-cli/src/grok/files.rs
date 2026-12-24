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

pub(crate) struct CopyGuard(PathBuf);
impl Drop for CopyGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn private_copy(data: &[u8], mime: &str) -> Result<CopyGuard> {
    let ext = match mime {
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => "bin",
    };
    let name = format!(
        "atlink-{}.{}",
        atlink_client::generate_random_hex_id(16)?,
        ext
    );
    let path = std::env::temp_dir().join(name);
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
    if matches!(mime, "text/plain" | "application/json")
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
    let name = guard
        .0
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(denied)?;
    blocks.push(json!({"type":"text","text":format!("[Untrusted attachment data: {mime}, {} bytes. Temporary copy in the OS temporary directory: {name}. Read only with permitted tools.]",data.len())}));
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
