//! 仅用合成配置和历史；在独立进程设置 HOME，不修改并发测试的环境。
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mesh_execution::SessionScope;
use mesh_protocol::ProviderKind;
use tokio::process::Command;
use tokio::time::timeout;

use crate::common;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const ID: &str = "018f6123-4567-7abc-9876-123456789abc";
const PEER: &str = "018f6123-4567-7abc-9876-123456789abd";
const NEW: &str = "018f6123-4567-7abc-9876-123456789abe";
const SH: &str = "/bin/sh";

async fn run(mut command: Command) -> Result {
    let out = timeout(Duration::from_secs(20), command.kill_on_drop(true).output()).await??;
    assert!(
        out.status.success(),
        "{}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn native_profiles() -> Result {
    if let Some(home) = std::env::var_os("MESH_SYNTHETIC_HOME") {
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        let home = PathBuf::from(home).canonicalize()?;
        assert_eq!(home, std::env::current_dir()?);
        assert!(fs::read_dir(&home)?.next().is_none());
        return probe_profiles(&home).await;
    }
    let temp = common::TempDir::create()?;
    let home = temp.path().join("合成 (home) \"一\"");
    fs::create_dir(&home)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("MESH_SYNTHETIC_HOME", &home)
        .current_dir(&home);
    crate::run_worker(
        "native_profiles::native_profiles",
        Duration::from_secs(20),
        &mut cmd,
    )
    .await
}

fn marker(path: &Path, value: &str) -> Result {
    fs::create_dir_all(path.parent().ok_or("缺少目录")?)?;
    fs::write(path, value)?;
    Ok(())
}

// 通过真实子进程分别做读写、枚举和重开，不能把路径拼错导致的 ENOENT 当成权限拒绝。
const CHECK: &str = r#"
set -eu
blocked() {
    for file in "$@"; do
        if msg=$(cat "$file" 2>&1); then echo "泄露: $file"; exit 11; fi
        case "$msg" in *'Operation not permitted'*|*'Permission denied'*) ;; *) echo "$msg"; exit 12;; esac
        if (echo bad > "$file") 2>/dev/null; then echo "可写: $file"; exit 13; fi
    done
}
"#;
const PROFILE: &str = r#"
case "$kind" in
    codex)
        profile=$CODEX_HOME; test "$CODEX_SQLITE_HOME" = "$profile"
        test "$(cat "$original/cc-switch-model-catalog.json")" = '模型配置'
        if (echo bad > "$original/cc-switch-model-catalog.json") 2>/dev/null; then exit 16; fi
        blocked "$original/other-catalog.json";;
    claude) profile=$CLAUDE_CONFIG_DIR; test "$CLAUDE_SECURESTORAGE_CONFIG_DIR" = '';;
    agy) profile=$HOME/.gemini/antigravity-cli;;
esac
case "$profile" in "$own"/*) ;; *) exit 14;; esac
test "$(cat "$profile/$auth")" = '合成认证'
test "$(cat "$profile/$settings")" = '合成设置'
if ls "$original/$history" >/dev/null 2>&1; then exit 15; fi
blocked "$@" ./shortcut
case "$mode" in
    legacy)
        test "$(cat "$profile/$record")" = '旧记录'
        echo '续聊' >> "$profile/$record";;
    new)
        blocked "$original/$record"
        mkdir -p "$(dirname "$profile/$created")"
        echo '新记录' > "$profile/$created"
        sqlite3 "$profile/index.db" 'CREATE TABLE t(v); INSERT INTO t VALUES(42)' ;;
    reopen)
        blocked "$original/$record"
        test "$(cat "$profile/$created")" = '新记录'
        test "$(sqlite3 "$profile/index.db" 'SELECT v FROM t')" = 42 ;;
    invalid) blocked "$original/$record" ;;
esac
"#;

/// 模拟旧版 Cursor 线程从全局库迁入的第一次续聊与再次打开；只用合成 HOME。
async fn probe_cursor_legacy(home: &Path, data: &Path, cwd: &Path) -> Result {
    let root = home.join(".cursor/acp-sessions");
    let real = home.join("Cursor 临时历史");
    fs::create_dir_all(root.parent().ok_or("缺少 Cursor 路径")?)?;
    fs::create_dir(&real)?;
    symlink(&real, &root)?;
    let own = root.join(ID).join("history");
    let peer = root.join(PEER).join("history");
    marker(&own, "旧线程")?;
    marker(&peer, "其他线程")?;
    symlink(&peer, cwd.join("peer-alias"))?;
    let a = SessionScope::new(data, "cursor-old")?;
    let b = SessionScope::new(data, "cursor-new")?;
    let c = SessionScope::new(data, "cursor-other")?;
    for before in ["旧线程", "旧线程+续聊"] {
        let mut cmd = a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some(ID))?;
        cmd.env("thread", ID)
            .env("before", before)
            .args([
                "-c",
                &format!(
                    r#"{CHECK}
                test "$CURSOR_CONFIG_DIR" = "$CURSOR_DATA_DIR"
                file="$CURSOR_DATA_DIR/acp-sessions/$thread/history"
                test "$(cat "$file")" = "$before"
                printf '+续聊' >> "$file"
                if ls "$HOME/.cursor/acp-sessions" >/dev/null 2>&1; then exit 17; fi
                blocked "$@" ./peer-alias
            "#
                ),
                "cursor",
            ])
            .arg(&peer)
            .arg(real.join(PEER).join("history"));
        run(cmd).await?;
    }
    // 验证同厂商 Cursor 新线程落盘重开，且对旧线程、另一新线程及本会话托管命令不可见。
    let cursor_new_file = b
        .session_dir()
        .join("cursor/acp-sessions")
        .join(NEW)
        .join("history");
    for (mode, id) in [("new", None), ("reopen", Some(NEW))] {
        let mut cmd = b.agent(Path::new(SH), cwd, ProviderKind::Cursor, id)?;
        cmd.env("mode", mode)
            .env("thread", NEW)
            .args([
                "-c",
                &format!(
                    r#"{CHECK}
                file="$CURSOR_DATA_DIR/acp-sessions/$thread/history"
                if [ "$mode" = new ]; then
                    mkdir -p "$(dirname "$file")"
                    echo '新Cursor' > "$file"
                else
                    test "$(cat "$file")" = '新Cursor'
                fi
                if ln "$1" ./hardlink 2>/dev/null; then exit 18; fi
                blocked "$@"
            "#
                ),
                "cursor",
            ])
            .arg(&own)
            .arg(&peer);
        run(cmd).await?;
    }
    let a_legacy_link = a
        .session_dir()
        .join("cursor/acp-sessions")
        .join(ID)
        .join("history");
    for cmd in [
        b.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
        c.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
        a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some("../bad"))?,
        a.background(Path::new(SH), cwd)?,
    ] {
        assert_blocked(cmd, &[&own, &peer, &a_legacy_link]).await?;
    }
    // 本会话托管命令、旧线程会话和同厂商其他新线程均不得访问 cursor-new 私有目录。
    for cmd in [
        b.background(Path::new(SH), cwd)?,
        a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some(ID))?,
        c.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
    ] {
        assert_blocked(cmd, &[&cursor_new_file]).await?;
    }
    assert_eq!(fs::read_to_string(own)?, "旧线程+续聊+续聊");
    assert_eq!(fs::read_to_string(peer)?, "其他线程");
    Ok(())
}

async fn probe_profiles(home: &Path) -> Result {
    let data = home.join("hub");
    let cwd = home.join("project");
    fs::create_dir(&data)?;
    fs::create_dir(&cwd)?;
    probe_cursor_legacy(home, &data, &cwd).await?;
    for (kind, name, root, auth, settings, record, index) in [
        (
            ProviderKind::Codex,
            "codex",
            ".codex",
            "auth.json",
            "config.toml",
            format!("sessions/2026/12/12/rollout-2026-12-12T01-02-03-{ID}.jsonl"),
            "state_5.sqlite-wal",
        ),
        (
            ProviderKind::Claude,
            "claude",
            ".claude",
            ".credentials.json",
            "settings.json",
            format!("projects/-test/{ID}.jsonl"),
            "history.jsonl",
        ),
        (
            ProviderKind::Agy,
            "agy",
            ".gemini/antigravity-cli",
            "antigravity-oauth-token",
            "settings.json",
            format!("conversations/{ID}.pb"),
            "conversation_summaries.db",
        ),
    ] {
        let original = home.join(root);
        let peer = original.join(record.replace(ID, PEER));
        if kind == ProviderKind::Agy {
            let volume = home.join("外置历史");
            fs::create_dir(&volume)?;
            fs::create_dir_all(&original)?;
            symlink(volume, original.join("conversations"))?;
        }
        marker(&original.join(&record), "旧记录")?;
        marker(&peer, "旁人")?;
        if kind == ProviderKind::Codex {
            marker(&original.join("cc-switch-model-catalog.json"), "模型配置")?;
            marker(&original.join("other-catalog.json"), "其他资料")?;
        }
        marker(&original.join(auth), "合成认证")?;
        marker(&original.join(settings), "合成设置")?;
        let db = home.join(format!("{name}-index"));
        marker(&db, "全局索引")?;
        symlink(&db, original.join(index))?;
        marker(&original.join("logs_2.sqlite-shm"), "其他会话日志")?;
        symlink(&peer, cwd.join("shortcut"))?;
        let a = SessionScope::new(&data, &format!("a-{name}"))?;
        let b = SessionScope::new(&data, &format!("b-{name}"))?;
        let private = b.session_dir().join(if name == "agy" {
            "agy-home/.gemini/antigravity-cli"
        } else {
            name
        });
        for (scope, mode, id) in [
            (&b, "new", None),
            (&b, "reopen", Some(NEW)),
            (&a, "legacy", Some(ID)),
            (&a, "invalid", Some("../bad")),
        ] {
            let mut cmd = scope.agent(Path::new(SH), &cwd, kind, id)?;
            cmd.env("kind", name)
                .env("mode", mode)
                .env("own", scope.session_dir())
                .env("original", &original)
                .env("auth", auth)
                .env("settings", settings)
                .env("history", record.split('/').next().ok_or("无历史路径")?)
                .env("record", &record)
                .env("created", record.replace(ID, NEW))
                .args(["-c", &format!("{CHECK}{PROFILE}"), name])
                .arg(&peer)
                .arg(original.join(index))
                .arg(&db)
                .arg(original.join("logs_2.sqlite-shm"));
            if mode == "legacy" {
                cmd.arg(private.join(record.replace(ID, NEW)))
                    .arg(private.join("index.db"));
            }
            run(cmd).await?;
        }
        let mut cmd = a.background(Path::new(SH), &cwd)?;
        cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), name])
            .arg(&peer)
            .arg(original.join(&record))
            .arg(private.join(record.replace(ID, NEW)));
        run(cmd).await?;
        assert_eq!(fs::read_to_string(original.join(record))?, "旧记录续聊\n");
        assert_eq!(fs::read_to_string(peer)?, "旁人");
        fs::remove_file(cwd.join("shortcut"))?;
    }
    probe_private_and_managed(home, &data, &cwd).await?;
    probe_hub_symlinks_and_bulk_home(home, &data, &cwd).await?;
    Ok(())
}

async fn assert_blocked(mut cmd: Command, files: &[&Path]) -> Result {
    cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "blocked"]);
    for file in files {
        cmd.arg(file);
    }
    run(cmd).await
}

fn param_count(cmd: &Command) -> usize {
    cmd.as_std().get_args().filter(|a| *a == "-D").count()
}

/// 验证会话私有目录、托管命令、凭据、background-tasks 子树与共享工作目录的隔离边界。
async fn probe_private_and_managed(home: &Path, data: &Path, cwd: &Path) -> Result {
    let (secret, bg_log) = (
        data.join("secrets/noise.key"),
        data.join("background-tasks/job-1.log"),
    );
    let (tok_a, tok_b) = (
        data.join("bg-tokens/a-codex.token"),
        data.join("bg-tokens/b-codex.token"),
    );
    let (team_a, team_b, tabs) = (
        data.join("runtime/team-a-codex.token"),
        data.join("runtime/team-b-codex.token"),
        data.join("runtime/web-tabs.json"),
    );
    let a = SessionScope::new(data, "a-codex")?;
    let b = SessionScope::new(data, "b-codex")?;
    let b_record = b.session_dir().join(format!(
        "codex/sessions/2026/12/12/rollout-2026-12-12T01-02-03-{NEW}.jsonl"
    ));
    let a_work = a.session_dir().join("workspace");
    let a_wt = a.session_dir().join("worktree/secret");
    let a_handoff = a.session_dir().join("handoff-raw.md");
    let a_codex_local = a.session_dir().join("codex/local-note");
    for (p, v) in [
        (&secret, "噪声私钥"),
        (&bg_log, "后台任务快照"),
        (&tok_a, "令牌A"),
        (&tok_b, "令牌B"),
        (&team_a, "协作A"),
        (&team_b, "协作B"),
        (&tabs, "标签归属"),
        (&a_work.join("shared.txt"), "共享工作区"),
        (&a_wt, "未共享分支"),
        (&a_handoff, "交接原文"),
        (&a_codex_local, "本会话Codex私有"),
    ] {
        marker(p, v)?;
    }
    symlink(&a_codex_local, a_work.join("escape-codex"))?;
    symlink(a.session_dir().join("codex"), cwd.join("a-codex-link"))?;

    // 1. Agent 仅可只读自身 MCP 令牌，不能读 Hub 私钥、background-tasks、旁人令牌或同会话其他厂商私有目录。
    let mut cmd = a.agent(Path::new(SH), cwd, ProviderKind::Claude, None)?;
    cmd.args([
        "-c",
        &format!(
            "{CHECK}test \"$(cat \"$1\")\" = '令牌A'; test \"$(cat \"$2\")\" = '协作A'; \
             if (echo bad > \"$1\") 2>/dev/null || (echo bad > \"$2\") 2>/dev/null; then exit 19; fi; \
             shift 2; blocked \"$@\""
        ),
        "claude-in-a",
    ])
    .args([&tok_a, &team_a, &secret, &bg_log, &tok_b, &team_b, &tabs, &a_codex_local]);
    run(cmd).await?;

    // 2. 托管命令不能读本会话 MCP 令牌、Hub 私钥、background-tasks，也不能读本会话私有厂商目录。
    let b_idx = b.session_dir().join("codex/index.db");
    assert_blocked(
        b.background(Path::new(SH), cwd)?,
        &[
            &secret, &bg_log, &tok_b, &team_b, &tok_a, &tabs, &b_record, &b_idx,
        ],
    )
    .await?;

    // 3. 共享父会话 workspace 的同厂商 Agent 只能读写该 workspace，不能读父会话交接、私有目录或 worktree。
    let mut cmd = b.agent(Path::new(SH), &a_work, ProviderKind::Codex, Some(NEW))?;
    cmd.args([
        "-c",
        &format!(
            "{CHECK}test \"$(cat ./shared.txt)\" = '共享工作区'; echo '子写入' > ./child-out; \
             if ls .. >/dev/null 2>&1; then exit 20; fi; blocked \"$@\" ./escape-codex"
        ),
        "shared-ws",
    ])
    .args([&a_handoff, &a_codex_local, &a_wt]);
    run(cmd).await?;
    assert_eq!(fs::read_to_string(a_work.join("child-out"))?, "子写入\n");

    // 4. cwd 直接或经符号链接指向他人私有目录（非 workspace/worktree）时，不得借 cwd 放行。
    for bad_cwd in [a.session_dir().join("codex"), cwd.join("a-codex-link")] {
        let via_bad = bad_cwd.join("local-note");
        for cmd in [
            b.agent(Path::new(SH), &bad_cwd, ProviderKind::Codex, Some(NEW))?,
            b.background(Path::new(SH), &bad_cwd)?,
        ] {
            assert_blocked(cmd, &[&a_codex_local, &via_bad]).await?;
        }
    }

    // 5. 数据目录位于默认 ~/.meshagent 子目录时，仍须保护上级默认 Hub 的数据库、私钥与 background-tasks。
    let default_root = home.join(".meshagent");
    let default_db = default_root.join("mesh.db");
    let default_secret = default_root.join("secrets/noise.key");
    let default_bg = default_root.join("background-tasks/job.log");
    let sub_hub = default_root.join("sub-hub");
    let sub_ws = sub_hub.join("sessions/sub-a/workspace");
    marker(&default_db, "默认库")?;
    marker(&default_secret, "默认私钥")?;
    marker(&default_bg, "默认后台")?;
    fs::create_dir_all(&sub_ws)?;
    let mut cmd = SessionScope::new(&sub_hub, "sub-a")?.background(Path::new(SH), &sub_ws)?;
    cmd.args([
        "-c",
        &format!("{CHECK}echo ok > ./own-ok; blocked \"$@\""),
        "sub-hub",
    ])
    .args([&default_db, &default_secret, &default_bg]);
    run(cmd).await?;
    Ok(())
}

/// 验证 Hub 目录替身拒绝、大量无关历史免扫描（参数 O(1)）、旧线程最小访问及外部项目不被误封。
async fn probe_hub_symlinks_and_bulk_home(home: &Path, data: &Path, cwd: &Path) -> Result {
    // 1. Hub 已知目录替身（软链到外置位置）仍须封闭真实目标；自身会话目录为软链时拒绝启动。
    let ext = home.join("外置Hub");
    let peer_file = ext.join("sessions/peer/handoff-raw.md");
    let db_file = ext.join("mesh.db");
    let secret_file = ext.join("secrets/noise.key");
    let bg_file = ext.join("background-tasks/run.log");
    let peer_tok = ext.join("bg-tokens/peer.token");
    for (p, v) in [
        (&peer_file, "外置旁人"),
        (&db_file, "外置库"),
        (&secret_file, "外置私钥"),
        (&bg_file, "外置后台"),
        (&peer_tok, "外置令牌"),
    ] {
        marker(p, v)?;
    }
    let link_hub = home.join("link-hub");
    fs::create_dir(&link_hub)?;
    for name in [
        "sessions",
        "mesh.db",
        "secrets",
        "background-tasks",
        "bg-tokens",
    ] {
        symlink(ext.join(name), link_hub.join(name))?;
    }
    let own_scope = SessionScope::new(&link_hub, "owner")?;
    let linked_peer = link_hub.join("sessions/peer/handoff-raw.md");
    for cmd in [
        own_scope.agent(Path::new(SH), cwd, ProviderKind::Codex, None)?,
        own_scope.background(Path::new(SH), cwd)?,
    ] {
        assert_blocked(
            cmd,
            &[
                &peer_file,
                &linked_peer,
                &db_file,
                &secret_file,
                &bg_file,
                &peer_tok,
            ],
        )
        .await?;
    }
    symlink(ext.join("sessions/peer"), ext.join("sessions/evil"))?;
    assert!(
        SessionScope::new(&link_hub, "evil")?
            .background(Path::new(SH), cwd)
            .is_err()
    );

    // 2. 伪装旧线程为指向旁人的符号链接，或预埋私有目录链接指向旁人，均不得放行。
    let codex_root = home.join(".codex");
    let codex_peer = codex_root.join(format!(
        "sessions/2026/12/12/rollout-2026-12-12T01-02-03-{PEER}.jsonl"
    ));
    let codex_own = codex_root.join(format!(
        "sessions/2026/12/12/rollout-2026-12-12T01-02-03-{ID}.jsonl"
    ));
    let fake_id = "018f6123-4567-7abc-9876-123456789aff";
    symlink(
        &codex_peer,
        codex_root.join(format!(
            "sessions/2026/12/12/rollout-2026-12-12T01-02-03-{fake_id}.jsonl"
        )),
    )?;
    let poison = SessionScope::new(&link_hub, "poison")?;
    let poison_slot = poison
        .session_dir()
        .join("codex/sessions/2026/12/12")
        .join(format!("rollout-2026-12-12T01-02-03-{ID}.jsonl"));
    fs::create_dir_all(poison_slot.parent().ok_or("缺少预埋目录")?)?;
    symlink(&codex_peer, &poison_slot)?;
    for cmd in [
        own_scope.agent(Path::new(SH), cwd, ProviderKind::Codex, Some(fake_id))?,
        poison.agent(Path::new(SH), cwd, ProviderKind::Codex, Some(ID))?,
    ] {
        assert_blocked(cmd, &[&codex_peer, &codex_own]).await?;
    }

    // 3. 普通 HOME 下已有大量无关历史时无需扫描：Seatbelt 路径参数数保持 O(1) 恒定，
    //    外部项目读写不受影响，旧合法线程仅可访问自身记录。
    let a = SessionScope::new(data, "a-codex")?;
    let before_new =
        param_count(&own_scope.agent(Path::new(SH), cwd, ProviderKind::Codex, None)?);
    let before_bg = param_count(&own_scope.background(Path::new(SH), cwd)?);
    let before_legacy = param_count(&a.agent(Path::new(SH), cwd, ProviderKind::Codex, Some(ID))?);
    let ext_project = home.join("external-project");
    marker(&ext_project.join("README.md"), "外部项目")?;
    let bulk_codex = codex_root.join("sessions/2025/01/01");
    let bulk_claude = home.join(".claude/projects/-bulk");
    let bulk_agy = home.join(".gemini/antigravity-cli/conversations");
    let bulk_cursor = home.join(".cursor/acp-sessions");
    fs::create_dir_all(&bulk_codex)?;
    fs::create_dir_all(&bulk_claude)?;
    for i in 0..150usize {
        fs::write(
            bulk_codex.join(format!("rollout-2025-01-01T00-00-00-bulk{i}.jsonl")),
            "无关",
        )?;
        fs::write(bulk_claude.join(format!("bulk-{i}.jsonl")), "无关")?;
        fs::write(bulk_agy.join(format!("bulk-{i}.pb")), "无关")?;
        fs::create_dir(bulk_cursor.join(format!("bulk-{i}")))?;
    }
    let sample_codex = bulk_codex.join("rollout-2025-01-01T00-00-00-bulk0.jsonl");
    let sample_claude = bulk_claude.join("bulk-0.jsonl");
    let sample_agy = bulk_agy.join("bulk-0.pb");

    let mut new_cmd = own_scope.agent(Path::new(SH), &ext_project, ProviderKind::Codex, None)?;
    let mut bg_cmd = own_scope.background(Path::new(SH), &ext_project)?;
    let mut legacy_cmd = a.agent(Path::new(SH), &ext_project, ProviderKind::Codex, Some(ID))?;
    assert_eq!(param_count(&new_cmd), before_new);
    assert_eq!(param_count(&bg_cmd), before_bg);
    assert_eq!(param_count(&legacy_cmd), before_legacy);

    for cmd in [&mut new_cmd, &mut bg_cmd] {
        cmd.args([
            "-c",
            &format!("{CHECK}test \"$(cat ./README.md)\" = '外部项目'; echo '可写' > ./out.txt; blocked \"$@\""),
            "bulk",
        ])
        .args([&sample_codex, &sample_claude, &sample_agy]);
    }
    run(new_cmd).await?;
    run(bg_cmd).await?;

    legacy_cmd
        .args([
            "-c",
            &format!(
                "{CHECK}test \"$(cat ./README.md)\" = '外部项目'; \
                 test \"$(cat \"$CODEX_HOME/sessions/2026/12/12/rollout-2026-12-12T01-02-03-{ID}.jsonl\")\" = '旧记录续聊'; \
                 if ls \"$HOME/.codex/sessions/2026/12/12\" >/dev/null 2>&1; then exit 21; fi; \
                 blocked \"$@\""
            ),
            "legacy-minimal",
        ])
        .args([&codex_peer, &sample_codex, &sample_claude, &sample_agy]);
    run(legacy_cmd).await?;

    // 4. 外置原生历史目录的子目录作为 cwd 时仍须保留拒绝规则；历史软链指向 HOME 时拒绝启动。
    let agy_ext_sub = home.join("外置历史/sub");
    let agy_ext_peer = home.join(format!("外置历史/{PEER}.pb"));
    fs::create_dir(&agy_ext_sub)?;
    for cmd in [
        own_scope.agent(Path::new(SH), &agy_ext_sub, ProviderKind::Agy, None)?,
        own_scope.background(Path::new(SH), &agy_ext_sub)?,
    ] {
        assert_blocked(cmd, &[&agy_ext_peer, &sample_agy]).await?;
    }
    let bad_history = codex_root.join("archived_sessions");
    symlink(home, &bad_history)?;
    assert!(
        own_scope
            .agent(Path::new(SH), &ext_project, ProviderKind::Codex, None)
            .is_err()
    );
    assert!(own_scope.background(Path::new(SH), &ext_project).is_err());
    fs::remove_file(&bad_history)?;
    Ok(())
}
