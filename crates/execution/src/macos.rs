//! macOS：仅限制会话私有资料，不改变厂商对项目、网络或普通工具的授权。
//! 使用独立参数传递路径，绝不将路径或用户输入插值到策略代码中。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use mesh_protocol::ProviderKind;
use tokio::process::Command;

use super::SessionScope;

mod native;

#[derive(Default)]
struct Policy {
    paths: Vec<PathBuf>,
    rules: String,
    pinned: BTreeSet<PathBuf>,
}

impl Policy {
    fn parameter(&mut self, path: &Path) -> String {
        self.paths.push(path.to_owned());
        format!("(param \"PATH{}\")", self.paths.len())
    }

    fn protect(&mut self, root: &Path, exceptions: &[&Path]) {
        // 固定受保护根的全部上级目录，防止子进程重命名或交换上级目录使 subpath 规则失效。
        for ancestor in root.ancestors().skip(1) {
            if ancestor.parent().is_some() {
                self.pinned.insert(ancestor.to_owned());
            }
        }
        let tree = format!("(subpath {})", self.parameter(root));
        let filter = if exceptions.is_empty() {
            tree
        } else {
            let mut filter = format!("(require-all {tree}");
            for allowed in exceptions {
                filter.push_str(&format!(
                    " (require-not (subpath {}))",
                    self.parameter(allowed)
                ));
            }
            format!("{filter})")
        };
        self.rules
            .push_str(&format!("(deny file-read* file-write* {filter})\n"));
        // Node 的 realpath 和 SQLite 会逐级 lstat；禁止祖先元数据会让 Cursor 静默降级为内存库。
        // 仅允许精确路径的元数据，不允许枚举目录，也不放开同级会话或文件的访问。
        let mut parents = BTreeSet::new();
        for path in exceptions {
            for parent in path.ancestors().skip(1).take_while(|p| p.starts_with(root)) {
                if !parents.insert(parent) {
                    continue;
                }
                let literal = self.parameter(parent);
                self.rules
                    .push_str(&format!("(allow file-read-metadata (literal {literal}))\n"));
            }
        }
    }

    fn protect_readonly_file(&mut self, root: &Path, allowed: Option<&Path>) {
        self.protect(root, &[]);
        if let Some(file) = allowed {
            for parent in file.ancestors().skip(1).take_while(|p| p.starts_with(root)) {
                let literal = self.parameter(parent);
                self.rules
                    .push_str(&format!("(allow file-read-metadata (literal {literal}))\n"));
            }
            let literal = self.parameter(file);
            self.rules.push_str(&format!(
                "(allow file-read-data file-read-metadata (literal {literal}))\n"
            ));
        }
    }

    fn command(mut self, bin: &Path) -> Command {
        let pinned = std::mem::take(&mut self.pinned);
        for ancestor in pinned {
            let literal = self.parameter(&ancestor);
            self.rules
                .push_str(&format!("(deny file-write-unlink (literal {literal}))\n"));
        }
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        for (i, path) in self.paths.into_iter().enumerate() {
            let mut arg = OsString::from(format!("PATH{}=", i + 1));
            arg.push(path);
            cmd.arg("-D").arg(arg);
        }
        cmd.arg("-p")
            .arg(format!("(version 1)\n(allow default)\n{}", self.rules))
            .arg(bin);
        cmd
    }
}

fn guard_native_path(home: &Path, actual: &Path) -> io::Result<()> {
    if home.starts_with(actual) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "原生历史目录不能指向 HOME 或其上级",
        ));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// 目录允许尚未创建；解析已存在的前缀以覆盖 /var 与 /private/var 等别名。
fn physical(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(err);
            };
            Ok(physical(parent)?.join(name))
        }
        result => result,
    }
}

fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(dir)?.is_dir() =>
        {
            Ok(())
        }
        other => other,
    }
}

/// 旧版的 Cursor 会话仍通过原始 ID 续聊，仅允许该线程。新建线程的整个存储根归当前会话。
fn cursor_profile(
    home: &Path,
    own: &Path,
    acp_sessions: &Path,
    external_id: Option<&str>,
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let original = home.join(".cursor");
    let profile = own.join("cursor");
    private_dir(&profile)?;
    let sessions = profile.join("acp-sessions");
    private_dir(&sessions)?;
    // 只复用显式配置，不复制账号凭据，不把全局历史库挂进工作区。
    native::config(
        &original,
        &profile,
        &[
            "cli-config.json",
            "acp-config.json",
            "mcp.json",
            "hooks.json",
            "rules",
            "skills",
            "agents",
            "plugins",
        ],
    )?;
    let mut permitted = None;
    if let Some(id) = external_id.filter(|id| valid_id(id)) {
        let legacy = acp_sessions.join(id);
        let target = sessions.join(id);
        if fs::symlink_metadata(&legacy).is_ok_and(|m| m.is_dir())
            && native::link(&legacy, &target)?
        {
            permitted = Some(legacy);
        }
    }
    Ok((profile, permitted))
}

pub(super) fn command(
    scope: &SessionScope,
    bin: &Path,
    cwd: &Path,
    agent: Option<(ProviderKind, Option<&str>)>,
) -> io::Result<Command> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无法定位 HOME"))?;
    let home = PathBuf::from(home).canonicalize()?;
    let data = scope.data_dir.canonicalize()?;
    let sessions = physical(&data.join("sessions"))?;
    let own = sessions.join(&scope.session_id);
    if fs::symlink_metadata(&own).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "会话目录不能是符号链接",
        ));
    }
    let cwd = cwd.canonicalize()?;
    let mut policy = Policy::default();
    let mut allow = vec![own.as_path()];
    // 无项目子会话可共享父会话的工作目录，但不获得其上级的交接文件或其他会话目录。
    if let Ok(relative) = cwd.strip_prefix(&sessions) {
        let mut components = relative.iter();
        if components.next().is_some()
            && components
                .next()
                .is_some_and(|d| d == "workspace" || d == "worktree")
        {
            allow.push(&cwd);
        }
    }
    if agent.is_some() {
        private_dir(&sessions)?;
        private_dir(&own)?;
    }
    policy.protect(&sessions, &allow);
    // 会话私有厂商目录仅对本会话对应厂商可见；托管命令与同会话其他厂商不得读写。
    for (kind, subdir) in [
        (ProviderKind::Cursor, "cursor"),
        (ProviderKind::Codex, "codex"),
        (ProviderKind::Claude, "claude"),
        (ProviderKind::Agy, "agy-home"),
    ] {
        if agent.map(|(provider, _)| provider) != Some(kind) {
            policy.protect(&own.join(subdir), &[]);
        }
    }
    for name in [
        "mesh.db",
        "mesh.db-shm",
        "mesh.db-wal",
        "mesh.db-journal",
        "server.json",
        "server.log",
        "server.log.1",
        "pairing.code",
        "secrets",
        "browser-profile",
        "background-tasks",
    ] {
        policy.protect(&physical(&data.join(name))?, &[]);
    }
    for (dir, file) in [
        ("bg-tokens", format!("{}.token", scope.session_id)),
        ("runtime", format!("team-{}.token", scope.session_id)),
    ] {
        let root = physical(&data.join(dir))?;
        let token = agent.map(|_| root.join(&file));
        policy.protect_readonly_file(&root, token.as_deref());
    }
    let default_data = physical(&home.join(".meshagent"))?;
    if data != default_data {
        let allow_data: Vec<_> = data
            .starts_with(&default_data)
            .then_some(data.as_path())
            .into_iter()
            .collect();
        policy.protect(&default_data, &allow_data);
    }
    let cursor_acp = physical(&home.join(".cursor/acp-sessions"))?;
    guard_native_path(&home, &cursor_acp)?;
    let (cursor, legacy) = if let Some((ProviderKind::Cursor, id)) = agent {
        let (profile, legacy) = cursor_profile(&home, &own, &cursor_acp, id)?;
        (Some(profile), legacy)
    } else {
        (None, None)
    };
    let allowed: Vec<_> = legacy.as_deref().into_iter().collect();
    policy.protect(&cursor_acp, &allowed);
    for path in [".cursor/chats", ".cursor/projects"] {
        let target = physical(&home.join(path))?;
        guard_native_path(&home, &target)?;
        policy.protect(&target, &[]);
    }
    let env = native::configure(&mut policy, &home, &own, agent)?;
    let mut cmd = policy.command(bin);
    cmd.envs(env);
    if let Some(dir) = cursor {
        cmd.env("CURSOR_CONFIG_DIR", &dir)
            .env("CURSOR_DATA_DIR", dir);
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_pins_protected_ancestors_without_duplicates_or_root() {
        let mut policy = Policy::default();
        policy.protect(Path::new("/private/tmp/hub/sessions/a/codex"), &[]);
        policy.protect(Path::new("/private/tmp/hub/mesh.db"), &[]);
        let cmd = policy.command(Path::new("/bin/sh"));
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let profile = args
            .windows(2)
            .find(|w| w[0] == "-p")
            .map(|w| w[1].as_str())
            .unwrap_or("");
        let unlink_rules: Vec<_> = profile
            .lines()
            .filter(|line| line.starts_with("(deny file-write-unlink "))
            .collect();
        // /private, /private/tmp, /private/tmp/hub, /private/tmp/hub/sessions, /private/tmp/hub/sessions/a
        assert_eq!(unlink_rules.len(), 5, "上级目录固定规则应去重且不含 /");
        assert!(!args.iter().any(|a| a.ends_with("=/")));
    }

    #[test]
    fn native_root_guard_rejects_home_and_its_ancestors() {
        let home = Path::new("/Users/tester");
        assert!(guard_native_path(home, Path::new("/")).is_err());
        assert!(guard_native_path(home, Path::new("/Users")).is_err());
        assert!(guard_native_path(home, home).is_err());
        assert!(guard_native_path(home, Path::new("/Users/tester/.cursor/chats")).is_ok());
        assert!(guard_native_path(home, Path::new("/Volumes/ext/history")).is_ok());
    }
}
