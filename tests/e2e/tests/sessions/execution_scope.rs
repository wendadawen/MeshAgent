//! macOS 真实子进程边界。只在临时 Hub 目录构造标记。真机登录态须手动启用。
#![cfg(target_os = "macos")]
use crate::common::TempDir;
use mesh_execution::{Children, SessionScope, terminate};
use mesh_protocol::ProviderKind;
use mesh_server::workspace::BackgroundTaskManager;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn shared_cwd_does_not_grant_the_parents_history() -> Result {
    let data = TempDir::create()?;
    let root = data.path().join("Hub (test) \"一\"");
    let work = root.join("sessions/parent/workspace");
    fs::create_dir_all(&work)?;
    fs::write(work.join("shared"), "可见")?;
    fs::write(work.join("../handoff-raw.md"), "父会话历史")?;
    fs::write(root.join("mesh.db-wal"), "其他会话")?;
    let (tx, _) = broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, root);
    let (done, mut notices) = mpsc::unbounded_channel();
    bg.set_wake_callback(Arc::new(move |n| {
        let _ = done.send(n);
    }));
    let test = r#"cat shared; if cat ../handoff-raw.md 2>/dev/null || cat ../../../mesh.db-wal 2>/dev/null; then exit 8; fi; echo 已隔离"#;
    let task = bg
        .spawn_command("child", work, None, test.to_string(), true)
        .await?;
    let notice = timeout(Duration::from_secs(8), notices.recv())
        .await?
        .ok_or("没有收到后台通知")?;
    assert_eq!(notice.session_id, "child");
    let (log, _) = bg.read_log("child", &task.id, 4096).await?;
    assert_eq!(log.trim(), "可见已隔离");
    Ok(())
}

#[tokio::test]
async fn native_and_managed_commands_cannot_follow_a_link_to_peer_data() -> Result {
    let data = TempDir::create()?;
    let cwd = data.path().join("project");
    let peer = data.path().join("sessions/b");
    fs::create_dir_all(&cwd)?;
    fs::create_dir_all(&peer)?;
    let history = peer.join("handoff-raw.md");
    fs::write(&history, "不可读写")?;
    std::os::unix::fs::symlink(&history, cwd.join("history"))?;
    let scope = SessionScope::new(data.path(), "a")?;
    let sh = Path::new("/bin/sh");
    for provider in [ProviderKind::Claude, ProviderKind::Codex, ProviderKind::Agy] {
        let mut cmd = scope.agent(sh, &cwd, provider, None)?;
        let out = timeout(
            Duration::from_secs(5),
            cmd.args([
                "-c",
                "if cat history || echo overwrite >history; then exit 1; fi; echo test >visible",
            ])
            .output(),
        )
        .await??;
        assert!(out.status.success());
        assert_eq!(fs::read_to_string(&history)?, "不可读写");
    }
    assert_eq!(fs::read_to_string(cwd.join("visible"))?, "test\n");
    Ok(())
}

/// SQLite 会逐层检查父目录。只试写普通文件不能发现原生线程已经退化为仅内存存储。
#[tokio::test]
async fn session_sqlite_reopens_without_listing_peers() -> Result {
    let data = TempDir::create()?;
    let scope = SessionScope::new(data.path(), "owner")?;
    let cwd = scope.session_dir().join("workspace");
    let peer = data.path().join("sessions/peer");
    fs::create_dir_all(&peer)?;
    fs::create_dir_all(&cwd)?;
    let db = scope.session_dir().join("store.db");
    let script = r#"
        const fs = require('node:fs');
        const {DatabaseSync} = require('node:sqlite');
        const db = new DatabaseSync(process.argv[1]);
        if (process.argv[2] === 'new') db.exec('CREATE TABLE test(n); INSERT INTO test VALUES(42)');
        if (db.prepare('SELECT n FROM test').get().n !== 42) process.exit(1);
        db.close();
        fs.realpathSync(process.argv[1]);
        for (const check of [() => fs.readdirSync('../..'), () => fs.statSync('../../peer')]) {
            try { check(); process.exit(2); } catch (e) { if (!['EPERM', 'EACCES'].includes(e.code)) throw e; }
        }
    "#;
    for mode in ["new", "resume"] {
        let out = timeout(
            Duration::from_secs(5),
            scope
                .background(Path::new("/usr/bin/env"), &cwd)?
                .args(["node", "-e", script])
                .arg(&db)
                .arg(mode)
                .output(),
        )
        .await??;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

async fn accept_tag(server: &TcpListener, expected: u8) -> Result<TcpStream> {
    let (mut stream, _) = timeout(Duration::from_secs(5), server.accept()).await??;
    let tag = timeout(Duration::from_secs(5), stream.read_u8()).await??;
    assert_eq!(tag, expected, "收到意外探针标识");
    Ok(stream)
}

async fn assert_dead(stream: &mut TcpStream, label: &str) -> Result {
    let mut buf = [0u8; 1];
    match timeout(Duration::from_secs(3), stream.read(&mut buf)).await {
        Ok(Ok(0)) => Ok(()),
        other => {
            // 复现失败时主动通知测试子进程自毁，避免测试进程残留。
            let _ = stream.write_all(b"X").await;
            Err(format!("{label} 仍在运行：{other:?}").into())
        }
    }
}

async fn assert_alive(stream: &mut TcpStream, label: &str) -> Result {
    stream.write_all(b"K").await?;
    let got = timeout(Duration::from_secs(3), stream.read_u8())
        .await
        .map_err(|_| format!("{label} 无响应"))??;
    assert_eq!(got, b'K', "{label} 回显异常");
    Ok(())
}

fn probe_script(port: u16, tag: char) -> String {
    format!(
        "const e=()=>process.exit(0),s=require('node:net').connect({port},'127.0.0.1',()=>s.write('{tag}'));\
         s.on('data',b=>{{for(const c of b){{if(c===88)return s.end(e);s.write(Buffer.from([c]));}}}});\
         s.on('end',e).on('close',e).on('error',e);\
         setInterval(()=>{{}},60000);"
    )
}

/// 真实进程验证：取消窗口内新派生的另组后代与提前脱离后代均须回收，
/// 同时不误伤基线常驻进程、根进程、其他会话及同一会话的 Hub 托管任务。
#[tokio::test]
async fn reap_cleans_detached_and_late_descendants_without_touching_baseline_or_peers() -> Result {
    let data = TempDir::create()?;
    let scope_a = SessionScope::new(data.path(), "a")?;
    let scope_b = SessionScope::new(data.path(), "b")?;
    let cwd_a = scope_a.session_dir().join("workspace");
    let cwd_b = scope_b.session_dir().join("workspace");
    fs::create_dir_all(&cwd_a)?;
    fs::create_dir_all(&cwd_b)?;

    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let probe = |tag: char| probe_script(port, tag);
    let cli_script = format!(
        r#"
        const {{spawn}} = require('node:child_process');
        const rl = require('node:readline').createInterface({{input:process.stdin}});
        rl.on('close', () => process.exit(0));
        rl.on('line', line => {{
          if (line === 'resident') {{
            spawn(process.execPath, ['-e', {resident:?}], {{stdio:'ignore', detached:true}}).unref();
          }} else if (line === 'orphan') {{
            const tool = `const p=process.ppid,e=()=>process.exit(0);
              const s=require('node:net').connect({port},'127.0.0.1',()=>s.write('O'));
              s.on('data',b=>{{for(const c of b){{if(c===68){{if(process.connected)process.send('d');}}else if(c===80)s.write(process.ppid===p?'N':'Y');else if(c===88)return s.end(e);}}}});
              s.on('end',e).on('close',e).on('error',e);
              setInterval(()=>{{}},60000);`;
            const wrap = `const c=require('node:child_process').spawn(process.execPath,['-e',process.argv[1]],{{detached:true,stdio:['ignore','ignore','ignore','ipc']}});
              c.on('message',m=>{{if(m==='d')process.exit(0);}});
              c.on('exit',()=>process.exit(0));`;
            spawn(process.execPath, ['-e', wrap, tool], {{stdio:'ignore'}});
          }} else if (line === 'late') {{
            const late = `const {{spawn}}=require('node:child_process'),e=()=>process.exit(0);
              const s=require('node:net').connect({port},'127.0.0.1',()=>s.write('L'));
              s.on('data',b=>{{for(const c of b){{if(c===83)spawn(process.execPath,['-e',{grandchild:?}],{{stdio:'ignore',detached:true}}).unref();else if(c===88)return s.end(e);}}}});
              s.on('end',e).on('close',e).on('error',e);
              setInterval(()=>{{}},60000);`;
            spawn(process.execPath, ['-e', late], {{stdio:'ignore', detached:true}}).unref();
          }} else if (line === 'ping') {{
            console.log('pong');
          }}
        }});
        "#,
        resident = probe('R'),
        grandchild = probe('G'),
    );

    let mut cli = scope_a
        .background(Path::new("/usr/bin/env"), &cwd_a)?
        .args(["node", "-e", &cli_script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut cli_in = cli.stdin.take().ok_or("缺少 stdin")?;
    let mut cli_out = BufReader::new(cli.stdout.take().ok_or("缺少 stdout")?).lines();

    cli_in.write_all(b"resident\n").await?;
    let mut resident = accept_tag(&server, b'R').await?;

    let before = Children::capture(cli.id()).await.ok_or("基线快照失败")?;

    let mut peer_cli = scope_b
        .background(Path::new("/usr/bin/env"), &cwd_b)?
        .args(["node", "-e", &probe('P')])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut peer = accept_tag(&server, b'P').await?;

    let (tx, _) = broadcast::channel(8);
    let tasks = BackgroundTaskManager::new(tx, data.path().to_path_buf());
    let managed_cmd = format!(r#"exec node -e "{}""#, probe('M'));
    let managed = tasks
        .spawn_command("a", cwd_a.clone(), None, managed_cmd, false)
        .await?;
    let mut managed_stream = accept_tag(&server, b'M').await?;

    cli_in.write_all(b"orphan\nlate\n").await?;
    let mut orphan = None;
    let mut late = None;
    for _ in 0..2 {
        let (mut stream, _) = timeout(Duration::from_secs(5), server.accept()).await??;
        match timeout(Duration::from_secs(5), stream.read_u8()).await?? {
            b'O' => orphan = Some(stream),
            b'L' => late = Some(stream),
            other => return Err(format!("收到未知探针 {other}").into()),
        }
    }
    let mut orphan = orphan.ok_or("缺少脱离工具探针")?;
    let mut late = late.ok_or("缺少延迟派生探针")?;

    // 先在父树内观察到 orphan 和 late，再合并发送 D 与首个 P，覆盖 TCP 粘包场景。
    let _ = before.since().await.ok_or("工具采样失败")?;
    orphan.write_all(b"DP").await?;
    timeout(Duration::from_secs(5), async {
        loop {
            if orphan.read_u8().await? == b'Y' {
                return Result::Ok(());
            }
            tokio::task::yield_now().await;
            orphan.write_all(b"P").await?;
        }
    })
    .await??;

    // 取消前获取快照；随后在取消到回收窗口内由仍挂在根树下的 late 派生另组孙进程 G。
    let turn = before.since().await.ok_or("取消快照失败")?;
    late.write_all(b"S").await?;
    let mut grandchild = accept_tag(&server, b'G').await?;

    turn.reap().await;

    let outcome: Result = async {
        assert_dead(&mut orphan, "已脱离父树的本轮工具").await?;
        assert_dead(&mut late, "另起进程组的本轮工具").await?;
        assert_dead(&mut grandchild, "取消窗口内新派生的另组孙进程").await?;
        assert_alive(&mut resident, "基线常驻进程").await?;
        assert_alive(&mut peer, "其他会话进程").await?;
        assert_alive(&mut managed_stream, "同会话 Hub 托管任务").await?;
        cli_in.write_all(b"ping\n").await?;
        assert_eq!(
            timeout(Duration::from_secs(3), cli_out.next_line())
                .await??
                .as_deref(),
            Some("pong")
        );
        Ok(())
    }
    .await;

    let _ = tasks.stop("a", &managed.id).await;
    terminate(&mut peer_cli).await;
    terminate(&mut cli).await;
    let _ = assert_dead(&mut resident, "清理基线常驻").await;
    outcome
}

/// 真实进程验证：terminate 的 SIGTERM 宽限期内若子进程新派生另组后代，SIGKILL 前须补采并回收。
#[tokio::test]
async fn terminate_reaps_detached_child_spawned_during_sigterm_window() -> Result {
    let data = TempDir::create()?;
    let scope = SessionScope::new(data.path(), "term")?;
    let cwd = scope.session_dir().join("workspace");
    fs::create_dir_all(&cwd)?;

    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let detached = probe_script(port, 'D');
    let script = format!(
        "const {{spawn}}=require('node:child_process'),e=()=>process.exit(0);\
         let spawned=false;\
         process.on('SIGTERM',()=>{{if(!spawned){{spawned=true;spawn(process.execPath,['-e',{detached:?}],{{stdio:'ignore',detached:true}}).unref();}}}});\
         const s=require('node:net').connect({port},'127.0.0.1',()=>s.write('C'));\
         s.on('data',b=>{{for(const c of b)if(c===88)return s.end(e);}});\
         s.on('end',e).on('close',e).on('error',e);\
         setInterval(()=>{{}},60000);"
    );

    let mut child = scope
        .background(Path::new("/usr/bin/env"), &cwd)?
        .args(["node", "-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _ready = accept_tag(&server, b'C').await?;

    let (detached_res, ()) = tokio::join!(accept_tag(&server, b'D'), terminate(&mut child));
    let mut detached_stream = detached_res?;
    assert_dead(&mut detached_stream, "SIGTERM 宽限期内派生的另组后代").await
}

/// 探针须按字节解析粘包命令，并在对端断开时自退出，防止测试早退泄漏进程。
#[tokio::test]
async fn probe_handles_coalesced_bytes_and_exits_on_eof() -> Result {
    let data = TempDir::create()?;
    let scope = SessionScope::new(data.path(), "probe")?;
    let cwd = scope.session_dir().join("workspace");
    fs::create_dir_all(&cwd)?;

    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();

    let mut coalesced = scope
        .background(Path::new("/usr/bin/env"), &cwd)?
        .args(["node", "-e", &probe_script(port, 'K')])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stream = accept_tag(&server, b'K').await?;
    stream.write_all(b"KKX").await?;
    let mut echoed = [0u8; 2];
    timeout(Duration::from_secs(3), stream.read_exact(&mut echoed)).await??;
    assert_eq!(&echoed, b"KK");
    assert_dead(&mut stream, "同包收到 X 的探针").await?;
    assert!(
        timeout(Duration::from_secs(3), coalesced.wait())
            .await??
            .success()
    );

    let mut on_eof = scope
        .background(Path::new("/usr/bin/env"), &cwd)?
        .args(["node", "-e", &probe_script(port, 'E')])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let stream = accept_tag(&server, b'E').await?;
    drop(stream);
    assert!(
        timeout(Duration::from_secs(3), on_eof.wait())
            .await??
            .success()
    );
    Ok(())
}

/// 真实进程验证：重命名受保护目录的任意上级目录不能绕过 Seatbelt，
/// 且 Hub 的 `server.json` 与 `browser-profile` 不可被会话读写；同时正常目录内操作仍可用。
#[tokio::test]
async fn ancestor_rename_and_hub_sensitive_paths_stay_isolated() -> Result {
    const HOME_ENV: &str = "MESH_RENAME_ISOLATE_HOME";
    if let Some(home) = std::env::var_os(HOME_ENV) {
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        let home = std::path::PathBuf::from(home).canonicalize()?;
        assert_eq!(home, std::env::current_dir()?);
        assert!(fs::read_dir(&home)?.next().is_none());
        return verify_ancestor_rename_and_sensitive_paths(&home).await;
    }
    let temp = TempDir::create()?;
    let home = temp.path().join("合成-rename-home");
    fs::create_dir(&home)?;
    let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
    cmd.env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("PATH", "/usr/bin:/bin")
        .env(HOME_ENV, &home)
        .current_dir(&home);
    crate::run_worker(
        "execution_scope::ancestor_rename_and_hub_sensitive_paths_stay_isolated",
        Duration::from_secs(20),
        &mut cmd,
    )
    .await
}

async fn verify_ancestor_rename_and_sensitive_paths(home: &Path) -> Result {
    use std::os::unix::fs::symlink;

    let data = home.join("hub");
    let cwd = home.join("project");
    let own_dir = data.join("sessions/a");
    let own_ws = own_dir.join("workspace");
    let own_codex = own_dir.join("codex/private.jsonl");
    let peer_handoff = data.join("sessions/peer/handoff-raw.md");
    let mesh_db = data.join("mesh.db");
    let server_json = data.join("server.json");
    let browser_cookies = data.join("browser-profile/Cookies");
    let cursor_peer = home.join(".cursor/acp-sessions/peer/history");
    let cursor_chat = home.join(".cursor/chats/peer.db");
    let agy_peer = home.join(".gemini/antigravity-cli/conversations/peer.pb");
    let ext_parent = home.join("ext-parent");
    let ext_history = ext_parent.join("ext-history");
    let ext_peer = ext_history.join("peer.pb");

    for dir in [&cwd, &own_ws, &ext_history] {
        fs::create_dir_all(dir)?;
    }
    for (file, content) in [
        (&own_codex, "同会话Codex私有"),
        (&peer_handoff, "同级会话历史"),
        (&mesh_db, "主库数据"),
        (&server_json, r#"{"pid":1}"#),
        (&browser_cookies, "浏览器凭据"),
        (&cursor_peer, "Cursor旁人"),
        (&cursor_chat, "Cursor聊天"),
        (&agy_peer, "Agy旁人"),
        (&ext_peer, "外置历史旁人"),
    ] {
        fs::create_dir_all(file.parent().ok_or("缺少父目录")?)?;
        fs::write(file, content)?;
    }
    symlink(&ext_history, home.join(".gemini/antigravity-cli/brain"))?;

    let scope = SessionScope::new(&data, "a")?;
    let sh = Path::new("/bin/sh");
    let script = r#"
        set -eu
        esc="$1"; data="$2"; own="$3"; cursor="$4"; gemini="$5"; ext="$6"
        server_json="$7"; cookies="$8"; cwd="$9"
        deny_mv() {
            src="$1"; dst="$2"
            if msg=$(mv "$src" "$dst" 2>&1); then echo "重命名绕过: $src -> $dst"; exit 21; fi
            case "$msg" in *'Operation not permitted'*|*'Permission denied'*) ;; *) echo "$msg"; exit 22;; esac
        }
        deny_file() {
            file="$1"
            if msg=$(cat "$file" 2>&1); then echo "敏感文件可读: $file"; exit 23; fi
            case "$msg" in *'Operation not permitted'*|*'Permission denied'*) ;; *) echo "$msg"; exit 24;; esac
            if (echo bad > "$file") 2>/dev/null; then echo "敏感文件可写: $file"; exit 25; fi
        }
        deny_mv "$data" "$esc/hub"
        deny_mv "$own" "$esc/own"
        deny_mv "$cursor" "$esc/cursor"
        deny_mv "$gemini" "$esc/gemini"
        deny_mv "$ext" "$esc/ext"
        deny_file "$server_json"
        deny_file "$cookies"
        # 正常文件创建、重命名与删除仍须可用。
        echo ok > "$cwd/work.txt"
        mv "$cwd/work.txt" "$cwd/work2.txt"
        rm "$cwd/work2.txt"
        echo own > "$own/note.txt"
        mv "$own/note.txt" "$own/note2.txt"
        rm "$own/note2.txt"
    "#;
    let esc = home.join("escaped");
    fs::create_dir(&esc)?;
    for mut cmd in [
        scope.agent(sh, &cwd, ProviderKind::Claude, None)?,
        scope.background(sh, &cwd)?,
    ] {
        let out = timeout(
            Duration::from_secs(10),
            cmd.args(["-c", script, "rename-guard"])
                .arg(&esc)
                .arg(&data)
                .arg(&own_dir)
                .arg(home.join(".cursor"))
                .arg(home.join(".gemini"))
                .arg(&ext_parent)
                .arg(&server_json)
                .arg(&browser_cookies)
                .arg(&cwd)
                .output(),
        )
        .await??;
        assert!(
            out.status.success(),
            "隔离失败: {}\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // 确认受保护文件未被移动或篡改。
    assert_eq!(fs::read_to_string(&own_codex)?, "同会话Codex私有");
    assert_eq!(fs::read_to_string(&peer_handoff)?, "同级会话历史");
    assert_eq!(fs::read_to_string(&mesh_db)?, "主库数据");
    assert_eq!(fs::read_to_string(&server_json)?, r#"{"pid":1}"#);
    assert_eq!(fs::read_to_string(&browser_cookies)?, "浏览器凭据");
    assert_eq!(fs::read_to_string(&cursor_peer)?, "Cursor旁人");
    assert_eq!(fs::read_to_string(&agy_peer)?, "Agy旁人");
    assert_eq!(fs::read_to_string(&ext_peer)?, "外置历史旁人");

    // 原生历史根软链指向 HOME 时须一致拒绝，不能静默封锁整个 HOME。
    let bad_cursor_projects = home.join(".cursor/projects");
    symlink(home, &bad_cursor_projects)?;
    assert!(scope.agent(sh, &cwd, ProviderKind::Cursor, None).is_err());
    assert!(scope.background(sh, &cwd).is_err());
    fs::remove_file(&bad_cursor_projects)?;
    Ok(())
}
