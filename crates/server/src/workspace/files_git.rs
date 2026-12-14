//! 目录树 Git 状态与 `.gitignore` 标注：为 `list_files` 结果补充文件变更标、目录冒泡状态与忽略降噪标记。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::time::Duration;

use mesh_protocol::FileEntry;

use crate::workspace::git::{resolve_repo_root, run_git_io};
use crate::workspace::git_diff_filter::is_repo_path_sensitive;

const GIT_TREE_TIMEOUT: Duration = Duration::from_secs(5);

fn to_slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn join_repo_rel(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_owned()
    } else if rel.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}/{rel}")
    }
}

/// 状态优先级：冲突(C) > 删除(D) > 修改(M) > 重命名(R) > 新增(A) > 未跟踪(U)。
fn status_priority(code: &str) -> u8 {
    match code {
        "C" => 6,
        "D" => 5,
        "M" => 4,
        "R" => 3,
        "A" => 2,
        "U" => 1,
        _ => 0,
    }
}

fn merge_status(slot: &mut Option<String>, candidate: &str) {
    let keep = slot
        .as_deref()
        .is_some_and(|cur| status_priority(cur) >= status_priority(candidate));
    if !keep {
        *slot = Some(candidate.to_owned());
    }
}

fn classify_xy(x: char, y: char) -> Option<(&'static str, bool)> {
    if x == '?' && y == '?' {
        return Some(("U", false));
    }
    if x == '!' && y == '!' {
        return None;
    }
    let is_conflict = matches!((x, y), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D'));
    if is_conflict {
        return Some(("C", false));
    }
    let map_code = |ch: char| -> Option<&'static str> {
        match ch {
            'M' | 'T' => Some("M"),
            'A' => Some("A"),
            'D' => Some("D"),
            'R' | 'C' => Some("R"),
            _ => None,
        }
    };
    if y != ' ' {
        return map_code(y).map(|code| (code, false));
    }
    if x != ' ' {
        return map_code(x).map(|code| (code, true));
    }
    None
}

/// 为当前目录直属条目补充 Git 状态、目录冒泡与忽略标记（非 Git 仓库或 Git 异常时静默降级，不阻断浏览）。
pub(super) async fn annotate_entries(
    canon_root: &Path,
    target: &Path,
    data_dir: &Path,
    entries: &mut [FileEntry],
) {
    if entries.is_empty() {
        return;
    }
    let Ok(Some(repo_root)) = resolve_repo_root(target).await else {
        return;
    };
    let canon_repo = tokio::fs::canonicalize(&repo_root)
        .await
        .unwrap_or(repo_root);
    let (Ok(cwd_strip), Ok(target_strip)) = (
        canon_root.strip_prefix(&canon_repo),
        target.strip_prefix(&canon_repo),
    ) else {
        return;
    };
    let cwd_prefix = to_slash_path(cwd_strip);
    let target_repo_rel = to_slash_path(target_strip);

    let mut status_args: Vec<&str> = vec![
        "--literal-pathspecs",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=normal",
    ];
    if !target_repo_rel.is_empty() {
        status_args.push("--");
        status_args.push(&target_repo_rel);
    }

    // 仅为当前目录可见条目批量检查 .gitignore，目录项追加尾部斜杠以兼容含尾斜杠规则。
    let mut ignore_stdin = Vec::new();
    for entry in entries.iter() {
        let repo_rel = join_repo_rel(&cwd_prefix, &entry.path);
        ignore_stdin.extend_from_slice(repo_rel.as_bytes());
        if entry.is_dir {
            ignore_stdin.push(b'/');
        }
        ignore_stdin.push(0);
    }

    let (status_res, ignore_res) = tokio::join!(
        run_git_io(&canon_repo, &status_args, None, GIT_TREE_TIMEOUT),
        run_git_io(
            &canon_repo,
            &["check-ignore", "-z", "--stdin"],
            Some(&ignore_stdin),
            GIT_TREE_TIMEOUT,
        ),
    );

    let mut ignored_set: HashSet<String> = HashSet::new();
    if let Ok(out) = ignore_res
        && !out.truncated
        && !out.stdout.is_empty()
    {
        for raw in out.stdout.split('\0') {
            let trimmed = raw.trim_end_matches('/');
            if !trimmed.is_empty() {
                ignored_set.insert(trimmed.to_owned());
            }
        }
    }

    let mut by_name: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    for (idx, entry) in entries.iter_mut().enumerate() {
        let repo_rel = join_repo_rel(&cwd_prefix, &entry.path);
        if ignored_set.contains(&repo_rel) {
            entry.git_ignored = true;
        }
        by_name.insert(entry.name.clone(), idx);
    }

    let Ok(status_out) = status_res else {
        return;
    };
    if !status_out.ok || status_out.truncated {
        return;
    }

    let target_prefix = if target_repo_rel.is_empty() {
        String::new()
    } else {
        format!("{target_repo_rel}/")
    };
    let mut target_inside_untracked = false;

    let mut iter = status_out.stdout.split('\0');
    while let Some(rec) = iter.next() {
        if rec.len() < 4 {
            continue;
        }
        let bytes = rec.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let raw_path = &rec[3..];
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            iter.next()
        } else {
            None
        };
        let is_trailing_dir = raw_path.ends_with('/');
        let clean = raw_path.trim_end_matches('/');
        if clean.is_empty()
            || is_repo_path_sensitive(&canon_repo, data_dir, clean)
            || orig_path.is_some_and(|orig| is_repo_path_sensitive(&canon_repo, data_dir, orig))
        {
            continue;
        }
        let Some((code, staged_only)) = classify_xy(x, y) else {
            continue;
        };

        if x == '?'
            && y == '?'
            && is_trailing_dir
            && (clean == target_repo_rel
                || (!target_repo_rel.is_empty()
                    && target_repo_rel.starts_with(&format!("{clean}/"))))
        {
            target_inside_untracked = true;
            continue;
        }

        let Some(rest) = clean.strip_prefix(&target_prefix) else {
            continue;
        };
        if let Some((child_dir, _)) = rest.split_once('/') {
            if let Some(&idx) = by_name.get(child_dir)
                && entries[idx].is_dir
            {
                merge_status(&mut entries[idx].git_status, code);
            }
        } else if let Some(&idx) = by_name.get(rest) {
            let entry = &mut entries[idx];
            merge_status(&mut entry.git_status, code);
            if !entry.is_dir {
                entry.git_staged = staged_only;
            }
        }
    }

    if target_inside_untracked {
        for entry in entries.iter_mut() {
            if entry.git_ignored || entry.git_status.is_some() {
                continue;
            }
            let repo_rel = join_repo_rel(&cwd_prefix, &entry.path);
            if !is_repo_path_sensitive(&canon_repo, data_dir, &repo_rel) {
                entry.git_status = Some("U".into());
            }
        }
    }

    if !cwd_prefix.is_empty() {
        for entry in entries.iter_mut() {
            if !entry.is_dir && entry.git_status.is_some() {
                entry.git_path = Some(join_repo_rel(&cwd_prefix, &entry.path));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;

    use crate::workspace::files::LocalFileSystem;
    use crate::workspace::traits::FileSystem;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("创建临时目录");
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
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

    #[tokio::test]
    async fn annotates_file_status_folder_bubble_ignore_untracked_dir_and_subdir_path() {
        let tmp = TempDir::new("mesh-files-git");
        let repo = tmp.path().join("repo");
        let sub = repo.join("sub");
        let nested = sub.join("src");
        let ignored_dir = sub.join("ignored_out");
        let untracked_dir = sub.join("new_mod");
        std::fs::create_dir_all(&nested).expect("创建 src");
        std::fs::create_dir_all(&ignored_dir).expect("创建 ignored_out");
        std::fs::create_dir_all(&untracked_dir).expect("创建 new_mod");

        git(&repo, &["init"]);
        std::fs::write(repo.join(".gitignore"), "ignored_out/\n*.log\n").expect("写 gitignore");
        std::fs::write(nested.join("lib.rs"), "pub fn a() {}\n").expect("写 lib.rs");
        std::fs::write(sub.join("staged.txt"), "v1\n").expect("写 staged.txt");
        std::fs::write(sub.join("clean.txt"), "ok\n").expect("写 clean.txt");
        std::fs::write(sub.join(".env"), "SECRET=1\n").expect("写 .env");
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "init",
            ],
        );

        // 构造修改、仅暂存修改、未跟踪目录（含被忽略日志）、被忽略目录及敏感文件修改
        std::fs::write(nested.join("lib.rs"), "pub fn a() { 1 }\n").expect("改 lib.rs");
        std::fs::write(sub.join("staged.txt"), "v2\n").expect("改 staged.txt");
        git(&repo, &["add", "sub/staged.txt"]);
        std::fs::write(untracked_dir.join("mod.rs"), "pub mod x;\n").expect("写 mod.rs");
        std::fs::write(untracked_dir.join("debug.log"), "noise\n").expect("写 debug.log");
        std::fs::write(ignored_dir.join("a.bin"), "bin\n").expect("写 a.bin");
        std::fs::write(sub.join(".env"), "SECRET=2\n").expect("改 .env");

        let fs = LocalFileSystem::with_data_dir(tmp.path().join("hub_data"));

        // 1) 在仓库子目录 sub 根下列表：检查目录冒泡、仅暂存、子目录 git_path、忽略与敏感隔离
        let root_entries = fs.list_files(&sub, None).await.expect("列出 sub 根目录");
        let by_name = |name: &str| {
            root_entries
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("缺少条目 {name}"))
        };

        let src_dir = by_name("src");
        assert!(src_dir.is_dir);
        assert_eq!(src_dir.git_status.as_deref(), Some("M"));
        assert!(!src_dir.git_ignored);

        let new_mod = by_name("new_mod");
        assert_eq!(new_mod.git_status.as_deref(), Some("U"));

        let ign = by_name("ignored_out");
        assert!(ign.git_ignored);
        assert_eq!(ign.git_status, None);

        let staged = by_name("staged.txt");
        assert_eq!(staged.git_status.as_deref(), Some("M"));
        assert!(staged.git_staged);
        assert_eq!(staged.git_path.as_deref(), Some("sub/staged.txt"));

        let clean = by_name("clean.txt");
        assert_eq!(clean.git_status, None);
        assert!(!clean.git_ignored);
        assert_eq!(clean.git_path, None);

        // 敏感 .env 绝不暴露脏状态或 git_path
        let env_file = by_name(".env");
        assert_eq!(env_file.git_status, None);
        assert_eq!(env_file.git_path, None);

        // 2) 展开未跟踪目录 new_mod：内部非忽略文件继承 U，忽略日志置灰且不标 U
        let new_mod_entries = fs
            .list_files(&sub, Some("new_mod"))
            .await
            .expect("列出 new_mod");
        let mod_rs = new_mod_entries
            .iter()
            .find(|e| e.name == "mod.rs")
            .expect("mod.rs");
        assert_eq!(mod_rs.git_status.as_deref(), Some("U"));
        assert_eq!(mod_rs.git_path.as_deref(), Some("sub/new_mod/mod.rs"));
        let debug_log = new_mod_entries
            .iter()
            .find(|e| e.name == "debug.log")
            .expect("debug.log");
        assert!(debug_log.git_ignored);
        assert_eq!(debug_log.git_status, None);
    }
}
