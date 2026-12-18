use std::path::PathBuf;
use std::process::Command as StdCommand;

use super::fuzzy_score;
use crate::workspace::files::LocalFileSystem;
use crate::workspace::traits::FileSystem;

type TestRes = Result<(), Box<dyn std::error::Error>>;

fn run_git_sync(dir: &std::path::Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .args(["-c", "core.fsmonitor=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} 失败: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fuzzy_score_ranks_exact_prefix_and_subsequence() {
    let exact = fuzzy_score("src/GitTab.tsx", "gittab.tsx").unwrap();
    let prefix = fuzzy_score("src/GitTab.tsx", "gittab").unwrap();
    let loose = fuzzy_score("src/very/long/g_i_t_t_a_b_file.tsx", "gittab").unwrap();
    assert!(exact > prefix);
    assert!(prefix > loose);
    assert!(fuzzy_score("src/main.rs", "zzz").is_none());
}

#[tokio::test]
async fn git_repo_search_respects_gitignore_and_fuzzy_matches() -> TestRes {
    let root = std::env::temp_dir().join(format!("mesh-fuzzy-git-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("src/views"))?;
    std::fs::create_dir_all(root.join("ignored_cache"))?;
    run_git_sync(&root, &["init"]);
    std::fs::write(root.join(".gitignore"), "ignored_cache/\n*.tmp\n")?;
    std::fs::write(
        root.join("src/views/GitTab.tsx"),
        "export function GitTab() {}\n",
    )?;
    std::fs::write(root.join("src/views/Other.tsx"), "export const x = 1;\n")?;
    std::fs::write(root.join("ignored_cache/GitTab.tsx"), "ignored copy\n")?;
    std::fs::write(root.join("draft_gittab.tmp"), "ignored tmp\n")?;
    run_git_sync(&root, &["add", ".gitignore", "src"]);
    run_git_sync(
        &root,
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
    // 未跟踪但未忽略的文件也应可被检索，而忽略项不可见。
    std::fs::write(root.join("src/views/GitTabNew.tsx"), "new\n")?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let hits = fs.search_files(&root, "gttb").await?;
    assert!(
        hits.iter()
            .any(|m| m.path == "src/views/GitTab.tsx" && m.line.is_none())
    );
    assert!(
        hits.iter()
            .any(|m| m.path == "src/views/GitTabNew.tsx" && m.line.is_none())
    );
    assert!(hits.iter().all(|m| !m.path.contains("ignored_cache")));
    assert!(hits.iter().all(|m| !m.path.ends_with(".tmp")));

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn non_git_search_respects_local_gitignore_fallback() -> TestRes {
    let root = std::env::temp_dir().join(format!("mesh-fuzzy-plain-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("cache_dir"))?;
    std::fs::write(root.join(".gitignore"), "cache_dir/\n*.log\n")?;
    std::fs::write(
        root.join("src/AppShell.tsx"),
        "export function AppShell() {}\n",
    )?;
    std::fs::write(root.join("cache_dir/AppShell.tsx"), "should skip\n")?;
    std::fs::write(root.join("appshell.log"), "should skip\n")?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let hits = fs.search_files(&root, "appshl").await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "src/AppShell.tsx");

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
