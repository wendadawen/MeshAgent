//! 真实子进程回收边界回归：验证取消与终止时另起进程组及脱离后代均可被回收，且不误伤同会话托管任务与其他会话。
#![cfg(unix)]
use crate::common::temp_dir;
use mesh_execution::{Children, background_command, terminate};
use mesh_server::workspace::BackgroundTaskManager;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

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
    let data = temp_dir()?;
    let cwd_a = data.path().join("sessions/a/workspace");
    let cwd_b = data.path().join("sessions/b/workspace");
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

    let mut cli = background_command(Path::new("/usr/bin/env"), &cwd_a)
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

    let mut peer_cli = background_command(Path::new("/usr/bin/env"), &cwd_b)
        .args(["node", "-e", &probe('P')])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut peer = accept_tag(&server, b'P').await?;

    let (tx, _) = broadcast::channel(8);
    let tasks = BackgroundTaskManager::new(tx, data.path().to_path_buf());
    let outcome: Result = async {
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
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                if orphan.read_u8().await? == b'Y' {
                    return Result::Ok(());
                }
                tick.tick().await;
                orphan.write_all(b"P").await?;
            }
        })
        .await??;

        // 取消前获取快照；随后在取消到回收窗口内由仍挂在根树下的 late 派生另组孙进程 G。
        let turn = before.since().await.ok_or("取消快照失败")?;
        late.write_all(b"S").await?;
        let mut grandchild = accept_tag(&server, b'G').await?;

        turn.reap().await;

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
        let _ = tasks.stop("a", &managed.id).await;
        Ok(())
    }
    .await;

    tasks.shutdown().await;
    terminate(&mut peer_cli).await;
    terminate(&mut cli).await;
    let _ = assert_dead(&mut resident, "清理基线常驻").await;
    outcome
}

/// 真实进程验证：terminate 的 SIGTERM 宽限期内若子进程新派生另组后代，SIGKILL 前须补采并回收。
#[tokio::test]
async fn terminate_reaps_detached_child_spawned_during_sigterm_window() -> Result {
    let data = temp_dir()?;
    let cwd = data.path().join("sessions/term/workspace");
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

    let mut child = background_command(Path::new("/usr/bin/env"), &cwd)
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
    let data = temp_dir()?;
    let cwd = data.path().join("sessions/probe/workspace");
    fs::create_dir_all(&cwd)?;

    let server = TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();

    let mut coalesced = background_command(Path::new("/usr/bin/env"), &cwd)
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

    let mut on_eof = background_command(Path::new("/usr/bin/env"), &cwd)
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
