//! 厂商配置与会话存储共用目录时，把存储迁至 Hub 会话下，仅挂回显式配置和已归属的旧线程。
//! 私有目录只是为了让 CLI 正常建库，真正的读写边界仍由同一份 Seatbelt 策略实施。

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use mesh_protocol::ProviderKind;

use super::{Policy, is_symlink_loop, physical, private_dir, protect_symlinks, valid_id};

const CODEX: &[&str] = &[
    "auth.json",
    "config.toml",
    "AGENTS.md",
    "AGENTS.override.md",
    "rules",
    "skills",
    "agents",
    "plugins",
    "hooks.json",
    "prompts",
    "bin",
    "installation_id",
];
const CLAUDE: &[&str] = &[
    ".credentials.json",
    "settings.json",
    "settings.local.json",
    "CLAUDE.md",
    "rules",
    "skills",
    "agents",
    "commands",
    "plugins",
    "hooks",
    "output-styles",
    "local",
    "bin",
];
const AGY: &[&str] = &[
    "settings.json",
    "mcp_config.json",
    "mcp_oauth_tokens.json",
    "installation_id",
    "auth.json",
    "credentials.json",
    "antigravity-oauth-token",
    "antigravity-keyring-unavailable",
    "rules",
    "skills",
    "plugins",
    "workflows",
    "bin",
];

/// 不覆盖本地已落盘的记录。尤其不能跟随上轮工具放入私有目录的链接写入其他会话。
fn link(source: &Path, dest: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            symlink(source, dest)?;
            Ok(true)
        }
        Ok(meta) => Ok(meta.is_symlink() && fs::read_link(dest)? == source),
        Err(e) => Err(e),
    }
}

fn config(original: &Path, profile: &Path, names: &[&str]) -> io::Result<()> {
    for name in names {
        let source = original.join(name);
        if source.try_exists()? {
            link(&source, &profile.join(name))?;
        }
    }
    Ok(())
}

/// 只在固定深度发现旧记录，不跟随项目、日期目录或记录本身的符号链接。
fn entries(dir: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries).into_iter().flatten()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
        Err(e) => Err(e),
    }
}

fn rollout(dir: &Path, id: &str, depth: usize) -> io::Result<Option<PathBuf>> {
    for entry in entries(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if depth > 0 {
            let digits = if depth == 3 { 4 } else { 2 };
            if name.len() == digits
                && name.bytes().all(|b| b.is_ascii_digit())
                && entry.file_type()?.is_dir()
                && let Some(path) = rollout(&entry.path(), id, depth - 1)?
            {
                return Ok(Some(path));
            }
        } else if name.starts_with("rollout-")
            && name
                .get("rollout-YYYY-MM-DDTHH-MM-SS-".len()..)
                .and_then(|s| s.strip_suffix(".jsonl"))
                == Some(id)
            && entry.file_type()?.is_file()
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn legacy_paths(root: &Path, kind: ProviderKind, id: &str) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    match kind {
        ProviderKind::Codex => {
            // 活跃记录按年/月/日分层，归档目录则直接放 rollout 文件。
            for (name, depth) in [("sessions", 3), ("archived_sessions", 0)] {
                if let Some(path) = rollout(&root.join(name), id, depth)? {
                    files.push(path);
                    break;
                }
            }
        }
        ProviderKind::Claude => {
            // 原项目名由 CLI 编码，不能依据本轮 cwd 猜测（项目可移动、重命名）。
            for entry in entries(&root.join("projects"))? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    let file = entry.path().join(format!("{id}.jsonl"));
                    if fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
                        files.push(file);
                        files.push(entry.path().join(id));
                        break;
                    }
                }
            }
        }
        ProviderKind::Agy => {
            files.push(root.join("conversations").join(format!("{id}.pb")));
            files.push(root.join("conversations").join(id));
            files.push(root.join("brain").join(id));
        }
        _ => {}
    }
    Ok(files)
}

fn mount_legacy(root: &Path, profile: &Path, source: &Path) -> io::Result<bool> {
    if !fs::symlink_metadata(source).is_ok_and(|m| m.is_file() || m.is_dir()) {
        return Ok(false);
    }
    let relative = source.strip_prefix(root).map_err(io::Error::other)?;
    let dest = profile.join(relative);
    let mut parent = profile.to_owned();
    if let Some(dirs) = relative.parent() {
        for part in dirs {
            parent.push(part);
            private_dir(&parent)?;
        }
    }
    link(source, &dest)
}

pub(super) fn configure(
    policy: &mut Policy,
    home: &Path,
    own: &Path,
    guards: &[&Path],
    agent: Option<(ProviderKind, Option<&str>)>,
) -> io::Result<Vec<(&'static str, PathBuf)>> {
    let mut env = Vec::new();
    let mut seen_symlinks = BTreeSet::new();
    for (kind, path, names, nested) in [
        (
            ProviderKind::Codex,
            ".codex",
            CODEX,
            &[("sessions", 4usize), ("archived_sessions", 1)][..],
        ),
        (
            ProviderKind::Claude,
            ".claude",
            CLAUDE,
            &[("projects", 2)][..],
        ),
        (
            ProviderKind::Agy,
            ".gemini/antigravity-cli",
            AGY,
            &[("conversations", 1), ("brain", 1)][..],
        ),
    ] {
        let root = physical(&home.join(path))?;
        let mut allowed: Vec<_> = names.iter().map(|n| root.join(n)).collect();
        if let Some((_, id)) = agent.filter(|(provider, _)| *provider == kind) {
            let profile = match kind {
                ProviderKind::Codex => {
                    let dir = own.join("codex");
                    private_dir(&dir)?;
                    env.push(("CODEX_HOME", dir.clone()));
                    env.push(("CODEX_SQLITE_HOME", dir.clone()));
                    dir
                }
                ProviderKind::Claude => {
                    let dir = own.join("claude");
                    private_dir(&dir)?;
                    config(home, &dir, &[".claude.json"])?;
                    env.push(("CLAUDE_CONFIG_DIR", dir.clone()));
                    // 默认钥匙串服务不带目录哈希；指定 ~/.claude 也会生成不同的哈希。
                    env.push(("CLAUDE_SECURESTORAGE_CONFIG_DIR", PathBuf::new()));
                    dir
                }
                ProviderKind::Agy => {
                    // agy acp 不按 AGY_CONFIG_DIR 定位会话，实际以 HOME/.gemini 为根。
                    let dir = own.join("agy-home");
                    private_dir(&dir)?;
                    let gemini = dir.join(".gemini");
                    private_dir(&gemini)?;
                    config(
                        &home.join(".gemini"),
                        &gemini,
                        &[
                            "config",
                            "GEMINI.md",
                            "settings.json",
                            "oauth_creds.json",
                            "skills",
                        ],
                    )?;
                    let cli = gemini.join("antigravity-cli");
                    private_dir(&cli)?;
                    env.push(("HOME", dir));
                    cli
                }
                _ => continue,
            };
            config(&root, &profile, names)?;
            if let Some(id) = id.filter(|id| valid_id(id)) {
                for source in legacy_paths(&root, kind, id)? {
                    if mount_legacy(&root, &profile, &source)? {
                        allowed.push(source);
                    }
                }
            }
        }
        // 默认封闭整个根，包含新版本数据库、WAL、索引与日志，不按版本猜文件名。
        policy.protect(
            &root,
            &allowed.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
        );
        // 外部模型目录在 Codex 配置中使用绝对路径；仅开放精确文件的只读权限，不放开配置根或其他 JSON。
        let codex_catalog =
            kind == ProviderKind::Codex && agent.is_some_and(|(provider, _)| provider == kind);
        if codex_catalog {
            let catalog = policy.parameter(&root.join("cc-switch-model-catalog.json"));
            policy.rules.push_str(&format!(
                "(allow file-read-data file-read-metadata (literal {catalog}))\n"
            ));
        }
        // 兼容用户将任意历史目录或数据库移到外置卷后再软链回来，不靠硬编码文件名猜测。
        for entry in entries(&root)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|n| {
                names.contains(&n) || (codex_catalog && n == "cc-switch-model-catalog.json")
            }) {
                continue;
            }
            if !entry.file_type()?.is_symlink() {
                continue;
            }
            let dir = entry.path();
            let actual = match physical(&dir) {
                Ok(actual) => actual,
                Err(e) if is_symlink_loop(&e) => continue,
                Err(e) => return Err(e),
            };
            if actual == dir
                || actual.starts_with(&root)
                || guards.iter().any(|g| g.starts_with(&actual))
                || !seen_symlinks.insert(actual.clone())
            {
                continue;
            }
            let mapped: Vec<_> = allowed
                .iter()
                .filter_map(|path| path.strip_prefix(&dir).ok())
                .map(|suffix| actual.join(suffix))
                .collect();
            policy.protect(
                &actual,
                &mapped.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
            );
        }
        // 同步扫描嵌套历史目录中的外置符号链接（如 projects/-ext、sessions/2025）。
        for &(subdir, depth) in nested {
            let dir = root.join(subdir);
            let actual = match physical(&dir) {
                Ok(actual) => actual,
                Err(e) if is_symlink_loop(&e) => continue,
                Err(e) => return Err(e),
            };
            let mapped: Vec<_> = if actual == dir {
                allowed.clone()
            } else {
                allowed
                    .iter()
                    .filter_map(|path| path.strip_prefix(&dir).ok())
                    .map(|suffix| actual.join(suffix))
                    .collect()
            };
            let base = if actual == dir { &root } else { &actual };
            protect_symlinks(
                policy,
                base,
                &actual,
                depth,
                &mapped,
                guards,
                &mut seen_symlinks,
            )?;
        }
    }
    policy.protect(&physical(&home.join(".gemini/history"))?, &[]);
    for product in ["antigravity", "antigravity-ide"] {
        let root = home.join(".gemini").join(product);
        for path in [
            "conversations",
            "brain",
            "history.jsonl",
            "conversation_summaries.db",
            "conversation_summaries.db-wal",
            "conversation_summaries.db-shm",
            "conversation_summaries.db-journal",
        ] {
            let target = physical(&root.join(path))?;
            policy.protect(&target, &[]);
            if matches!(path, "conversations" | "brain") {
                protect_symlinks(policy, &target, &target, 1, &[], guards, &mut seen_symlinks)?;
            }
        }
    }
    Ok(env)
}
