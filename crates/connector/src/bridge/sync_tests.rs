//! Hub 名称修订号安全边界与 `slot_gen` 代际隔离回归测试。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Command, Event, HubSettings, Reply};

use super::tests::{TempHubEnv, connected_state, spawn_forwarder};
use super::{BridgeEventDto, HubClient};
use crate::traits::ConnectionState;

#[tokio::test]
async fn removed_slot_without_latest_hub_name_never_mints_rev_or_overwrites_store()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("no-mint-rev");
    env.save_hub("h1", "重配后的新名")?;

    // 插入测试槽位（状态为 Connected），再在收到 RPC 后移除槽位清空 hub_names，模拟并发删槽。
    let mut rpc_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "旧连接名", 1, 1));
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    let pool_for_reply = Arc::clone(&env.pool);
    let reply_task = tokio::spawn(async move {
        let rpc = rpc_rx.recv().await.expect("应收到 GetHubSettings");
        // 先移除槽位使 latest_hub_name 返回 None，再返回滞后的旧名称设置。
        pool_for_reply.remove_test_slot("h1");
        let _ = rpc.reply_tx.send(Ok(Reply::HubSettings(HubSettings {
            name: "已移除槽位的旧名".into(),
            idle_minutes: 30,
            delegated_models: Default::default(),
            relay_url: None,
            auto_compact: Default::default(),
            browser_mcp_enabled: true,
            model_prefs: Default::default(),
        })));
    });

    let reply = client.send_command("h1", Command::GetHubSettings).await?;
    assert!(matches!(reply, Reply::HubSettings(_)));
    reply_task.await?;

    // latest_hub_name 为 None 时必须跳过落盘，绝不铸造新修订号覆写重配名称。
    assert_eq!(env.store.list()?[0].name, "重配后的新名");
    Ok(())
}

#[tokio::test]
async fn forwarder_filters_stale_slot_gen_events_after_remove_and_immediate_repair()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("slot-gen-bridge");
    env.save_hub("h1", "新配对主机")?;
    let _old_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "旧主机", 5, 1));
    let old_gen = env.pool.active_slot_gen("h1").expect("旧槽位代际");

    let (mut out_rx, task) = spawn_forwarder(&env).await;

    // 模拟删除 h1 后立即以同 hub_id 重配新槽位，期间旧代际滞留的各类帧仍在广播通道中。
    env.pool.remove_test_slot("h1");
    let _new_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "新配对主机", 1, 1));
    let new_gen = env.pool.active_slot_gen("h1").expect("新槽位代际");
    assert_ne!(old_gen, new_gen);

    env.pool.send_test_envelope_with_gen(
        "h1",
        old_gen,
        6,
        Some("s-old"),
        Event::TextDelta {
            text: "旧连接泄漏".into(),
        },
    );
    env.pool.send_test_state_with_gen(
        "h1",
        old_gen,
        ConnectionState::Disconnected { reason: None },
    );
    env.pool
        .send_test_state_with_gen("h1", old_gen, connected_state("h1", "旧主机", 9, 1));

    // 仅新代际的事件应被转发。
    env.pool
        .send_test_state_with_gen("h1", new_gen, connected_state("h1", "新配对主机", 1, 1));
    env.pool.send_test_envelope_with_gen(
        "h1",
        new_gen,
        2,
        Some("s-new"),
        Event::TextDelta {
            text: "新连接正常".into(),
        },
    );

    let first = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到新代际 StateChanged")?;
    assert!(matches!(
        first,
        BridgeEventDto::StateChanged {
            ref hub_id,
            connection: ConnectionState::Connected { latest_seq: 1, .. },
        } if hub_id == "h1"
    ));
    let second = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到新代际 Envelope")?;
    assert!(matches!(
        second,
        BridgeEventDto::EnvelopeBatch { ref hub_id, ref envelopes }
            if hub_id == "h1"
                && envelopes.len() == 1
                && envelopes[0].seq == 2
                && envelopes[0].session_id.as_deref() == Some("s-new")
    ));
    assert!(out_rx.try_recv().is_err(), "旧代际滞留帧必须全部丢弃");
    assert_eq!(env.store.list()?[0].name, "新配对主机");

    env.pool.remove_test_slot("h1");
    env.close_and_join(task).await
}

#[tokio::test]
async fn forwarder_invalidates_synced_names_on_slot_gen_change_and_connecting()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("resync-name-on-repair");
    env.save_hub("h1", "初始名")?;
    let _old_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let (mut out_rx, task) = spawn_forwarder(&env).await;

    // 首次上线将存储同步为「工作室 Mac」。
    env.pool
        .send_test_state("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到首次状态")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while env
            .store
            .list()
            .ok()
            .and_then(|v| v.into_iter().next())
            .is_none_or(|h| h.name != "工作室 Mac")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    // 删除并立即同 hub_id 重配（落盘先写入「重配初始名」），旧 Disconnected 被 slot_gen 丢弃；
    // 新槽位连上时服务端仍是「工作室 Mac」，必须因 slot_gen 变更失效 synced_names 而重新落盘同步。
    env.pool.remove_test_slot("h1");
    env.save_hub("h1", "重配初始名")?;
    let _new_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "工作室 Mac", 1, 1));
    env.pool
        .send_test_state("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到重配上线状态")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while env
            .store
            .list()
            .ok()
            .and_then(|v| v.into_iter().next())
            .is_none_or(|h| h.name != "工作室 Mac")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(env.store.list()?[0].name, "工作室 Mac");

    env.pool.remove_test_slot("h1");
    env.close_and_join(task).await
}
