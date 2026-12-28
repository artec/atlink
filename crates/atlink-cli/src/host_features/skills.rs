//! 项目/用户技能只读扫描，保存一律写入实例私有收件箱。
use super::*;
use crate::artifacts::{read_file, safe_path};
const INVALID: (i64, &str) = (400, "invalid_skill");
const DISABLED: (i64, &str) = (403, "skill_denied");
const MISSING: (i64, &str) = (404, "skill_not_found");
const CHANGED: (i64, &str) = (409, "review_stale");
const LIMIT: u64 = 96 * 1024;

struct Review {
    view: Value,
    bytes: Vec<u8>,
    inbox: PathBuf,
    sha: String,
    saveable: bool,
}

impl Host {
    pub(super) fn skill_grant(&self, id: &str) -> Reply<ProjectGrant> {
        self.project(id)
            .ok()
            .filter(|g| g.allow_remote_skills)
            .ok_or(DISABLED)
    }
    pub(super) fn handle_skills(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        if !self.grants().iter().any(|g| g.allow_remote_skills) {
            return Err(DISABLED);
        }
        if m == SKILL_LIST {
            let q: SkillListRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if !q.valid() {
                return Err(INVALID);
            }
            let Some(id) = q.project_id else {
                return Ok(json!({"projects":self.projects(|g|g.allow_remote_skills)}));
            };
            let g = self.skill_grant(&id)?;
            let mut items = vec![];
            for scope in [LibraryScope::Project, LibraryScope::User] {
                if scope == LibraryScope::User && !g.allow_user_skills {
                    continue;
                }
                if let Some(root) = root(&g, scope) {
                    self.scan(&mut items, &root, Path::new(".agents/skills"), scope, false);
                }
                let inbox = self.inbox(&g, scope)?;
                if let Some(parent) = inbox.parent() {
                    self.scan(&mut items, parent, Path::new("skill-inbox"), scope, true);
                }
            }
            return Ok(json!({"items":items}));
        }
        let (q, sha) = parse(m, p)?;
        let g = self.skill_grant(&q.project_id)?;
        let review = self.review(&g, &q)?;
        let Some(expected) = sha else {
            return Ok(review.view);
        };
        if review.sha != expected {
            return Err(CHANGED);
        }
        if !review.saveable {
            return Err((409, "skill_redacted"));
        }
        if !a.live() || self.skill_grant(&q.project_id)? != g {
            return Err(DISABLED);
        }
        atomic_write_0600(&review.inbox, &review.bytes).map_err(|_| BUSY)?;
        Ok(json!({"saved":true,"enabled":false}))
    }

    fn inbox(&self, g: &ProjectGrant, scope: LibraryScope) -> Reply<PathBuf> {
        if scope == LibraryScope::User && !g.allow_user_skills {
            return Err(DISABLED);
        }
        Ok(self
            .scope((scope == LibraryScope::Project).then_some(g))?
            .join("skill-inbox"))
    }

    fn scan(
        &self,
        items: &mut Vec<Value>,
        root: &Path,
        dir: &Path,
        scope: LibraryScope,
        pending: bool,
    ) {
        let Some(path) = safe_path(root, dir) else {
            return;
        };
        let Ok(entries) = path.read_dir() else { return };
        for entry in entries.flatten().take(64) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !valid_skill_name(&name) {
                continue;
            }
            let Some(bytes) = read_file(root, &dir.join(&name).join("SKILL.md"), LIMIT) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let desc = description(&text);
            let preview = self.scrubber.preview_text(desc, 240);
            let shadow = items
                .iter()
                .any(|v| v["name"] == name && v["scope"] == "project" && v["enabled"] == true);
            let relation = match (pending, scope, shadow) {
                (true, _, _) => "pending",
                (_, LibraryScope::Project, _) => "project",
                (_, _, true) => "shadowed",
                _ => "inherited",
            };
            items.push(
                json!({"name":name,"description":preview,"descriptionRedacted":preview!=desc,
                "scope":scope,"relation":relation,"enabled":!pending&&!shadow}),
            );
        }
    }

    fn review(&self, g: &ProjectGrant, q: &SkillReviewRequest) -> Reply<Review> {
        if !g.allow_user_skills
            && (q.target_scope == LibraryScope::User
                || matches!(
                    q.source,
                    SkillSourceInput::Existing {
                        scope: LibraryScope::User
                    }
                ))
        {
            return Err(DISABLED);
        }
        let name = &q.name;
        let (text, origin, resources) = source(g, q)?;
        let body = self.scrubber.preview_text(&text, LIMIT as usize);
        let redacted = body != text || self.scrubber.preview_text(&origin, 64) != origin;
        let inbox = self.inbox(g, q.target_scope)?.join(name).join("SKILL.md");
        let saveable =
            !redacted && resources.is_empty() && matches!(q.source, SkillSourceInput::Draft { .. });
        let live = |s| root(g, s).and_then(|r| read_file(&r, &skill(name), LIMIT));
        let pending = |s| {
            self.inbox(g, s)
                .ok()
                .and_then(|d| read_file(&d, &Path::new(name).join("SKILL.md"), LIMIT))
        };
        let facts = SkillReviewFacts {
            project_id: q.project_id.clone(),
            target_scope: q.target_scope,
            name: name.clone(),
            text_sha256: sha256_hex_lower(json!([text, origin]).to_string().as_bytes()),
            resources,
            user_live: revision(live(LibraryScope::User)),
            project_live: revision(live(LibraryScope::Project)),
            user_inbox: revision(pending(LibraryScope::User)),
            project_inbox: revision(pending(LibraryScope::Project)),
            saveable,
        };
        let sha = facts.sha256().ok_or(INVALID)?;
        let state = |s: &str| if s == "missing" { "none" } else { "in_use" };
        let view = json!({"name":name,"targetScope":q.target_scope,"originLabel":self.scrubber.preview_text(&origin,64),
            "description":description(&body),"body":body,"contentRedacted":redacted,
            "requiresExecution":facts.resources.iter().any(|r|r.path.starts_with("scripts/")),
            "resources":facts.resources,"userSkill":state(&facts.user_live),"projectSkill":state(&facts.project_live),
            "keepsUserSkill":true,"canSave":saveable,"enabled":false,"reviewSha256":sha});
        Ok(Review {
            view,
            bytes: text.into_bytes(),
            inbox,
            sha,
            saveable,
        })
    }
}
fn root(g: &ProjectGrant, scope: LibraryScope) -> Option<PathBuf> {
    match scope {
        LibraryScope::User if !g.allow_user_skills => None,
        LibraryScope::User => std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from),
        LibraryScope::Project => Some(PathBuf::from(&g.host_dir)),
    }
}
fn description(s: &str) -> &str {
    s.lines()
        .find_map(|l| l.strip_prefix("description:"))
        .unwrap_or_default()
        .trim()
}
fn revision(bytes: Option<Vec<u8>>) -> String {
    bytes
        .map(|v| sha256_hex_lower(&v))
        .unwrap_or_else(|| "missing".into())
}
fn skill(name: &str) -> PathBuf {
    Path::new(".agents/skills").join(name).join("SKILL.md")
}

fn source(
    g: &ProjectGrant,
    q: &SkillReviewRequest,
) -> Reply<(String, String, Vec<SkillResourceFact>)> {
    match &q.source {
        SkillSourceInput::Draft {
            description,
            body,
            origin_label,
        } => Ok((
            format!(
                "---\nname: {}\ndescription: {description}\n---\n{body}",
                q.name
            ),
            origin_label.clone(),
            vec![],
        )),
        SkillSourceInput::Existing { scope } => {
            let base = root(g, *scope).ok_or(MISSING)?;
            let path = skill(&q.name);
            let bytes = read_file(&base, &path, LIMIT).ok_or(MISSING)?;
            let resources = resources(&base, path.parent().ok_or(INVALID)?)?;
            Ok((
                String::from_utf8(bytes).map_err(|_| INVALID)?,
                scope.as_str().into(),
                resources,
            ))
        }
    }
}

fn resources(base: &Path, skill: &Path) -> Reply<Vec<SkillResourceFact>> {
    let mut pending = vec!["references".to_string(), "assets".into(), "scripts".into()];
    let mut files = vec![];
    let mut visited = 0;
    while let Some(folder) = pending.pop() {
        let Some(dir) = safe_path(base, &skill.join(&folder)) else {
            continue;
        };
        for entry in dir.read_dir().map_err(|_| INVALID)? {
            visited += 1;
            let name = entry
                .map_err(|_| INVALID)?
                .file_name()
                .into_string()
                .map_err(|_| INVALID)?;
            let path = format!("{folder}/{name}");
            if visited > 128 || !valid_resource_path(&path) {
                return Err(INVALID);
            }
            let relative = skill.join(&path);
            let full = safe_path(base, &relative).ok_or(INVALID)?;
            if full.is_dir() {
                pending.push(path);
                continue;
            }
            if files.len() >= 32 {
                return Err(INVALID);
            }
            let b = read_file(base, &relative, 256 * 1024).ok_or(INVALID)?;
            files.push(SkillResourceFact {
                path,
                bytes: b.len() as u64,
                sha256: sha256_hex_lower(&b),
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn parse(method: &str, p: Value) -> Reply<(SkillReviewRequest, Option<String>)> {
    let (q, sha) = match method {
        SKILL_REVIEW => (serde_json::from_value(p).map_err(|_| INVALID)?, None),
        SKILL_COMMIT => {
            let c: SkillCommitRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
            if !c.valid() {
                return Err(INVALID);
            }
            (
                SkillReviewRequest {
                    project_id: c.project_id,
                    target_scope: c.target_scope,
                    name: c.name,
                    source: c.source,
                },
                Some(c.review_sha256),
            )
        }
        _ => return Err(INVALID),
    };
    if !q.valid() {
        return Err(INVALID);
    }
    Ok((q, sha))
}

#[test]
fn review_covers_local_changes_and_does_not_enable() {
    let f = super::tests::fixture();
    let h = &f.0;
    let g = h.skill_grant("export").unwrap();
    let q = SkillReviewRequest {
        project_id: "export".into(),
        name: "sample".into(),
        target_scope: LibraryScope::Project,
        source: SkillSourceInput::Draft {
            description: "摘要".into(),
            body: "使用 src/main.rs 和 https://example.org/a，port=3000".into(),
            origin_label: "草稿".into(),
        },
    };
    assert!(root(&g, LibraryScope::User).is_none());
    let base = Path::new(&g.host_dir);
    let relative = Path::new(".agents/skills/sample");
    let dir = base.join(relative).join("references/sub");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("note.md"), "note").unwrap();
    assert_eq!(
        resources(base, relative).unwrap()[0].path,
        "references/sub/note.md"
    );
    let r = h.review(&g, &q).unwrap();
    assert!(r.saveable);
    assert_eq!(r.view["enabled"], false);
    atomic_write_0600(&r.inbox, &r.bytes).unwrap();
    assert_ne!(h.review(&g, &q).unwrap().sha, r.sha);
    assert!(!Path::new(&g.host_dir).join(skill("sample")).exists());
}
