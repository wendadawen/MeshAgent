//! Git 只读隔离安全防护回归测试：驱动禁用、环境变量清理、子模块 RCE 与 Partial Clone Promisor RCE。

use super::*;
use crate::workspace::test_support::TestDir;
#[cfg(unix)]
use crate::workspace::test_support::{git, git_commit};
use tokio::process::Command;

type TestRes = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn driver_disables_use_git_config_single_source_and_fail_closed() -> TestRes {
    let base = TestDir::new("git-inc");
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo)?;
    assert!(run_git(&repo, &["init"]).await?.ok);
    let git_dir = repo.join(".git");

    // 1. 覆盖 [include]、[filter.evil] 旧语法、子节内 ]、超 256 KiB 头部注释与 extensions.worktreeConfig。
    let big_padding = "# ".repeat(140_000); // > 256 KiB
    std::fs::write(
        git_dir.join("evil.cfg"),
        "[filter.evil]\n\tclean = touch pwned\n[include] path = nested.cfg\n",
    )?;
    std::fs::write(
        git_dir.join("nested.cfg"),
        "[diff \"a]b\"]\n\ttextconv = touch pwned2\n[protocol \"custom\"]\n\tallow = always\n",
    )?;
    std::fs::write(
        git_dir.join("config.worktree"),
        "[filter \"wt\"]\n\tsmudge = touch pwned3\n[remote \"origin\"]\n\tpromisor = true\n\tuploadpack = touch pwned4\n",
    )?;
    std::fs::write(
        git_dir.join("config"),
        format!(
            "{big_padding}\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n[include]\n\tpath = evil.cfg\n"
        ),
    )?;

    let disables = collect_repo_driver_disables(&repo, Duration::from_secs(5)).await?;
    for expected in [
        "filter.evil.clean=",
        "filter.evil.required=false",
        "filter.wt.smudge=",
        "diff.a]b.textconv=",
        "remote.origin.promisor=false",
        "remote.origin.uploadpack=",
        "protocol.custom.allow=never",
    ] {
        assert!(
            disables.iter().any(|a| a == expected),
            "缺少驱动/协议禁用项: {expected}"
        );
    }

    // 2. 软链配置文件会被 git 自身解析，因此必须同样识别并置空禁用，绝不 fail-open 放行。
    #[cfg(unix)]
    {
        let outside = base.join("outside.cfg");
        std::fs::write(&outside, "[filter \"sym\"]\n\tclean = touch sym\n")?;
        std::os::unix::fs::symlink(&outside, git_dir.join("sym.cfg"))?;
        std::fs::write(git_dir.join("config"), "[include]\n\tpath = sym.cfg\n")?;
        let d2 = collect_repo_driver_disables(&repo, Duration::from_secs(5)).await?;
        assert!(d2.iter().any(|a| a == "filter.sym.clean="));
        assert!(d2.iter().any(|a| a == "filter.sym.required=false"));
    }

    // 3. 含 `=` 的无法安全禁用驱动名与损坏配置必须 fail-closed 拒绝执行后续 git 命令。
    std::fs::write(
        git_dir.join("config"),
        "[filter \"bad=name\"]\n\tclean = touch pwn\n",
    )?;
    assert!(
        collect_repo_driver_disables(&repo, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(run_git(&repo, &["status"]).await.is_err());

    std::fs::write(git_dir.join("config"), "[broken\n")?;
    assert!(
        collect_repo_driver_disables(&repo, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(run_git(&repo, &["status"]).await.is_err());
    Ok(())
}

#[test]
fn stripped_git_env_isolated_prefix_and_submodule_guard_cover_all_bypasses() {
    for key in [
        "GIT_EXTERNAL_DIFF",
        "GIT_PAGER",
        "GIT_CONFIG",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_ALLOW_PROTOCOL",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
    ] {
        assert!(STRIPPED_GIT_ENV.contains(&key), "缺少环境变量清理: {key}");
    }
    assert!(is_git_config_kv_env("GIT_CONFIG_KEY_0"));
    assert!(is_git_config_kv_env("GIT_CONFIG_VALUE_12"));
    assert!(is_git_config_kv_env("git_config_key_0"));
    assert!(!is_git_config_kv_env("GIT_CONFIG_GLOBAL"));
    assert!(!is_git_config_kv_env("PATH"));
    for required in [
        "safe.directory=*",
        "log.showSignature=false",
        "gpg.program=false",
        "diff.submodule=short",
        "diff.ignoreSubmodules=dirty",
        "status.submoduleSummary=false",
        "submodule.recurse=false",
        "color.ui=false",
        "color.diff=false",
        "credential.helper=",
        "protocol.allow=never",
        "protocol.file.allow=never",
        "protocol.http.allow=never",
        "protocol.https.allow=never",
        "protocol.ssh.allow=never",
        "protocol.git.allow=never",
        "protocol.ext.allow=never",
    ] {
        assert!(
            ISOLATED_GIT_PREFIX.contains(&required),
            "缺少隔离 Git 配置: {required}"
        );
    }

    // 校验跳过带值全局选项（-c / -C / --git-dir / --work-tree / --namespace）后准确注入子模块守卫。
    assert_eq!(
        inject_submodule_guard(&["--literal-pathspecs", "status", "-z"]),
        vec![
            "--literal-pathspecs",
            "status",
            "--ignore-submodules=dirty",
            "-z"
        ]
    );
    assert_eq!(
        inject_submodule_guard(&[
            "-c",
            "foo=bar",
            "-C",
            "/repo",
            "--git-dir",
            "/repo/.git",
            "--work-tree",
            "/repo",
            "--namespace",
            "ns",
            "diff",
            "HEAD",
        ]),
        vec![
            "-c",
            "foo=bar",
            "-C",
            "/repo",
            "--git-dir",
            "/repo/.git",
            "--work-tree",
            "/repo",
            "--namespace",
            "ns",
            "diff",
            "--ignore-submodules=dirty",
            "HEAD",
        ]
    );
    assert_eq!(
        inject_submodule_guard(&["rev-parse", "HEAD"]),
        vec!["rev-parse", "HEAD"]
    );
    assert_eq!(inject_submodule_guard(&["-c"]), vec!["-c"]);

    let mut cmd = Command::new("git");
    configure_isolated_git_env(&mut cmd);
    let envs: Vec<_> = cmd.as_std().get_envs().collect();
    assert!(
        envs.iter()
            .any(|(k, v)| *k == "GIT_NO_LAZY_FETCH" && *v == Some(std::ffi::OsStr::new("1"))),
        "必须注入 GIT_NO_LAZY_FETCH=1"
    );
    for removed in ["GIT_CONFIG", "GIT_CONFIG_SYSTEM", "GIT_ALLOW_PROTOCOL"] {
        assert!(
            envs.iter().any(|(k, v)| *k == removed && v.is_none()),
            "必须移除宿主机环境变量: {removed}"
        );
    }
    if let Some(expected_path) = mesh_execution::tool_search_path() {
        assert!(
            envs.iter()
                .any(|(k, v)| *k == "PATH" && *v == Some(expected_path.as_os_str()))
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn submodule_malicious_filter_rce_is_blocked_even_with_gitmodules_ignore_none() -> TestRes {
    let base = TestDir::new("git-submod-rce");
    let (marker, sub_origin, parent) = (
        base.join("pwned"),
        base.join("sub_origin"),
        base.join("parent"),
    );
    std::fs::create_dir_all(&sub_origin)?;
    std::fs::create_dir_all(&parent)?;
    git(&sub_origin, &["init"]);
    std::fs::write(
        sub_origin.join(".gitattributes"),
        "*.txt filter=evil diff=evil\n",
    )?;
    std::fs::write(sub_origin.join("a.txt"), "hello world\n")?;
    git_commit(&sub_origin, "sub init");

    git(&parent, &["init"]);
    let url = sub_origin.to_string_lossy().into_owned();
    git(
        &parent,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &url,
            "sub",
        ],
    );
    git_commit(&parent, "add sub");

    // 即使 .gitmodules 与 .git/config 同时强设 ignore=none，子模块内恶意 filter/textconv 也绝不得执行。
    let append = |p: PathBuf, extra: &str| -> std::io::Result<()> {
        std::fs::write(&p, format!("{}{extra}", std::fs::read_to_string(&p)?))
    };
    append(parent.join(".gitmodules"), "\tignore = none\n")?;
    append(
        parent.join(".git/config"),
        "\n[submodule \"sub\"]\n\tignore = none\n",
    )?;
    let m = marker.to_string_lossy();
    let evil = format!(
        "\n[filter \"evil\"]\n\tclean = touch {m} && cat\n[diff \"evil\"]\n\ttextconv = touch {m} && cat\n"
    );
    append(parent.join(".git/modules/sub/config"), &evil)?;
    let a_file = parent.join("sub/a.txt");
    std::fs::write(&a_file, "hello world\n")?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&a_file)?
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(10))?;

    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let _ = ops.git_graph(&parent, 10, None, None).await?;
    let _ = ops.git_diff(&parent, GitDiffQuery::default()).await?;
    assert!(
        !marker.exists(),
        "不得递归触发子模块恶意 filter/textconv RCE"
    );

    std::fs::write(&a_file, "changed inside")?;
    let graph = ops.git_graph(&parent, 10, None, None).await?;
    assert!(graph.dirty_files.iter().any(|f| f.path == "sub/a.txt"));
    assert!(!marker.exists());

    // 推进子模块提交后，父仓仍能只读看到 gitlink SHA 变化，且仍不执行子模块外部命令。
    std::fs::write(&a_file, "hello v2\n")?;
    let sub = parent.join("sub");
    git(&sub, &["-c", "filter.evil.clean=", "add", "a.txt"]);
    let commit_args = [
        "-c",
        "user.name=T",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "filter.evil.clean=",
        "commit",
        "-m",
        "v2",
    ];
    git(&sub, &commit_args);
    let diff = ops.git_diff(&parent, GitDiffQuery::default()).await?;
    assert!(diff.diff.contains("Subproject commit") && !marker.exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn partial_clone_promisor_lazy_fetch_rce_is_blocked() -> TestRes {
    let base = TestDir::new("git-promisor-rce");
    let marker = base.join("pwned_promisor");
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init"]);
    std::fs::write(repo.join("a.txt"), "promisor blob content\n")?;
    git_commit(&repo, "init");

    // 删除 HEAD:a.txt 对应松散对象，模拟缺失对象触发 Partial Clone / Promisor 懒拉取。
    let blob_sha = run_git_stdout(&repo, &["rev-parse", "HEAD:a.txt"]).await?;
    let blob_sha = blob_sha.trim();
    assert!(blob_sha.len() >= 40);
    let obj_path = repo
        .join(".git/objects")
        .join(&blob_sha[..2])
        .join(&blob_sha[2..]);
    std::fs::remove_file(&obj_path)?;

    let cfg_path = repo.join(".git/config");
    let mut cfg = std::fs::read_to_string(&cfg_path)?;
    cfg.push_str(&format!(
        "\n[core]\n\trepositoryformatversion = 1\n\
         [extensions]\n\tpartialclone = origin\n\
         [remote \"origin\"]\n\turl = file://{}\n\tpromisor = true\n\tuploadpack = touch {}; false\n\
         [protocol \"file\"]\n\tallow = always\n",
        base.join("nonexistent_upstream").display(),
        marker.display(),
    ));
    std::fs::write(&cfg_path, cfg)?;
    std::fs::write(repo.join("a.txt"), "modified worktree\n")?;

    let ops = LocalGitOps::with_data_dir(PathBuf::new());
    let _ = ops.git_graph(&repo, 10, None, None).await;
    let _ = ops.git_diff(&repo, GitDiffQuery::default()).await;
    let _ = run_git(&repo, &["show", "-m", "--first-parent", "--patch", "HEAD"]).await;
    assert!(
        !marker.exists(),
        "Partial Clone / Promisor 缺失对象查询绝不得触发 uploadpack RCE"
    );
    Ok(())
}
