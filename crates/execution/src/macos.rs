//! macOS：仅限制会话私有资料，不改变厂商对项目、网络或普通工具的授权。
//! 使用独立参数传递路径，绝不将路径或用户输入插值到策略代码中。

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Component, Path, PathBuf};

use mesh_protocol::ProviderKind;
use tokio::process::Command;

use super::SessionScope;

mod native;

#[derive(Default)]
struct Policy {
    paths: Vec<PathBuf>,
    rules: String,
}

impl Policy {
    fn parameter(&mut self, path: &Path) -> String {
        self.paths.push(path.to_owned());
        format!("(param \"PATH{}\")", self.paths.len())
    }

    fn protect(&mut self, root: &Path, exceptions: &[&Path]) {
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

    fn command(self, bin: &Path) -> Command {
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

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn join_clean(mut base: PathBuf, rel: &Path) -> PathBuf {
    for comp in rel.components() {
        match comp {
            Component::Prefix(p) => base.push(p.as_os_str()),
            Component::RootDir => base = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                base.pop();
            }
            Component::Normal(part) => base.push(part),
        }
    }
    base
}

/// 目录允许尚未创建；解析已存在的前缀与悬空符号链接，以覆盖 /var 与 /private/var 等别名。
fn physical(path: &Path) -> io::Result<PathBuf> {
    physical_depth(path, 32)
}

fn physical_depth(path: &Path, depth: usize) -> io::Result<PathBuf> {
    if depth == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "符号链接层级过深",
        ));
    }
    match path.canonicalize() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
                let link = fs::read_link(path)?;
                let target = if link.is_absolute() {
                    join_clean(PathBuf::new(), &link)
                } else {
                    let parent = match path.parent() {
                        Some(parent) if !parent.as_os_str().is_empty() => {
                            physical_depth(parent, depth - 1)?
                        }
                        _ => PathBuf::new(),
                    };
                    join_clean(parent, &link)
                };
                return physical_depth(&target, depth - 1);
            }
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(err);
            };
            Ok(physical_depth(parent, depth - 1)?.join(name))
        }
        result => result,
    }
}

fn is_symlink_loop(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::InvalidInput
        || err.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32)
}

/// 递归封锁受保护目录内指向外部的符号链接（含悬空链接），避免绕过根目录 subpath 规则。
fn protect_symlinks(
    policy: &mut Policy,
    root: &Path,
    dir: &Path,
    depth: usize,
    allowed: &[PathBuf],
    guards: &[&Path],
    seen: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            let actual = match physical(&path) {
                Ok(actual) => actual,
                Err(e) if is_symlink_loop(&e) => continue,
                Err(e) => return Err(e),
            };
            if actual == path
                || actual.starts_with(root)
                || guards.iter().any(|g| g.starts_with(&actual))
                || !seen.insert(actual.clone())
            {
                continue;
            }
            let mapped: Vec<_> = allowed
                .iter()
                .filter_map(|p| p.strip_prefix(&path).ok())
                .map(|suffix| actual.join(suffix))
                .collect();
            policy.protect(
                &actual,
                &mapped.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
            );
        } else if depth > 1 && file_type.is_dir() {
            protect_symlinks(policy, root, &path, depth - 1, allowed, guards, seen)?;
        }
    }
    Ok(())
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
    external_id: Option<&str>,
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let original = home.join(".cursor");
    let profile = own.join("cursor");
    private_dir(&profile)?;
    let sessions = profile.join("acp-sessions");
    private_dir(&sessions)?;
    // 只复用显式配置，不复制账号凭据，不把全局历史库挂进工作区。
    for name in [
        "cli-config.json",
        "acp-config.json",
        "mcp.json",
        "hooks.json",
        "rules",
        "skills",
        "agents",
        "plugins",
    ] {
        let source = original.join(name);
        let dest = profile.join(name);
        if source.try_exists()?
            && fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            symlink(source, dest)?;
        }
    }
    let mut permitted = None;
    if let Some(id) = external_id.filter(|id| valid_id(id)) {
        let legacy = physical(&original.join("acp-sessions"))?.join(id);
        let target = sessions.join(id);
        if fs::symlink_metadata(&legacy).is_ok_and(|m| m.is_dir()) {
            match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    symlink(&legacy, &target)?;
                    permitted = Some(legacy);
                }
                Ok(meta) if meta.is_symlink() && fs::read_link(&target)? == legacy => {
                    permitted = Some(legacy)
                }
                Err(e) => return Err(e),
                _ => {}
            }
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
        "server.log",
        "server.log.1",
        "pairing.code",
        "secrets",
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
    let (cursor, legacy) = if let Some((ProviderKind::Cursor, id)) = agent {
        let (profile, legacy) = cursor_profile(&home, &own, id)?;
        (Some(profile), legacy)
    } else {
        (None, None)
    };
    let guards = [home.as_path(), data.as_path(), cwd.as_path(), own.as_path()];
    let mut seen_symlinks = BTreeSet::new();
    let cursor_acp = physical(&home.join(".cursor/acp-sessions"))?;
    let allowed: Vec<_> = legacy.as_deref().into_iter().collect();
    policy.protect(&cursor_acp, &allowed);
    let cursor_allowed: Vec<_> = legacy.into_iter().collect();
    protect_symlinks(
        &mut policy,
        &cursor_acp,
        &cursor_acp,
        1,
        &cursor_allowed,
        &guards,
        &mut seen_symlinks,
    )?;
    for path in [".cursor/chats", ".cursor/projects"] {
        let root = physical(&home.join(path))?;
        policy.protect(&root, &[]);
        protect_symlinks(
            &mut policy,
            &root,
            &root,
            1,
            &[],
            &guards,
            &mut seen_symlinks,
        )?;
    }
    let env = native::configure(&mut policy, &home, &own, &guards, agent)?;
    let mut cmd = policy.command(bin);
    cmd.envs(env);
    if let Some(dir) = cursor {
        cmd.env("CURSOR_CONFIG_DIR", &dir)
            .env("CURSOR_DATA_DIR", dir);
    }
    Ok(cmd)
}
