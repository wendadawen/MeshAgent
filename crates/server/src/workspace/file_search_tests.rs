use std::path::PathBuf;

use super::fuzzy_score;
use crate::workspace::files::LocalFileSystem;
use crate::workspace::test_support::{TestDir, git, git_commit_staged};

type TestRes = Result<(), Box<dyn std::error::Error>>;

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
    let dir = TestDir::new("fuzzy-git");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/views"))?;
    std::fs::create_dir_all(root.join("ignored_cache"))?;
    git(root, &["init"]);
    std::fs::write(root.join(".gitignore"), "ignored_cache/\n*.tmp\n")?;
    std::fs::write(
        root.join("src/views/GitTab.tsx"),
        "export function GitTab() {}\n",
    )?;
    std::fs::write(root.join("src/views/Other.tsx"), "export const x = 1;\n")?;
    std::fs::write(root.join("ignored_cache/GitTab.tsx"), "ignored copy\n")?;
    std::fs::write(root.join("draft_gittab.tmp"), "ignored tmp\n")?;
    git(root, &["add", ".gitignore", "src"]);
    git_commit_staged(root, "init");
    std::fs::write(root.join("src/views/GitTabNew.tsx"), "new\n")?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let hits = fs.search_files(root, "gttb").await?;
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
    Ok(())
}

#[tokio::test]
async fn non_git_search_respects_local_gitignore_fallback() -> TestRes {
    let dir = TestDir::new("fuzzy-plain");
    let root = dir.path();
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
    let hits = fs.search_files(root, "appshl").await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "src/AppShell.tsx");
    Ok(())
}

#[test]
fn fuzzy_score_handles_expanding_unicode_case_without_panic() {
    // U+0130 ('İ') 小写后字节长度从 2 扩为 3（"i\u{307}"），且字符数从 1 扩为 2。
    let path = "src/İstan/İndexApp.tsx";
    assert!(fuzzy_score(path, "indexapp").is_some());
    assert!(fuzzy_score(path, "zzz").is_none());
    assert!(fuzzy_score(path, "app").is_some());
    assert!(fuzzy_score(path, "tsx").is_some());
    assert!(fuzzy_score("İ/İ/AppFile.rs", "appfile").is_some());
    assert!(fuzzy_score("İdir/Myİtem.rs", "tem").is_some());
    assert!(fuzzy_score("İdir/foo_bar.rs", "bar").is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn search_blocks_intermediate_symlink_directory_escape() -> TestRes {
    use std::os::unix::fs::symlink;

    let outside = TestDir::new("fuzzy-out");
    let root = TestDir::new("fuzzy-sym");
    std::fs::write(outside.join("leak.txt"), "SUPER_SECRET_TOKEN_XYZ\n")?;
    std::fs::write(root.join("safe.txt"), "hello world\n")?;
    symlink(outside.path(), root.join("linked_dir"))?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let hits = fs
        .search_files(root.path(), "super_secret_token_xyz")
        .await?;
    assert!(hits.is_empty(), "中间目录软链越界文件不应出现在搜索结果中");

    let canon_root = std::fs::canonicalize(root.path())?;
    let policy = crate::workspace::external_files::PathPolicy::new(std::path::Path::new(""));
    let direct = super::rank_and_search(
        &canon_root,
        &policy,
        vec!["linked_dir/leak.txt".to_owned(), "safe.txt".to_owned()],
        "super_secret_token_xyz",
    );
    assert!(direct.is_empty(), "rank_and_search 必须拦截中间目录软链");
    Ok(())
}

#[tokio::test]
async fn non_git_subdir_anchored_gitignore_and_git_bracket_dir() -> TestRes {
    // 1) 非 Git 子目录 `.gitignore` 锚定规则
    let plain = TestDir::new("fuzzy-subign");
    std::fs::create_dir_all(plain.join("sub/nested"))?;
    std::fs::write(
        plain.join("sub/.gitignore"),
        "/only_here.txt\nnested/drop.txt\n",
    )?;
    std::fs::write(plain.join("only_here.txt"), "root keep\n")?;
    std::fs::write(plain.join("sub/only_here.txt"), "sub drop\n")?;
    std::fs::write(plain.join("sub/nested/only_here.txt"), "nested keep\n")?;
    std::fs::write(plain.join("sub/nested/drop.txt"), "nested drop\n")?;

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let hits = fs.search_files(plain.path(), "only_here").await?;
    let paths: Vec<&str> = hits.iter().map(|m| m.path.as_str()).collect();
    assert!(paths.contains(&"only_here.txt"));
    assert!(paths.contains(&"sub/nested/only_here.txt"));
    assert!(!paths.contains(&"sub/only_here.txt"));
    let drop_hits = fs.search_files(plain.path(), "drop.txt").await?;
    assert!(drop_hits.iter().all(|m| m.path != "sub/nested/drop.txt"));

    // 2) Git 含通配符字符目录 `[id]` 走 --literal-pathspecs
    let repo = TestDir::new("fuzzy-bracket");
    let sub = repo.join("routes/[id]");
    std::fs::create_dir_all(&sub)?;
    git(repo.path(), &["init"]);
    std::fs::write(sub.join("page.tsx"), "export default function Page() {}\n")?;
    git(repo.path(), &["add", "."]);
    let hits = fs.search_files(&sub, "page.tsx").await?;
    assert!(hits.iter().any(|m| m.path == "page.tsx"));
    Ok(())
}
