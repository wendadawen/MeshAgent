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
    let mut results = super::Results::default();
    let (_tx, cancel) = tokio::sync::watch::channel(());
    results.scan(
        &canon_root,
        &policy,
        "super_secret_token_xyz",
        vec!["linked_dir/leak.txt".into(), "safe.txt".into()],
        &cancel,
    );
    assert!(results.finish().0.is_empty(), "拒绝中间目录软链");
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

#[tokio::test]
async fn large_git_repo_over_6000_files_still_finds_src_tests_and_views() -> TestRes {
    use std::io::Write;
    use std::process::Stdio;

    let repo = TestDir::new("fuzzy-large-6500");
    let root = repo.path();
    git(root, &["init"]);
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("tests"))?;
    std::fs::create_dir_all(root.join("views"))?;
    std::fs::write(root.join("src/CoreEngine.rs"), "pub struct CoreEngine;\n")?;
    std::fs::write(root.join("tests/smoke_suite.rs"), "fn test_smoke() {}\n")?;
    std::fs::write(
        root.join("views/GitTab.tsx"),
        "export function GitTab() {}\n",
    )?;
    git(root, &["add", "src", "tests", "views"]);

    // 向 Git 索引批量注入 6500 条排在字母序最前的 `aaa_generated/item_XXXX.txt`，无需落盘 6500 个物理文件。
    let empty_blob = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    // 超过普通 Git 管道的 2 MiB 限额。
    let component = "a".repeat(160);
    let mut index_lines = String::with_capacity(6500 * 420);
    for i in 0..6500 {
        index_lines.push_str(&format!(
            "100644 {empty_blob} 0\taaa_generated/{component}/{component}/item_{i:04}.txt\n"
        ));
    }
    let mut child = crate::workspace::test_support::git_command(root)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(index_lines.as_bytes())?;
    }
    assert!(child.wait()?.success());

    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    std::fs::write(root.join("zzz"), "末尾唯一正文")?;
    git(root, &["add", "zzz"]);
    assert!(
        fs.search_files(root, "末尾唯一正文")
            .await?
            .iter()
            .any(|m| m.path == "zzz" && m.line == Some(1))
    );
    for (query, expected) in [
        ("CoreEngine", "src/CoreEngine.rs"),
        ("smoke_suite", "tests/smoke_suite.rs"),
        ("GitTab", "views/GitTab.tsx"),
    ] {
        let hits = fs.search_files(root, query).await?;
        assert!(
            hits.iter().any(|m| m.path == expected && m.line.is_none()),
            "6500+ 文件仓库搜索 {query} 不应遗漏 {expected}: {hits:?}"
        );
    }
    Ok(())
}

#[test]
fn glob_match_supports_char_classes_and_large_rule_sets() {
    use super::{IgnoreRule, SimpleIgnore, glob};
    assert!(glob::glob_match("file_[0-9].txt", "file_5.txt"));
    assert!(!glob::glob_match("file_[0-9].txt", "file_a.txt"));
    assert!(glob::glob_match("file_[!0-9].txt", "file_a.txt"));
    assert!(glob::glob_match("*.log", "app.log"));
    assert!(glob::glob_match("temp_*", "temp_123"));
    assert!(glob::glob_match("中文_[a-z].txt", "中文_k.txt"));
    assert!(glob::glob_match("中文_*.txt", "中文_123.txt"));
    assert!(glob::glob_match("a*a", "aa"));
    assert!(!glob::glob_match("a*a", "a"));
    assert!(glob::glob_match("rule_1_*.tmp", "rule_1_.tmp"));
    assert!(!glob::glob_match("rule_1_*.tmp", "rule_1_x.rs"));
    assert!(glob::glob_match("[a-", "[a-"));
    let mut ignore = SimpleIgnore::default();
    for i in 0..400 {
        ignore.rules.push(IgnoreRule {
            base_rel: String::new(),
            negated: false,
            dir_only: false,
            anchored: false,
            pattern: format!("rule_{i}_*.tmp"),
        });
    }
    for i in 0..400 {
        let name = format!("file_{i}.rs");
        assert!(!ignore.is_ignored(&name, &name, false));
    }
    for name in ["rule_0_a.tmp", "rule_399_.tmp", "rule_399_中文.tmp"] {
        assert!(ignore.is_ignored(name, name, false));
    }
    assert!(!ignore.is_ignored("rule_400_a.tmp", "rule_400_a.tmp", false));
}

#[tokio::test]
async fn search_files_rejects_overlong_query_chars_and_bytes() -> TestRes {
    let dir = TestDir::new("fuzzy-overlong");
    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    let too_many_chars = "a".repeat(257);
    let too_many_bytes = "中".repeat(256); // 768 bytes, ok
    assert!(fs.search_files(dir.path(), &too_many_bytes).await.is_ok());
    assert!(matches!(
        fs.search_files(dir.path(), &too_many_chars).await,
        Err(crate::workspace::traits::WorkspaceError::InvalidPath(_))
    ));
    let over_bytes = format!("{}{}", "中".repeat(256), "a".repeat(300));
    assert!(over_bytes.len() > 1024);
    assert!(matches!(
        fs.search_files(dir.path(), &over_bytes).await,
        Err(crate::workspace::traits::WorkspaceError::InvalidPath(_))
    ));
    Ok(())
}

#[tokio::test]
async fn search_decodes_utf16_with_bom() -> TestRes {
    let root = TestDir::new("utf16-search");
    std::fs::write(
        root.path().join("doc"),
        "\u{feff}中文A"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )?;
    let fs = LocalFileSystem::with_data_dir(PathBuf::new());
    assert!(
        fs.search_files(root.path(), "中文A")
            .await?
            .iter()
            .any(|m| m.line == Some(1))
    );
    Ok(())
}

#[test]
fn newer_search_only_cancels_same_connection_and_session() {
    let searches = super::Searches::default();
    let conn = uuid::Uuid::nil();
    let old = searches.start(conn, "a");
    let other = searches.start(conn, "b");
    let next = searches.start(conn, "a");
    assert!(old.has_changed().is_err());
    assert!(next.has_changed().is_ok() && other.has_changed().is_ok());
}
