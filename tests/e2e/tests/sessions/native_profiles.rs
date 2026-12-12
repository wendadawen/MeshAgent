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
    for mut cmd in [
        b.agent(Path::new(SH), cwd, ProviderKind::Cursor, None)?,
        a.agent(Path::new(SH), cwd, ProviderKind::Cursor, Some("../bad"))?,
        a.background(Path::new(SH), cwd)?,
    ] {
        cmd.args(["-c", &format!("{CHECK}blocked \"$@\""), "cursor"])
            .arg(&own)
            .arg(&peer);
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
    Ok(())
}
