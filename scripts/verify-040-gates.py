"""在独立源码副本内逐项撤除安全守卫。编译失败、空匹配或意外通过均判为门禁无效。"""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from urllib.parse import urlparse

ROOT = Path(__file__).resolve().parents[1]
CASES = [
    ("atlink-core", "wire/preview.rs", "contains_local_path(word) &&", "false &&", "preview_signs_all_fields_and_hides_secrets"),
    ("atlink-core", "wire/preview.rs", "self.risk_level,", '"fixed",', "preview_signs_all_fields_and_hides_secrets"),
    ("atlink-cli", "host_features/away.rs", 'g.access_mode != "ask"', "false", "readonly_and_live_revocation"),
    ("atlink-cli", "host_features/memory.rs", ".filter(|g| g.allow_remote_memory)", ".filter(|_| true)", "default_deny_and_memory_revision"),
    ("ailiao-hub", "store/attachments.rs", " WHERE object_id = $1 AND NOT pending_artifact", " WHERE object_id = $1", "attachment_upload_retrieval_and_destruction"),
]


def copy_tree(tmp, name):
    src = ROOT.parent / name
    dest = tmp / name
    dest.mkdir()
    for f in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
        shutil.copy2(src / f, dest / f)
    for d in ("crates", "spec") if name == "atlink" else ("crates", "migrations", "mo-migrations"):
        shutil.copytree(src / d, dest / d, symlinks=True)
    if os.getenv("ATLINK_CLONE_TARGET") == "1":
        subprocess.run(["cp", "-cR", src / "target", dest / "target"], check=True)


def gate(tmp, package, file, original, mutant, test):
    repo = tmp / ("ailiao" if package == "ailiao-hub" else "atlink")
    path = repo / "crates" / package.removeprefix("ailiao-") / "src" / file
    source = path.read_text()
    if source.count(original) != 1:
        raise RuntimeError(f"找不到唯一变异点 {file}")
    args = ["cargo", "test", "--locked", "--offline", "-p", package]
    args += ["--test", "attachments_pg"] if package == "ailiao-hub" else ["--lib"]
    try:
        for red in (False, True):
            if red:
                path.write_text(source.replace(original, mutant))
            result = subprocess.run(args + [test], cwd=repo, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, text=True)
            expected = "0 passed; 1 failed" if red else "1 passed; 0 failed"
            if (result.returncode != 0) != red or expected not in result.stdout or test not in result.stdout:
                raise RuntimeError(result.stdout[-3000:])
        print("已验证", file, test, flush=True)
    finally:
        path.write_text(source)


def main():
    url = urlparse(os.environ["TEST_DATABASE_URL"])
    if url.hostname != "127.0.0.1" or url.path != "/isolated":
        raise RuntimeError("需要本机专用临时库 isolated")
    for name in ("DATABASE_URL", "TEST_MO_DATABASE_URL", "CLAT_TEST_BINARY", "CARGO_TARGET_DIR"):
        os.environ.pop(name, None)
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        os.environ.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
        os.environ.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
        for variable in ("HOME", "ATLINK_STATE_DIR"):
            (tmp / variable).mkdir(mode=0o700)
            os.environ[variable] = str(tmp / variable)
        for name in ("atlink", "ailiao"):
            copy_tree(tmp, name)
        for case in CASES:
            gate(tmp, *case)


if __name__ == "__main__":
    main()
