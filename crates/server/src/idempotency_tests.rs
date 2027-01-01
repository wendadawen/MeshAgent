use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;

fn cfg(
    ttl_secs: u64,
    max_entries: usize,
    max_bytes: usize,
    max_single: usize,
    max_inflight: usize,
    reject_on_overload: bool,
) -> IdempotencyConfig {
    IdempotencyConfig {
        ttl: Duration::from_secs(ttl_secs),
        max_entries,
        max_bytes,
        max_single_entry_bytes: max_single,
        max_inflight,
        reject_on_overload,
    }
}

#[test]
fn lru_ttl_and_byte_limits_work_together() {
    let cache = IdempotencyCache::<String, String>::new(cfg(300, 2, 80, 60, 8, false));
    let t0 = Instant::now();
    let mut st = crate::util::lock_unpoisoned(&cache.state);
    st.insert_completed("k1".into(), None, "v1".into(), 30, &cache.config, t0);
    st.insert_completed("k2".into(), None, "v2".into(), 30, &cache.config, t0);
    assert_eq!(
        st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(10)),
        Ok(Some("v1".into()))
    );
    st.insert_completed(
        "k3".into(),
        None,
        "v3".into(),
        30,
        &cache.config,
        t0 + Duration::from_secs(20),
    );
    assert_eq!(
        st.get_completed(&"k2".into(), None, t0 + Duration::from_secs(21)),
        Ok(None)
    );
    assert_eq!(
        st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(21)),
        Ok(Some("v1".into()))
    );
    st.insert_completed("big".into(), None, "x".into(), 61, &cache.config, t0);
    assert_eq!(st.get_completed(&"big".into(), None, t0), Ok(None));
    assert_eq!(
        st.get_completed(&"k1".into(), None, t0 + Duration::from_secs(301)),
        Ok(None)
    );
}

#[tokio::test]
async fn concurrent_fingerprint_drop_revoke_and_overload() {
    let cache = Arc::new(IdempotencyCache::<(String, String), String>::new(cfg(
        60, 4, 1024, 512, 2, true,
    )));

    let g1 = cache
        .reserve(("p1".into(), "k1".into()), Some("fp-a"))
        .await
        .ok()
        .unwrap();
    assert!(matches!(
        cache
            .reserve(("p1".into(), "k1".into()), Some("fp-b"))
            .await,
        Err(ReserveError::Conflict)
    ));
    let mut next = std::pin::pin!(cache.reserve(("p1".into(), "k1".into()), Some("fp-a")));
    assert!(futures_util::poll!(&mut next).is_pending());
    drop(g1);
    let g2 = tokio::time::timeout(Duration::from_secs(1), next)
        .await
        .unwrap()
        .ok()
        .unwrap();
    let mut waiter = std::pin::pin!(cache.reserve(("p1".into(), "k1".into()), Some("fp-a")));
    assert!(futures_util::poll!(&mut waiter).is_pending());
    g2.complete("ok-1".into(), 16);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap(),
        Err(ReserveError::Hit(ref v)) if v == "ok-1"
    ));
    assert!(matches!(
        cache
            .reserve(("p1".into(), "k1".into()), Some("fp-b"))
            .await,
        Err(ReserveError::Conflict)
    ));

    let a = cache
        .reserve(("p2".into(), "a".into()), Some("fa"))
        .await
        .ok()
        .unwrap();
    let b = cache
        .reserve(("p2".into(), "b".into()), Some("fb"))
        .await
        .ok()
        .unwrap();
    assert!(matches!(
        cache.reserve(("p2".into(), "c".into()), Some("fc")).await,
        Err(ReserveError::Overloaded)
    ));
    assert!(matches!(
        cache
            .reserve(("p2".into(), "a".into()), Some("wrong"))
            .await,
        Err(ReserveError::Conflict)
    ));

    let c2 = Arc::clone(&cache);
    let revoked_waiter =
        tokio::spawn(async move { c2.reserve(("p2".into(), "a".into()), Some("fa")).await });
    tokio::task::yield_now().await;
    cache.retain_keys(|(sid, _)| sid != "p2");
    assert!(matches!(
        revoked_waiter.await.unwrap(),
        Err(ReserveError::Revoked)
    ));
    a.complete("stale".into(), 8);
    drop(b);
    let fresh = cache
        .reserve(("p2".into(), "a".into()), Some("new-fp"))
        .await
        .ok()
        .unwrap();
    fresh.complete("fresh".into(), 8);
    assert!(matches!(
        cache.reserve(("p2".into(), "a".into()), Some("new-fp")).await,
        Err(ReserveError::Hit(ref v)) if v == "fresh"
    ));

    let pending = cache
        .reserve(("p3".into(), "k".into()), Some("fp-3"))
        .await
        .ok()
        .unwrap();
    let c3 = Arc::clone(&cache);
    let clear_waiter =
        tokio::spawn(async move { c3.reserve(("p3".into(), "k".into()), Some("fp-3")).await });
    tokio::task::yield_now().await;
    cache.clear_completed();
    assert!(matches!(
        clear_waiter.await.unwrap(),
        Err(ReserveError::Revoked)
    ));
    pending.complete("stale-3".into(), 8);
    assert!(
        cache
            .reserve(("p3".into(), "k".into()), Some("fp-3"))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn session_pool_cancelling_waiter_releases_inflight_via_raii_lease() {
    let pool = SessionIdempotencyPool::<String>::new(SessionPoolConfig {
        ttl: Duration::from_secs(60),
        max_entries: 4,
        max_per_session_bytes: 1024,
        max_inflight_per_session: 4,
        max_sessions: 1,
        max_global_bytes: 1024,
    });
    let holder = pool
        .reserve("s1", "k1", Some("fp-1"), 16)
        .await
        .ok()
        .unwrap();
    assert_eq!(pool.debug_inflight("s1"), 1);

    // 模拟并发同键等待者在 .await 期间被取消/超时：RAII BucketLease 必须自动递减 inflight。
    {
        let mut cancelled_waiter = std::pin::pin!(pool.reserve("s1", "k1", Some("fp-1"), 16));
        assert!(futures_util::poll!(&mut cancelled_waiter).is_pending());
        assert_eq!(pool.debug_inflight("s1"), 2);
    }
    assert_eq!(pool.debug_inflight("s1"), 1);

    drop(holder);
    assert_eq!(pool.debug_inflight("s1"), 0);

    // max_sessions = 1 时，因 s1 的 inflight 已准确归零，新会话 s2 可正常淘汰空闲桶 s1，绝不会永久 Overloaded。
    let g2 = pool
        .reserve("s2", "k2", Some("fp-2"), 16)
        .await
        .expect("取消等待者后 s1 必须可被正常淘汰");
    g2.complete("ok".into(), 8);
    assert_eq!(pool.debug_inflight("s2"), 0);
    assert_eq!(pool.debug_bucket_count(), 1);
}
