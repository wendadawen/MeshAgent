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
    for mut cmd in [
        b.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
        c.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
        a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some("../bad"))?,
        a.background(Path::new(SH), cwd)?,
    ] {
        cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "cursor"])
            .arg(&own)
            .arg(&peer)
            .arg(&a_legacy_link);
        run(cmd).await?;
    }
    // 本会话托管命令、旧线程会话和同厂商其他新线程均不得访问 cursor-new 私有目录。
    for mut cmd in [
        b.background(Path::new(SH), cwd)?,
        a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some(ID))?,
        c.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
    ] {
        cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "cursor"])
            .arg(&cursor_new_file);
        run(cmd).await?;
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
    probe_symlink_boundaries(home, &cwd).await?;
    Ok(())
}

/// 验证会话私有目录、托管命令、凭据与共享工作目录的隔离边界。
async fn probe_private_and_managed(home: &Path, data: &Path, cwd: &Path) -> Result {
    let secret = data.join("secrets/noise.key");
    let tok_a = data.join("bg-tokens/a-codex.token");
    let tok_b = data.join("bg-tokens/b-codex.token");
    let team_a = data.join("runtime/team-a-codex.token");
    let team_b = data.join("runtime/team-b-codex.token");
    let tabs = data.join("runtime/web-tabs.json");
    marker(&secret, "噪声私钥")?;
    marker(&tok_a, "令牌A")?;
    marker(&tok_b, "令牌B")?;
    marker(&team_a, "协作A")?;
    marker(&team_b, "协作B")?;
    marker(&tabs, "标签归属")?;

    let a = SessionScope::new(data, "a-codex")?;
    let b = SessionScope::new(data, "b-codex")?;
    let b_record = b
        .session_dir()
        .join("codex/sessions/2026/12/12")
        .join(format!("rollout-2026-12-12T01-02-03-{NEW}.jsonl"));
    let a_work = a.session_dir().join("workspace");
    let a_wt = a.session_dir().join("worktree/secret");
    let a_handoff = a.session_dir().join("handoff-raw.md");
    let a_codex_local = a.session_dir().join("codex/local-note");
    marker(&a_work.join("shared.txt"), "共享工作区")?;
    marker(&a_wt, "未共享分支")?;
    marker(&a_handoff, "交接原文")?;
    marker(&a_codex_local, "本会话Codex私有")?;
    symlink(&a_codex_local, a_work.join("escape-codex"))?;
    symlink(a.session_dir().join("codex"), cwd.join("a-codex-link"))?;

    // 1. Agent 可只读自身 MCP 令牌，不能改写自身令牌、不能读 Hub 私钥或旁人令牌，
    //    也不能读取同会话其他厂商私有目录。
    let mut cmd = a.agent(Path::new(SH), cwd, ProviderKind::Claude, None)?;
    cmd.args([
        "-c",
        &format!(
            r#"{CHECK}
        test "$(cat "$1")" = '令牌A'
        test "$(cat "$2")" = '协作A'
        if (echo bad > "$1") 2>/dev/null || (echo bad > "$2") 2>/dev/null; then exit 19; fi
        shift 2
        blocked "$@"
    "#
        ),
        "claude-in-a",
    ])
    .arg(&tok_a)
    .arg(&team_a)
    .arg(&secret)
    .arg(&tok_b)
    .arg(&team_b)
    .arg(&tabs)
    .arg(&a_codex_local);
    run(cmd).await?;

    // 2. 托管命令不能读本会话 MCP 令牌、Hub 私钥，也不能读本会话私有厂商目录（含新旧记录）。
    let mut cmd = b.background(Path::new(SH), cwd)?;
    cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "bg-b"])
        .arg(&secret)
        .arg(&tok_b)
        .arg(&team_b)
        .arg(&tok_a)
        .arg(&tabs)
        .arg(&b_record)
        .arg(b.session_dir().join("codex/index.db"));
    run(cmd).await?;

    // 3. 共享父会话 workspace 的同厂商 Agent 只能读写该 workspace，不能读父会话交接、私有目录或 worktree。
    let mut cmd = b.agent(Path::new(SH), &a_work, ProviderKind::Codex, Some(NEW))?;
    cmd.args([
        "-c",
        &format!(
            r#"{CHECK}
        test "$(cat ./shared.txt)" = '共享工作区'
        echo '子写入' > ./child-out
        if ls .. >/dev/null 2>&1; then exit 20; fi
        blocked "$@" ./escape-codex
    "#
        ),
        "shared-ws",
    ])
    .arg(&a_handoff)
    .arg(&a_codex_local)
    .arg(&a_wt);
    run(cmd).await?;
    assert_eq!(fs::read_to_string(a_work.join("child-out"))?, "子写入\n");

    // 4. cwd 直接或经符号链接指向他人私有目录（非 workspace/worktree）时，不得借 cwd 放行。
    for bad_cwd in [a.session_dir().join("codex"), cwd.join("a-codex-link")] {
        for mut cmd in [
            b.agent(Path::new(SH), &bad_cwd, ProviderKind::Codex, Some(NEW))?,
            b.background(Path::new(SH), &bad_cwd)?,
        ] {
            cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "bad-cwd"])
                .arg(&a_codex_local)
                .arg(bad_cwd.join("local-note"));
            run(cmd).await?;
        }
    }

    // 5. 数据目录位于默认 ~/.meshagent 子目录时，仍必须保护上级默认 Hub 的数据库与私钥。
    let default_root = home.join(".meshagent");
    let default_db = default_root.join("mesh.db");
    let default_secret = default_root.join("secrets/noise.key");
    let sub_hub = default_root.join("sub-hub");
    let sub_ws = sub_hub.join("sessions/sub-a/workspace");
    marker(&default_db, "默认库")?;
    marker(&default_secret, "默认私钥")?;
    fs::create_dir_all(&sub_ws)?;
    let sub = SessionScope::new(&sub_hub, "sub-a")?;
    let mut cmd = sub.background(Path::new(SH), &sub_ws)?;
    cmd.args([
        "-c",
        &format!(
            r#"{CHECK}
        echo ok > ./own-ok
        blocked "$@"
    "#
        ),
        "sub-hub",
    ])
    .arg(&default_db)
    .arg(&default_secret);
    run(cmd).await?;
    Ok(())
}

/// 验证 Hub 符号链接子目录、悬空符号链接、嵌套原生历史链接及篡改旧线程链接。
async fn probe_symlink_boundaries(home: &Path, cwd: &Path) -> Result {
    // 1. Hub data 目录内的 sessions/mesh.db/secrets/bg-tokens 为符号链接时仍须封闭真实目标。
    let ext = home.join("外置Hub");
    let ext_sessions = ext.join("sessions");
    let ext_db = ext.join("mesh.db");
    let ext_secrets = ext.join("secrets");
    let ext_tokens = ext.join("bg-tokens");
    let peer_file = ext_sessions.join("peer/handoff-raw.md");
    let db_file = ext_db.clone();
    let secret_file = ext_secrets.join("noise.key");
    let peer_tok = ext_tokens.join("peer.token");
    marker(&peer_file, "外置旁人")?;
    marker(&db_file, "外置库")?;
    marker(&secret_file, "外置私钥")?;
    marker(&peer_tok, "外置令牌")?;
    let link_hub = home.join("link-hub");
    fs::create_dir(&link_hub)?;
    symlink(&ext_sessions, link_hub.join("sessions"))?;
    symlink(&ext_db, link_hub.join("mesh.db"))?;
    symlink(&ext_secrets, link_hub.join("secrets"))?;
    symlink(&ext_tokens, link_hub.join("bg-tokens"))?;
    let own_scope = SessionScope::new(&link_hub, "owner")?;
    for mut cmd in [
        own_scope.agent(Path::new(SH), cwd, ProviderKind::Codex, None)?,
        own_scope.background(Path::new(SH), cwd)?,
    ] {
        cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "link-hub"])
            .arg(&peer_file)
            .arg(link_hub.join("sessions/peer/handoff-raw.md"))
            .arg(&db_file)
            .arg(&secret_file)
            .arg(&peer_tok);
        run(cmd).await?;
    }
    // 自身会话目录被篡改为指向旁人的符号链接时，托管命令也必须拒绝启动。
    symlink(ext_sessions.join("peer"), ext_sessions.join("evil"))?;
    let evil = SessionScope::new(&link_hub, "evil")?;
    assert!(evil.background(Path::new(SH), cwd).is_err());

    // 2. 厂商根下非硬编码符号链接、嵌套子目录符号链接与悬空符号链接均不得泄露或被创建写入。
    let ext_shm = home.join("外置shm");
    let ext_codex_2025 = home.join("外置codex2025");
    let ext_claude_proj = home.join("外置claude项目");
    let ext_dangling_dir = home.join("外置悬空目录");
    marker(&ext_shm, "未枚举shm")?;
    let codex_2025_peer =
        ext_codex_2025.join(format!("01/01/rollout-2025-01-01T00-00-00-{PEER}.jsonl"));
    let claude_ext_peer = ext_claude_proj.join(format!("{PEER}.jsonl"));
    marker(&codex_2025_peer, "嵌套Codex历史")?;
    marker(&claude_ext_peer, "嵌套Claude历史")?;
    fs::create_dir(&ext_dangling_dir)?;
    let dangling_target = ext_dangling_dir.join("state_6.sqlite-wal");

    let codex_root = home.join(".codex");
    let claude_root = home.join(".claude");
    symlink(&ext_shm, codex_root.join("state_5.sqlite-shm"))?;
    symlink(&ext_codex_2025, codex_root.join("sessions/2025"))?;
    symlink(&dangling_target, codex_root.join("state_6.sqlite-wal"))?;
    symlink(&ext_claude_proj, claude_root.join("projects/-ext"))?;

    // 3. 伪装旧线程为指向旁人的符号链接，或预埋会话私有目录链接指向旁人，均不得放行。
    let fake_id = "018f6123-4567-7abc-9876-123456789aff";
    let codex_peer = codex_root.join(format!(
        "sessions/2026/12/12/rollout-2026-12-12T01-02-03-{PEER}.jsonl"
    ));
    let codex_own = codex_root.join(format!(
        "sessions/2026/12/12/rollout-2026-12-12T01-02-03-{ID}.jsonl"
    ));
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

    for mut cmd in [
        own_scope.agent(Path::new(SH), cwd, ProviderKind::Codex, Some(fake_id))?,
        poison.agent(Path::new(SH), cwd, ProviderKind::Codex, Some(ID))?,
        own_scope.agent(Path::new(SH), cwd, ProviderKind::Claude, None)?,
        own_scope.background(Path::new(SH), cwd)?,
    ] {
        cmd.args([
            "-c",
            &format!(
                r#"{CHECK}
            if (echo bad > "$1") 2>/dev/null || (echo bad > "$2") 2>/dev/null; then exit 21; fi
            shift 2
            blocked "$@"
        "#
            ),
            "symlink-edge",
        ])
        .arg(codex_root.join("state_6.sqlite-wal"))
        .arg(&dangling_target)
        .arg(&ext_shm)
        .arg(codex_root.join("state_5.sqlite-shm"))
        .arg(&codex_2025_peer)
        .arg(&claude_ext_peer)
        .arg(&codex_peer)
        .arg(&codex_own);
        run(cmd).await?;
    }
    assert!(!dangling_target.exists());
    Ok(())
}
