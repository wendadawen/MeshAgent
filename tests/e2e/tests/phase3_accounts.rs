//! 第 3 阶段端到端测试：多账号隔离、私有密钥不泄露、防国内直连强拦截、会话中途无损换号与多桶额度归属。

mod common;

use common::{EVENT_TIMEOUT, TempDir, connect, send_text, wait_for_event};
use mesh_connector::{ConnectorError, HubConnector};
use mesh_protocol::{
    AccountProfile, Command, ErrorCode, Event, ProviderKind, ProxyEntry, QuotaSource, Reply,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 本地回环模拟 HTTP 出口代理，按指定国家代码返回 Cloudflare trace 响应。
async fn spawn_mock_proxy(
    country: &'static str,
) -> Result<(String, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定模拟代理失败: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("读取模拟代理地址失败: {e}"))?;
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let body = format!("fl=1\nloc={country}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    Ok((format!("http://{addr}"), handle))
}

#[tokio::test]
async fn multi_account_egress_guard_handoff_and_quota_attribution() -> Result<(), String> {
    let (cn_proxy, cn_task) = spawn_mock_proxy("CN").await?;
    let (us_proxy, us_task) = spawn_mock_proxy("US").await?;

    let dir = TempDir::create()?;
    let running = common::Running::boot(dir.path()).await?;
    let (pool, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-p3",
    )
    .await?;

    // 1. 代理池配置与出口实测（CN 拦截 / US 放行）
    let us_endpoint = us_proxy.trim_start_matches("http://").to_owned();
    let reply = pool
        .send_command(
            "e2e-p3",
            Command::UpdateHubSettings {
                name: None,
                idle_minutes: None,
                enabled_models: None,
                relay_url: None,
                proxies: Some(vec![ProxyEntry {
                    id: String::new(),
                    name: "美国测试节点".into(),
                    scheme: "http".into(),
                    endpoint: us_endpoint,
                }]),
                auto_compact: None,
            },
        )
        .await
        .map_err(|e| format!("保存代理池失败: {e}"))?;
    assert!(matches!(reply, Reply::HubSettings(ref s) if s.proxies.len() == 1));

    let cn_check = pool
        .send_command(
            "e2e-p3",
            Command::TestProxy {
                proxy_url: cn_proxy.clone(),
                block_cn_direct: true,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    assert!(matches!(cn_check, Reply::ProxyCheck { ok: false, .. }));

    let us_check = pool
        .send_command(
            "e2e-p3",
            Command::TestProxy {
                proxy_url: us_proxy.clone(),
                block_cn_direct: true,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    assert!(matches!(
        us_check,
        Reply::ProxyCheck {
            ok: true,
            exit_country: Some(ref c),
            ..
        } if c == "US"
    ));

    // 2. 创建 3 个隔离账号：A（带密钥）、B（绑定 CN 代理 + 防国内直连）、C（绑定 US 代理 + 防国内直连）
    let save = |label: &str, proxy: Option<String>, block_cn: bool, key: Option<&str>| {
        let pool = &pool;
        let profile = AccountProfile {
            id: String::new(),
            provider: ProviderKind::Mock,
            label: label.to_owned(),
            home_dir: None,
            api_base_url: None,
            has_api_key: false,
            proxy_url: proxy,
            block_cn_direct: block_cn,
        };
        let api_key = key.map(str::to_owned);
        async move {
            let reply = pool
                .send_command("e2e-p3", Command::SaveAccount { profile, api_key })
                .await
                .map_err(|e| format!("保存账号失败: {e}"))?;
            match reply {
                Reply::Account(acct) => Ok(acct),
                other => Err(format!("保存账号返回类型不符: {other:?}")),
            }
        }
    };

    let acct_a = save("工作号A", None, false, Some("sk-secret-a")).await?;
    let acct_b_cn = save("国内高危号B", Some(cn_proxy), true, None).await?;
    let acct_c_us = save("海外安全号C", Some(us_proxy), true, None).await?;
    assert!(acct_a.has_api_key);
    assert!(acct_a.home_dir.is_some());

    // 确认 ListAccounts 绝不包含明文密钥
    let Reply::Accounts { accounts } = pool
        .send_command("e2e-p3", Command::ListAccounts)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("ListAccounts 返回类型不符".into());
    };
    assert_eq!(accounts.len(), 3);
    let debug_repr = format!("{accounts:?}");
    assert!(!debug_repr.contains("sk-secret-a"));

    // 3. 绑定 CN 代理且开启防国内直连的会话必须被强拦截（EgressBlocked）
    let Reply::Session(cn_session) = pool
        .send_command(
            "e2e-p3",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                account_id: Some(acct_b_cn.id.clone()),
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                cwd: None,
                title: Some("防直连验证".into()),
                permission: None,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("创建 CN 验证会话失败".into());
    };
    let blocked = pool
        .send_command(
            "e2e-p3",
            Command::SendMessage {
                session_id: cn_session.id,
                text: "应当被拦截".into(),
                images: Vec::new(),
                steer: false,
                idempotency_key: None,
            },
        )
        .await
        .expect_err("CN 出口必须拦截");
    assert!(matches!(
        blocked,
        ConnectorError::Remote(ref e) if e.code == ErrorCode::EgressBlocked
    ));

    // 4. 在账号 A 上跑第 1 轮，然后中途无损切换至海外安全账号 C 跑第 2 轮
    let Reply::Session(session) = pool
        .send_command(
            "e2e-p3",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                account_id: Some(acct_a.id.clone()),
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                cwd: None,
                title: Some("中途换号会话".into()),
                permission: None,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("创建会话失败".into());
    };
    let sid = session.id.clone();

    send_text(&pool, "e2e-p3", &sid, "第一轮上下文锚点XYZ", false).await?;
    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let Reply::Session(switched) = pool
        .send_command(
            "e2e-p3",
            Command::SwitchSessionAgent {
                session_id: sid.clone(),
                provider: ProviderKind::Mock,
                account_id: Some(acct_c_us.id.clone()),
                model: None,
                effort: None,
                fast: false,
                thinking: false,
            },
        )
        .await
        .map_err(|e| format!("中途切换账号失败: {e}"))?
    else {
        return Err("SwitchSessionAgent 返回类型不符".into());
    };
    assert_eq!(switched.account_id.as_deref(), Some(acct_c_us.id.as_str()));
    assert!(switched.external_id.is_none());

    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(env.event, Event::AgentSwitched { .. })
    })
    .await?;

    // 第 2 轮在新账号 C 上执行，Mock 驱动会回显收到的交接上下文，验证第一轮锚点已无损传给新账号
    send_text(&pool, "e2e-p3", &sid, "第二轮继续", false).await?;
    let mut second_turn_text = String::new();
    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        if env.session_id.as_deref() != Some(sid.as_str()) {
            return false;
        }
        if let Event::TextDelta { ref text } = env.event {
            second_turn_text.push_str(text);
        }
        matches!(
            env.event,
            Event::TurnFinished {
                ok: true,
                account_id: Some(ref id),
                ..
            } if id == &acct_c_us.id
        )
    })
    .await?;
    assert!(
        second_turn_text.contains("第一轮上下文锚点XYZ"),
        "切换后的新账号未收到上下文交接内容，实际回复: {second_turn_text}"
    );

    // 5. 多桶额度统计按轮次精准归属到实际执行账号（A 1 轮，C 1 轮，且诚实标为本地统计）
    let Reply::Quotas { quotas } = pool
        .send_command(
            "e2e-p3",
            Command::ProbeAccountQuotas {
                provider: Some(ProviderKind::Mock),
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("ProbeAccountQuotas 返回类型不符".into());
    };
    let qa = quotas
        .iter()
        .find(|q| q.account_id.as_deref() == Some(acct_a.id.as_str()))
        .ok_or("未找到账号 A 额度")?;
    let qc = quotas
        .iter()
        .find(|q| q.account_id.as_deref() == Some(acct_c_us.id.as_str()))
        .ok_or("未找到账号 C 额度")?;
    assert_eq!(qa.buckets[0].source, QuotaSource::LocalStats);
    assert_eq!(qa.buckets[0].turns, 1);
    assert_eq!(qc.buckets[0].turns, 1);
    assert!(qa.buckets[0].remaining_percent.is_none());

    let _ = pool.disconnect("e2e-p3").await;
    cn_task.abort();
    us_task.abort();
    Ok(())
}
