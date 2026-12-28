use super::*;
use atlink_client::{BoundIdentity, TurnStreamEvent, backend::ConnectionGuard};
use base64::{Engine, engine::general_purpose::STANDARD};

pub(crate) struct Target<'a> {
    pub dir: &'a Path,
    pub project: &'a ProjectGrant,
    pub delivery: &'a str,
    pub conn: &'a ScheduleConnection,
    pub guard: &'a ConnectionGuard,
}

impl Target<'_> {
    fn post(&self, suffix: &str, mut body: Value) -> Option<Value> {
        let spec = crate::service::current_spec(self.dir)?;
        let b = BoundIdentity::load_from_dir(self.dir).ok()?;
        if !self.guard.connected()
            || !spec.grants().contains(self.project)
            || b.agent_id != self.conn.agent_id
            || !crate::bind::attachment_hub_allowed(&b.hub_url, spec.allow_loopback)
        {
            return None;
        }
        body["deliveryId"] = json!(self.delivery);
        body["leaseEpoch"] = json!(self.conn.lease_epoch);
        body["connectionId"] = json!(self.conn.connection_id);
        let url = format!(
            "{}/link/v0/attachments/artifacts{suffix}",
            b.hub_url.trim_end_matches('/')
        );
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(8)))
            .build();
        let mut response = ureq::Agent::new_with_config(config)
            .post(url)
            .header(
                "Authorization",
                b.require_agent_token().ok()?.bearer_header_value(),
            )
            .send_json(body)
            .ok()?;
        if response.status() != 200 {
            return None;
        }
        response
            .body_mut()
            .with_config()
            .limit(4096)
            .read_json()
            .ok()
    }

    fn send_file(
        &self,
        name: &str,
        data: &[u8],
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Option<()> {
        let sha = sha256_hex_lower(data);
        let result = self.post(
            "",
            json!({"displayName":name,"mediaType":mime(name)?,
            "byteSize":data.len(),"sha256":sha}),
        )?;
        let id = result["objectId"].as_str()?;
        if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return None;
        }
        for (i, bytes) in data.chunks(MAX_CHUNK_BYTES as usize).enumerate() {
            emit(TurnStreamEvent::Heartbeat);
            let offset = i as u64 * MAX_CHUNK_BYTES;
            let r = self.post(
                &format!("/{id}/content"),
                json!({"data":STANDARD.encode(bytes),"offset":offset}),
            )?;
            if r["receivedBytes"] != offset + bytes.len() as u64 {
                return None;
            }
        }
        let r = self.post(&format!("/{id}/seal"), json!({"sha256":sha}))?;
        (r["sealed"] == true && r["objectId"] == id).then_some(())
    }
}

pub(crate) fn publish(
    target: Target<'_>,
    before: &BTreeMap<String, String>,
    emit: &mut dyn FnMut(TurnStreamEvent),
) {
    if !target.project.allow_artifacts || target.project.access_mode != "ask" {
        return;
    }
    let root = Path::new(&target.project.host_dir);
    for (name, hash) in exports(root)
        .into_iter()
        .filter(|(n, h)| before.get(n) != Some(h))
        .take(8)
    {
        let Some(data) = export(root, &name).filter(|d| sha256_hex_lower(d) == hash) else {
            continue;
        };
        if target.send_file(&name, &data, emit).is_none() {
            emit(TurnStreamEvent::ProgressStep("artifact_unavailable".into()));
        }
    }
}
