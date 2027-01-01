//! 目录树 Git 状态与 `.gitignore` 标注：为 `list_files` 结果补充文件变更标、目录冒泡状态与忽略降噪标记。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use mesh_protocol::{FileContent, FileEntry};

use crate::workspace::git::{
    repo_relative_prefix_async, resolve_repo_root_with_timeout, run_git_io,
};
use crate::workspace::git_diff_filter::{parse_porcelain_z, with_repo_paths};
use crate::workspace::traits::WorkspaceError;

const GIT_TREE_TIMEOUT: Duration = Duration::from_secs(5);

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
    mut entries: Vec<FileEntry>,
) -> Result<Vec<FileEntry>, WorkspaceError> {
    if entries.is_empty() {
        return Ok(entries);
    }
    let Ok(Some(repo_root)) = resolve_repo_root_with_timeout(target, GIT_TREE_TIMEOUT).await else {
        return Ok(entries);
    };
    let Some((canon_repo, target_repo_rel)) = repo_relative_prefix_async(&repo_root, target).await
    else {
        return Ok(entries);
    };
    // 子目录和软链别名可有不同的 Git 路径，子模块或多仓库父目录则不能跨仓下发。
    let emit_git_path = canon_root.starts_with(&canon_repo);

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
        let repo_rel = join_repo_rel(&target_repo_rel, &entry.name);
        ignore_stdin.extend_from_slice(repo_rel.as_bytes());
        if entry.is_dir {
            ignore_stdin.push(b'/');
        }
        ignore_stdin.push(0);
    }

    let (status_res, ignore_res, nested_untracked_res) = tokio::join!(
        run_git_io(&canon_repo, &status_args, None, GIT_TREE_TIMEOUT),
        run_git_io(
            &canon_repo,
            &["check-ignore", "-z", "--stdin"],
            Some(&ignore_stdin),
            GIT_TREE_TIMEOUT,
        ),
        async {
            if target_repo_rel.is_empty() {
                return None;
            }
            Some(
                run_git_io(
                    &canon_repo,
                    &[
                        "--literal-pathspecs",
                        "ls-files",
                        "--others",
                        "--exclude-standard",
                        "--directory",
                        "-z",
                        "--",
                        &target_repo_rel,
                    ],
                    None,
                    GIT_TREE_TIMEOUT,
                )
                .await,
            )
        },
    );

    let modules = super::git::module_changes(&canon_repo, data_dir, &target_repo_rel).await?;
    with_repo_paths(&canon_repo, data_dir, move |paths| {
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
            let repo_rel = join_repo_rel(&target_repo_rel, &entry.name);
            if ignored_set.contains(&repo_rel) {
                entry.git_ignored = true;
            }
            by_name.insert(entry.name.clone(), idx);
        }

        let Ok(mut status_out) = status_res else {
            return entries;
        };
        if !status_out.ok || status_out.truncated {
            return entries;
        }

        status_out.stdout.push_str(&modules);
        let target_prefix = if target_repo_rel.is_empty() {
            String::new()
        } else {
            format!("{target_repo_rel}/")
        };
        let mut target_inside_untracked = false;

        for rec in parse_porcelain_z(&status_out.stdout, paths) {
            let Some((code, staged_only)) = classify_xy(rec.x, rec.y) else {
                continue;
            };

            if rec.x == '?'
                && rec.y == '?'
                && rec.is_trailing_dir
                && (rec.path == target_repo_rel
                    || (!target_repo_rel.is_empty()
                        && target_repo_rel.starts_with(&format!("{}/", rec.path))))
            {
                target_inside_untracked = true;
                continue;
            }

            let Some(rest) = rec.path.strip_prefix(&target_prefix) else {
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

        // 部分 Git 版本/配置下 `status --untracked-files=normal -- <nested_untracked_dir>` 可能返回空；
        // 用 `ls-files --others --exclude-standard --directory` 补判是否位于未跟踪目录内。
        if !target_inside_untracked
            && !target_repo_rel.is_empty()
            && let Some(Ok(untracked_out)) = nested_untracked_res
            && untracked_out.ok
            && !untracked_out.truncated
        {
            for raw in untracked_out.stdout.split('\0') {
                let clean = raw.trim_end_matches('/');
                if clean.is_empty() || paths.sensitive(clean) {
                    continue;
                }
                if clean == target_repo_rel || target_repo_rel.starts_with(&format!("{clean}/")) {
                    target_inside_untracked = true;
                    break;
                }
                if let Some(rest) = clean.strip_prefix(&target_prefix) {
                    let child = rest.split('/').next().unwrap_or(rest);
                    if let Some(&idx) = by_name.get(child) {
                        merge_status(&mut entries[idx].git_status, "U");
                    }
                }
            }
        }

        if target_inside_untracked {
            for entry in entries.iter_mut() {
                if entry.git_ignored || entry.git_status.is_some() {
                    continue;
                }
                let repo_rel = join_repo_rel(&target_repo_rel, &entry.name);
                if !paths.sensitive(&repo_rel) {
                    entry.git_status = Some("U".into());
                }
            }
        }

        if emit_git_path {
            for entry in entries.iter_mut() {
                if !entry.is_dir && entry.git_status.is_some() {
                    let repo_path = join_repo_rel(&target_repo_rel, &entry.name);
                    entry.git_path = (repo_path != entry.path).then_some(repo_path);
                }
            }
        }
        entries
    })
    .await
}

/// 为单文件预览实时补充 Git 变更状态、仅暂存标记与仓库根路径（不依赖目录树是否展开，非 Git 或异常静默跳过）。
pub(super) async fn annotate_file_content(
    canon_root: &Path,
    canon_file: &Path,
    data_dir: &Path,
    file: &mut FileContent,
) {
    if !canon_file.starts_with(canon_root) {
        return;
    }
    let Some(parent) = canon_file.parent() else {
        return;
    };
    let Ok(Some(repo_root)) = resolve_repo_root_with_timeout(parent, GIT_TREE_TIMEOUT).await else {
        return;
    };
    let Some((canon_repo, repo_rel)) = repo_relative_prefix_async(&repo_root, canon_file)
        .await
        .filter(|(_, s)| !s.is_empty())
    else {
        return;
    };
    let emit_git_path = canon_root.starts_with(&canon_repo);
    let Ok(status_out) = run_git_io(
        &canon_repo,
        &[
            "--literal-pathspecs",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--",
            &repo_rel,
        ],
        None,
        GIT_TREE_TIMEOUT,
    )
    .await
    else {
        return;
    };
    if !status_out.ok || status_out.truncated {
        return;
    }
    let display_path = file.path.clone();
    let repo_rel_owned = repo_rel.clone();
    let Ok((git_status, git_staged, git_path)) =
        with_repo_paths(&canon_repo, data_dir, move |paths| {
            if paths.sensitive(&repo_rel_owned) {
                return (None, false, None);
            }
            let mut status: Option<String> = None;
            let mut staged = false;
            for rec in parse_porcelain_z(&status_out.stdout, paths) {
                if rec.path != repo_rel_owned {
                    continue;
                }
                if let Some((code, staged_only)) = classify_xy(rec.x, rec.y) {
                    merge_status(&mut status, code);
                    staged = staged_only;
                }
            }
            let git_path =
                (emit_git_path && repo_rel_owned != display_path).then_some(repo_rel_owned);
            (status, staged, git_path)
        })
        .await
    else {
        return;
    };
    file.git_status = git_status;
    file.git_staged = git_staged;
    file.git_path = git_path;
}

#[cfg(test)]
mod tests {
    use crate::workspace::files::LocalFileSystem;
    use crate::workspace::test_support::{TestDir, git, git_commit};

    #[tokio::test]
    async fn annotates_file_status_folder_bubble_ignore_untracked_dir_and_subdir_path() {
        let tmp = TestDir::new("files-git");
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
        git_commit(&repo, "init");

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

        // 用户 .env 正常展示 Git 修改状态与仓库相对路径，不再人为隐藏
        let env_file = by_name(".env");
        assert_eq!(env_file.git_status.as_deref(), Some("M"));
        assert_eq!(env_file.git_path.as_deref(), Some("sub/.env"));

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

    #[tokio::test]
    async fn annotates_multi_repo_parent_submodule_and_hides_symlink_secrets() {
        let tmp = TestDir::new("files-git-nested");
        let fs = LocalFileSystem::with_data_dir(tmp.path().join("hub_data"));

        // 1) 非 Git 多仓库父目录包含子仓库：父目录列表不报错，子仓库内状态与忽略完整生效且不下发跨仓 git_path。
        let multi_root = tmp.path().join("workspace");
        let child_repo = multi_root.join("child_repo");
        std::fs::create_dir_all(child_repo.join("src")).expect("创建 child_repo/src");
        git(&child_repo, &["init"]);
        std::fs::write(child_repo.join(".gitignore"), "*.log\n").expect("写 gitignore");
        std::fs::write(child_repo.join("src/lib.rs"), "pub fn v1() {}\n").expect("写 lib.rs");
        git_commit(&child_repo, "init");
        std::fs::write(child_repo.join("src/lib.rs"), "pub fn v2() {}\n").expect("改 lib.rs");
        std::fs::write(child_repo.join("debug.log"), "ignored\n").expect("写 debug.log");
        std::fs::write(child_repo.join("new.txt"), "u\n").expect("写 new.txt");

        let top = fs
            .list_files(&multi_root, None)
            .await
            .expect("列出非 Git 父目录");
        let child_dir = top
            .iter()
            .find(|e| e.name == "child_repo")
            .expect("child_repo");
        assert_eq!(child_dir.git_status, None);

        let repo_entries = fs
            .list_files(&multi_root, Some("child_repo"))
            .await
            .expect("列出 child_repo");
        let src = repo_entries.iter().find(|e| e.name == "src").expect("src");
        assert_eq!(src.git_status.as_deref(), Some("M"));
        let log = repo_entries
            .iter()
            .find(|e| e.name == "debug.log")
            .expect("debug.log");
        assert!(log.git_ignored);
        let new_f = repo_entries
            .iter()
            .find(|e| e.name == "new.txt")
            .expect("new.txt");
        assert_eq!(new_f.git_status.as_deref(), Some("U"));
        assert_eq!(new_f.git_path, None);

        let src_entries = fs
            .list_files(&multi_root, Some("child_repo/src"))
            .await
            .expect("列出 child_repo/src");
        let lib = src_entries
            .iter()
            .find(|e| e.name == "lib.rs")
            .expect("lib.rs");
        assert_eq!(lib.git_status.as_deref(), Some("M"));
        assert_eq!(lib.git_path, None);

        // 2) 父仓库内含 `.git` 指针文件的 submodule：子模块内展示真实状态与忽略，但 git_path 为 None 防错配。
        let outer = tmp.path().join("outer_repo");
        let submod = outer.join("submod");
        let submod_gitdir = outer.join(".git/modules/submod");
        std::fs::create_dir_all(&submod).expect("创建 submod");
        git(&outer, &["init"]);
        std::fs::create_dir_all(outer.join(".git/modules")).expect("创建 modules");
        let gitdir_str = submod_gitdir.to_string_lossy().into_owned();
        git(&submod, &["init", "--separate-git-dir", &gitdir_str]);
        assert!(submod.join(".git").is_file(), "submodule 应使用 .git 文件");
        std::fs::write(submod.join(".gitignore"), "*.tmp\n").expect("写 submod gitignore");
        std::fs::write(submod.join("app.rs"), "v1\n").expect("写 app.rs");
        std::fs::write(submod.join(".env"), "SECRET=1\n").expect("写 submod .env");
        std::fs::write(submod.join(".env.example"), "EX=1\n").expect("写 submod 模板");
        git_commit(&submod, "sub init");
        std::fs::write(submod.join("app.rs"), "v2\n").expect("改 app.rs");
        std::fs::write(submod.join("cache.tmp"), "x\n").expect("写 cache.tmp");
        #[cfg(unix)]
        {
            let hub_secrets = tmp.path().join("hub_data/secrets");
            std::fs::create_dir_all(&hub_secrets).expect("创建 hub_data/secrets");
            std::fs::write(hub_secrets.join("hub.key"), "HUB_KEY=1\n").expect("写 hub.key");
            std::fs::create_dir_all(submod.join("a")).expect("创建 a");
            std::os::unix::fs::symlink(hub_secrets.join("hub.key"), submod.join("a/hub_link"))
                .expect("a/hub_link 软链");
        }

        let sub_entries = fs
            .list_files(&outer, Some("submod"))
            .await
            .expect("列出 submod");
        let app = sub_entries
            .iter()
            .find(|e| e.name == "app.rs")
            .expect("app.rs");
        assert_eq!(app.git_status.as_deref(), Some("M"));
        assert_eq!(app.git_path, None);
        let tmp_f = sub_entries
            .iter()
            .find(|e| e.name == "cache.tmp")
            .expect("cache.tmp");
        assert!(tmp_f.git_ignored);
        #[cfg(unix)]
        {
            let a_entries = fs
                .list_files(&outer, Some("submod/a"))
                .await
                .expect("列出 submod/a");
            assert!(
                a_entries.iter().all(|e| e.name != "hub_link"),
                "指向 Hub 内部密钥的软链应隐藏"
            );
        }
    }
}
