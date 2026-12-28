//! 只有显式授权的输出目录才可自动回传文件。Git 摘要比较回合前后快照，不上传正文。
use crate::service::ProjectGrant;
use atlink_core::{sha256_hex_lower, wire::ext::*};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    process::Command,
};
mod upload;
pub(crate) use upload::{Target, publish};

fn forbidden(part: &str) -> bool {
    let name = part.trim_end_matches([' ', '.']).to_ascii_lowercase();
    name.is_empty()
        || sensitive_filename(&name)
        || name.contains(['\\', ':'])
        || name.chars().any(char::is_control)
        || [
            ".env",
            ".git",
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            "credentials",
            "secrets",
            "private_key",
            ".npmrc",
            ".netrc",
            ".pypirc",
            ".htpasswd",
            "kubeconfig",
            "service-account.json",
            "auth.json",
        ]
        .iter()
        .any(|s| name.starts_with(s))
        || [
            ".env", ".pem", ".key", ".p12", ".pfx", ".kdbx", ".jks", ".sqlite", ".db",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}

pub(crate) fn safe_path(root: &Path, relative: &Path) -> Option<PathBuf> {
    let base = fs::canonicalize(root).ok()?;
    let mut path = base.clone();
    for part in relative.components() {
        let Component::Normal(segment) = part else {
            return None;
        };
        if forbidden(segment.to_str()?) {
            return None;
        }
        path.push(segment);
        let m = path.symlink_metadata().ok()?;
        if m.is_symlink() {
            return None;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if m.file_attributes() & 0x400 != 0 {
                return None;
            }
        }
    }
    (path != base && fs::canonicalize(&path).ok()? == path).then_some(path)
}

pub(crate) fn read_file(root: &Path, relative: &Path, max: u64) -> Option<Vec<u8>> {
    let path = safe_path(root, relative)?;
    let before = path.symlink_metadata().ok()?;
    if !before.is_file() || before.len() > max {
        return None;
    }
    let f = fs::File::open(&path).ok()?;
    let opened = f.metadata().ok()?;
    if !opened.is_file() || opened.len() > max || safe_path(root, relative)? != path {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.nlink() != 1 || opened.dev() != before.dev() || opened.ino() != before.ino() {
            return None;
        }
    }
    let mut bytes = vec![];
    f.take(max + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == opened.len()).then_some(bytes)
}

const OUTBOX: &str = "atlink-exports";
pub(crate) fn exports(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let Some(dir) = safe_path(root, Path::new(OUTBOX)) else {
        return files;
    };
    let Ok(entries) = dir.read_dir() else {
        return files;
    };
    for e in entries.flatten() {
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        if let Some(bytes) = export(root, &name) {
            files.insert(name, sha256_hex_lower(&bytes));
        }
    }
    files
}

fn mime(name: &str) -> Option<&'static str> {
    Some(
        match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "md" => "text/markdown",
            "txt" | "csv" => "text/plain",
            "json" => "application/json",
            "pdf" => "application/pdf",
            "png" => "image/png",
            "jpeg" | "jpg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => return None,
        },
    )
}
fn export(root: &Path, name: &str) -> Option<Vec<u8>> {
    if name != sanitize_display_name(name) || !media_type_allowed(mime(name)?) {
        return None;
    }
    let data = read_file(root, &Path::new(OUTBOX).join(name), MAX_OBJECT_BYTES)?;
    if data.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&data);
    if sensitive_filename(name)
        || sensitive(&text)
        || (mime(name)?.starts_with("text/") || mime(name)? == "application/json")
            && (std::str::from_utf8(&data).is_err() || absolute_path(&text))
    {
        return None;
    }
    Some(data)
}

fn sensitive(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    atlink_core::wire::contains_credentials(s)
        || [
            "/users/",
            "/home/",
            "/private/",
            "/tmp/",
            "/etc/",
            "/root/",
            "/var/",
            "\\users\\",
            r"\\?\",
        ]
        .iter()
        .any(|m| lower.contains(m))
        || lower
            .as_bytes()
            .windows(3)
            .any(|w| w[0].is_ascii_alphabetic() && w[1] == b':' && w[2] == b'\\')
}
fn sensitive_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("token-")
        .filter(|s| s.starts_with(|c: char| !c.is_ascii()))
    {
        return sensitive(rest);
    }
    lower.starts_with("token") || sensitive(name)
}

fn absolute_path(s: &str) -> bool {
    atlink_core::wire::contains_local_path(s)
}

type Counts = (i64, i64, String);
#[derive(Default)]
pub(crate) struct Snapshot {
    files: BTreeMap<String, Counts>,
    lines: BTreeMap<String, Vec<u64>>,
}
impl Snapshot {
    fn remember(&mut self, path: &str, data: &[u8]) {
        if data.len() > 1024 * 1024 || self.lines.len() >= 64 || data.contains(&0) {
            return;
        }
        let hashes = data
            .split_inclusive(|c| *c == b'\n')
            .take(16385)
            .map(|line| {
                use std::hash::{DefaultHasher, Hasher};
                let mut h = DefaultHasher::new();
                h.write(line);
                h.finish()
            })
            .collect::<Vec<_>>();
        if hashes.len() <= 16384 {
            self.lines.insert(path.to_owned(), hashes);
        }
    }
    fn counts(&self, next: &Self, k: &str) -> (i64, i64) {
        if let (Some(old), Some(new)) = (self.lines.get(k), next.lines.get(k)) {
            let mut delta = BTreeMap::<u64, i64>::new();
            for line in old {
                *delta.entry(*line).or_default() -= 1;
            }
            for line in new {
                *delta.entry(*line).or_default() += 1;
            }
            return delta
                .values()
                .fold((0, 0), |(a, d), &n| (a + n.max(0), d + (-n).max(0)));
        }
        let (a, d, _) = self.files.get(k).cloned().unwrap_or_default();
        let (b, e, _) = next.files.get(k).cloned().unwrap_or_default();
        (
            (b - a).max(0) + (d - e).max(0),
            (a - b).max(0) + (e - d).max(0),
        )
    }
}

pub(crate) fn snapshot(g: &ProjectGrant) -> Snapshot {
    let mut state = Snapshot::default();
    let root = Path::new(&g.host_dir);
    if !root.join(".git").exists() {
        return state;
    }
    if let Some(diff) = git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--numstat",
            "-z",
            "HEAD",
            "--",
            ".",
        ],
    ) {
        for record in diff.split('\0').take(1024) {
            let mut fields = record.splitn(3, '\t');
            let (Some(a), Some(d), Some(path)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if !safe_name(path) {
                continue;
            }
            let hash = read_file(root, Path::new(path), MAX_OBJECT_BYTES)
                .map(|b| {
                    state.remember(path, &b);
                    sha256_hex_lower(&b)
                })
                .unwrap_or_default();
            state.files.insert(
                path.into(),
                (a.parse().unwrap_or(0), d.parse().unwrap_or(0), hash),
            );
        }
    }
    if let Some(list) = git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    ) {
        for path in list.split('\0').filter(|s| safe_name(s)).take(128) {
            if let Some(bytes) = read_file(root, Path::new(path), MAX_OBJECT_BYTES) {
                let count = std::str::from_utf8(&bytes).map_or(0, |s| s.lines().count() as i64);
                state.remember(path, &bytes);
                state
                    .files
                    .insert(path.into(), (count, 0, sha256_hex_lower(&bytes)));
            }
        }
    }
    state
}
fn safe_name(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 300
        && !path.split('/').any(forbidden)
        && !["sk-", "bearer ", "password=", "token="]
            .iter()
            .any(|m| path.to_ascii_lowercase().contains(m))
}
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--no-optional-locks",
        ])
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() > 1024 * 1024 {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

pub(crate) fn changes(g: &ProjectGrant, before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let keys = before
        .files
        .keys()
        .chain(after.files.keys())
        .collect::<std::collections::BTreeSet<_>>();
    keys.into_iter()
        .filter(|k| before.files.get(*k) != after.files.get(*k))
        .take(24)
        .map(|k| {
            let (added,removed)=before.counts(after,k);
            let v=json!({"path":format!("/@at-project/{}/{k}",g.project_id),"added":added,"removed":removed});
            format!("change {v}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artifact_export_is_scoped_and_bounded() {
        let root = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
        let out = root.join(OUTBOX);
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("报告.md"), "报告内容").unwrap();
        assert_eq!(export(&root, "报告.md").unwrap(), "报告内容".as_bytes());
        for name in [
            ".env.md",
            "id_rsa.txt",
            "key.pem",
            "report.key",
            "hidden.md",
        ] {
            fs::write(
                out.join(name),
                if name == "hidden.md" {
                    "Bearer secret"
                } else {
                    "normal"
                },
            )
            .unwrap();
            assert!(export(&root, name).is_none());
        }
        fs::write(root.join("outside.md"), "x").unwrap();
        assert!(export(&root, "../outside.md").is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside.md"), out.join("link.md")).unwrap();
            assert!(export(&root, "link.md").is_none());
        }
        fs::File::create(out.join("large.md"))
            .unwrap()
            .set_len(MAX_OBJECT_BYTES + 1)
            .unwrap();
        assert!(export(&root, "large.md").is_none());
        assert_eq!(exports(&root).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn export_rejects_sensitive_names_and_content_independently() {
    let root = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
    let out = root.join(OUTBOX);
    fs::create_dir_all(&out).unwrap();
    for name in [
        "sk-SAMPLE.md",
        ".env.md",
        "credentials.md",
        "id_rsa.txt",
        "github_pat_dummy.txt",
    ] {
        fs::write(out.join(name), "normal").unwrap();
        assert!(export(&root, name).is_none(), "{name}");
    }
    for text in [
        "GITHUB_TOKEN=FIXTURE_TEST",
        "AWS_ACCESS_KEY_ID=LOCAL_TEST",
        r#"{"token":"demo"}"#,
        "report:/opt/work/lab",
        "report,/.config/lab",
        "DATABASE_URL=fixture-local",
        "/private/tmp/ATLINK_FIXTURE",
        r"\\?\C:\lab\ATLINK_FIXTURE",
        "C:/lab/file",
        "ghp_fixturedemo",
        "/opt/work/secret",
        r#"{"apiKey":"fixture"}"#,
    ] {
        fs::write(out.join("report.txt"), text).unwrap();
        assert!(export(&root, "report.txt").is_none());
    }
    fs::write(
        out.join("report.txt"),
        "完成 [说明](https://example.org/a)，1/2",
    )
    .unwrap();
    assert!(export(&root, "report.txt").is_some());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn review_files() {
    for name in [
        "config/prod.env",
        ".pypirc",
        ".htpasswd",
        "kubeconfig",
        "service-account.json",
        "glpat-123456.txt",
    ] {
        assert!(!safe_name(name), "{name}");
    }
    assert!(safe_name("Token-设计说明.md"));
    assert!(!forbidden("Token-设计说明.md"));
}
#[test]
fn review_export_secrets() {
    for bad in [
        "AKIAIOSFODNN7EXAMPLE",
        "glpat-123456",
        "xoxb-123456-789012-dummy",
        "AIzaSyD123456789",
        "eyJh.eyJi.sig",
        "postgres://admin:RealP4ss@db.internal:5432/app",
        "mysql://root:RealP4ss@127.0.0.1/prod",
        r#"{"auth":"abc"}"#,
    ] {
        assert!(sensitive(bad));
    }
}

#[test]
fn review_parallel_edits_and_exports() {
    let mut a = Snapshot::default();
    let mut b = Snapshot::default();
    a.remember("f", b"one\nold\nthree\n");
    b.remember("f", b"one\nnew\nthree\n");
    assert_eq!(a.counts(&b, "f"), (1, 1));
    let dir = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
    fs::create_dir_all(dir.join(OUTBOX)).unwrap();
    for i in 0..70 {
        fs::write(dir.join(OUTBOX).join(format!("report{i}.md")), "ok").unwrap();
    }
    assert_eq!(exports(&dir).len(), 70);
    fs::remove_dir_all(dir).unwrap();
}
