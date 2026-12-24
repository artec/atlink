//! 只从绑定端一次性拉取，远端文件名不参与本地路径拼接。
use super::*;
use atlink_client::BoundIdentity;
use atlink_core::wire::ext::*;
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
    fn fetch(&self, b: &BoundIdentity, delivery: &str, allow_loopback: bool) -> Result<Vec<u8>> {
        self.validate(&b.agent_id, delivery)?;
        if !crate::bind::attachment_hub_allowed(&b.hub_url, allow_loopback) {
            return Err(denied());
        }
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .build();
        let mut response = ureq::Agent::new_with_config(config)
            .post(format!(
                "{}/link/v0/attachments/pull",
                b.hub_url.trim_end_matches('/')
            ))
            .header(
                "Authorization",
                b.require_agent_token()?.bearer_header_value(),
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
pub(super) struct CopyGuard(PathBuf);
impl Drop for CopyGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn attach(data: &[u8], mime: &str, params: &mut Value) -> Result<Option<CopyGuard>> {
    let blocks = params["input"].as_array_mut().ok_or_else(denied)?;
    if matches!(mime, "text/plain" | "application/json")
        && data.len() <= 65536
        && let Ok(text) = std::str::from_utf8(data)
    {
        blocks.push(json!({"type":"text","text":format!("[Untrusted attachment data]\n{text}\n[End attachment]"),"text_elements":[]}));
        return Ok(None);
    }
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => "bin",
    };
    let name = format!(
        "atlink-{}.{}",
        atlink_client::generate_random_hex_id(16)?,
        ext
    );
    let path = std::env::temp_dir().join(&name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let guard;
    {
        let mut file = opts.open(&path).map_err(|_| denied())?;
        guard = CopyGuard(path);
        file.write_all(data).map_err(|_| denied())?;
    }
    if mime.starts_with("image/") {
        blocks.push(json!({"type":"localImage","path":guard.0}));
    } else {
        blocks.push(json!({"type":"text","text":format!("[Untrusted attachment data: {mime}, {} bytes. Temporary copy in the OS temporary directory: {name}. Read only with permitted tools.]",data.len()),"text_elements":[]}));
    }
    Ok(Some(guard))
}
pub(super) fn receive(
    j: &agent_jobs::Jobs,
    raw: &Value,
    delivery: &str,
    cwd: &str,
    allow_loopback: bool,
    params: &mut Value,
) -> Result<Option<CopyGuard>> {
    if !j.allow_attachment(cwd) {
        return Err(denied());
    }
    let o: Offer = serde_json::from_value(raw.clone()).map_err(|_| denied())?;
    let b = j.identity()?;
    let data = o.fetch(&b, delivery, allow_loopback)?;
    if j.identity()?.agent_token != b.agent_token {
        return Err(denied());
    }
    attach(&data, &o.media_type, params)
}

#[test]
fn bounded_verified_private_copy() {
    let mut o = Offer {
        pull: AttachmentPull {
            object_id: "o".into(),
            room_id: "room".into(),
            task_key: "task".into(),
            retrieval_id: "one".into(),
        },
        agent_id: "a".into(),
        display_name: "report.pdf".into(),
        media_type: "application/pdf".into(),
        byte_size: 3,
        sha256: format!("{:x}", Sha256::digest(b"abc")),
    };
    assert!(o.validate("a", "d").is_ok());
    assert!(o.validate("b", "d").is_err());
    assert!(o.check(b"abc").is_ok());
    assert!(o.check(b"abd").is_err());
    assert!(o.check(b"abcd").is_err());
    o.byte_size = MAX_OBJECT_BYTES + 1;
    assert!(o.validate("a", "d").is_err());
    o.byte_size = 3;
    o.display_name = "../evil".into();
    assert!(o.validate("a", "d").is_err());
    let mut p = json!({"input":[]});
    let guard = attach(b"abc", "application/pdf", &mut p).unwrap().unwrap();
    let path = guard.0.clone();
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    let image = attach(b"png", "image/png", &mut p).unwrap().unwrap();
    assert_eq!(p["input"][1]["type"], "localImage");
    assert_eq!(p["input"][1]["path"], json!(image.0));
    drop(image);
    drop(guard);
    assert!(!path.exists());
    assert!(attach(b"abc", "text/plain", &mut p).unwrap().is_none());
    assert!(p["input"][2]["text"].as_str().unwrap().contains("abc"));
}
