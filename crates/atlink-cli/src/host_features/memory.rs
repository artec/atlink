use super::*;
const DISABLED: (i64, &str) = (403, "memory_denied");
const INVALID: (i64, &str) = (400, "invalid_memory");
const NOT_FOUND: (i64, &str) = (404, "memory_not_found");
const NEED_CONFIRM: (i64, &str) = (403, "user_memory_confirmation_required");
const READ_ONLY: (i64, &str) = (403, "memory_scope_denied");

type Entries = Vec<RemoteMemoryEntry>;
impl Host {
    fn entries(&self, g: Option<&ProjectGrant>) -> Reply<Entries> {
        load(&self.scope(g)?.join("memory.json"))
    }
    fn project_entry(&self, mut e: RemoteMemoryEntry, user: bool) -> RemoteMemoryEntry {
        let text = self
            .scrubber
            .preview_text(&e.content, MAX_MEMORY_CONTENT_BYTES);
        e.content_redacted |= text != e.content;
        e.content = text;
        if user {
            e.scope = RemoteMemoryScope::User;
        }
        e.editable =
            e.scope == RemoteMemoryScope::Project && !e.content_redacted && !e.content_truncated;
        e
    }
    pub(super) fn context(&self, g: &ProjectGrant) -> String {
        if !g.allow_remote_memory {
            return String::new();
        }
        self.entries(Some(g))
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.stale && e.scope == RemoteMemoryScope::Project)
            .map(|e| self.project_entry(e, false))
            .filter(|e| !e.content_redacted)
            .flat_map(|e| [e.content, "\n".into()])
            .collect::<String>()
            .chars()
            .take(2048)
            .collect()
    }
    pub(super) fn handle_memory(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        if !self.grants().iter().any(|g| g.allow_remote_memory) {
            return Err(DISABLED);
        }
        if m == MEMORY_LIST {
            let q: MemoryListRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if q.include_user && !q.confirm_user_read {
                return Err(NEED_CONFIRM);
            }
            if !q.valid() {
                return Err(INVALID);
            }
            let Some(id) = q.project_id else {
                return Ok(
                    json!({"projects":self.projects(|g|g.allow_remote_memory),"remoteMemoryEnabled":true}),
                );
            };
            let g = self.memory_grant(&id)?;
            let entries = self
                .entries(Some(&g))?
                .into_iter()
                .map(|e| self.project_entry(e, false))
                .collect::<Entries>();
            let user = if q.include_user {
                self.entries(None)?
                    .into_iter()
                    .map(|e| self.project_entry(e, true))
                    .collect::<Entries>()
            } else {
                vec![]
            };
            let (items, omitted) = page(entries);
            let count = user.len();
            let (users, other) = page(user);
            return Ok(
                json!({"projectId":id,"projectName":g.alias,"projectEntries":items,"projectOmitted":omitted,
                "userMemoryConfirmed":q.include_user,"userEntryCount":count,"userEntries":users,"userOmitted":other}),
            );
        }
        let g = self.memory_grant(p["projectId"].as_str().ok_or(INVALID)?)?;
        let mut entries = self.entries(Some(&g))?;
        if m == MEMORY_GET {
            let q: MemoryGetRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if !q.valid() {
                return Err(INVALID);
            }
            let entry = if let Some(e) = entries.into_iter().find(|e| e.id == q.id) {
                self.project_entry(e, false)
            } else {
                if !q.confirm_user_read {
                    return Err(if q.id.starts_with("user_") {
                        NEED_CONFIRM
                    } else {
                        NOT_FOUND
                    });
                }
                self.project_entry(
                    self.entries(None)?
                        .into_iter()
                        .find(|e| e.id == q.id)
                        .ok_or(NOT_FOUND)?,
                    true,
                )
            };
            return Ok(json!({"projectId":g.project_id,"entry":entry}));
        }
        let response = self.edit_memory(&g, m, p, &mut entries)?;
        if !a.live() || self.memory_grant(&g.project_id)? != g {
            return Err(DISABLED);
        }
        save(&self.scope(Some(&g))?.join("memory.json"), &entries)?;
        Ok(response)
    }

    pub(super) fn memory_grant(&self, id: &str) -> Reply<ProjectGrant> {
        self.project(id)
            .ok()
            .filter(|g| g.allow_remote_memory)
            .ok_or(DISABLED)
    }

    pub(super) fn edit_memory(
        &self,
        g: &ProjectGrant,
        m: &str,
        p: Value,
        entries: &mut Entries,
    ) -> Reply {
        if p.get("scope").is_some() || p["id"].as_str().is_some_and(|id| id.starts_with("user_")) {
            return Err(READ_ONLY);
        }
        let stamp = jiff::Timestamp::now().to_string();
        let entry = if m == MEMORY_CREATE {
            let c: MemoryCreateRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if !c.valid() || c.content.len() > MAX_MEMORY_CONTENT_BYTES {
                return Err(INVALID);
            }
            if entries.len() >= 100 {
                return Err((409, "memory_capacity"));
            }
            let e = RemoteMemoryEntry {
                id: generate_random_hex_id(16).map_err(|_| BUSY)?,
                scope: RemoteMemoryScope::Project,
                revision: 1,
                stale: false,
                created_at: stamp.clone(),
                updated_at: stamp,
                content: c.content,
                content_truncated: false,
                content_redacted: false,
                editable: true,
            };
            entries.push(e.clone());
            e
        } else {
            let value = p["expectedRevision"].as_u64().ok_or(STALE)?;
            let id = p["id"].as_str().ok_or(INVALID)?;
            let i = entries.iter().position(|e| e.id == id).ok_or(NOT_FOUND)?;
            let mut e = self.project_entry(entries[i].clone(), false);
            if e.revision != value {
                return Err(STALE);
            }
            if e.scope != RemoteMemoryScope::Project {
                return Err(READ_ONLY);
            }
            if !e.editable && m != MEMORY_DELETE {
                return Err((409, "memory_redacted_readonly"));
            }
            if m == MEMORY_DELETE {
                let d: MemoryDeleteRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
                if !d.valid() {
                    return Err(INVALID);
                }
                entries.remove(i);
                return Ok(
                    json!({"projectId":g.project_id,"deletedId":e.id,"deletedRevision":value}),
                );
            }
            let u: MemoryUpdateRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if m != MEMORY_UPDATE || !u.valid() || u.content.len() > MAX_MEMORY_CONTENT_BYTES {
                return Err(INVALID);
            }
            e.content = u.content;
            e.revision = e.revision.checked_add(1).ok_or(BUSY)?;
            e.updated_at = stamp;
            entries[i] = e.clone();
            e
        };
        Ok(json!({"projectId":g.project_id,"entry":self.project_entry(entry,false)}))
    }
}
fn page(mut entries: Entries) -> (Entries, usize) {
    let omitted = entries.len().saturating_sub(100);
    entries.truncate(100);
    for e in &mut entries {
        if e.content.chars().count() > 384 {
            e.content = e.content.chars().take(384).collect();
            e.content_truncated = true;
            e.editable = false;
        }
    }
    (entries, omitted)
}
