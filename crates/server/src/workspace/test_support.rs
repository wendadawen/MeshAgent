//! 工作区测试共用夹具：RAII 临时目录守卫与同步 Git 建库/提交辅助。

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use uuid::Uuid;

pub(crate) struct TestDir(PathBuf);

impl TestDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mesh-{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("创建测试独立临时目录失败");
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("运行 git 失败");
    assert!(
        out.status.success(),
        "git {:?} 失败: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 仅提交已暂存更改（适合手工 `git add` 精确路径的场景）。
pub(crate) fn git_commit_staged(dir: &Path, msg: &str) {
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            msg,
        ],
    );
}

/// 暂存全部改动并提交。
pub(crate) fn git_commit(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git_commit_staged(dir, msg);
}

/// 创建带初始 `README.md` 提交的临时 Git 仓库（`branch` 为 `Some` 时指定初始分支名）。
pub(crate) fn init_git_repo(prefix: &str, branch: Option<&str>) -> TestDir {
    let dir = TestDir::new(prefix);
    match branch {
        Some(b) => git(dir.path(), &["init", "-b", b]),
        None => git(dir.path(), &["init"]),
    }
    std::fs::write(dir.join("README.md"), "hello\n").expect("写入 README.md 失败");
    git_commit(dir.path(), "init");
    dir
}
