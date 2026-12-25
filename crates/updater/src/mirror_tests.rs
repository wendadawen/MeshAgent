use super::*;

#[test]
fn normalizes_valid_https_mirror_and_rejects_invalid() {
    assert_eq!(
        normalize_mirror_prefix(" https://mirror.example.com "),
        Some("https://mirror.example.com/".into())
    );
    assert_eq!(normalize_mirror_prefix("http://insecure.example.com"), None);
    assert_eq!(normalize_mirror_prefix("https://user:pw@example.com"), None);
    assert_eq!(normalize_mirror_prefix("https://example.com?a=1"), None);
}

#[test]
fn applies_mirror_only_to_github_hosts() {
    let gh =
        Url::parse("https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json")
            .unwrap();
    let rewritten = apply_mirror_prefix(Some("https://mirror.example.com"), &gh);
    assert_eq!(
        rewritten.as_str(),
        "https://mirror.example.com/https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json"
    );

    let other = Url::parse("https://example.com/file.tar.gz").unwrap();
    assert_eq!(
        apply_mirror_prefix(Some("https://mirror.example.com"), &other),
        other
    );
}

#[test]
fn auto_mode_tries_builtin_mirrors_before_proxy_and_direct() {
    let attempts = build_check_attempts(&UpdaterConfig::default(), true);
    assert_eq!(
        attempts,
        vec![
            (Some(BUILTIN_MIRRORS[0].into()), false),
            (Some(BUILTIN_MIRRORS[1].into()), false),
            (None, true),
            (None, false),
        ]
    );
}

#[test]
fn download_attempts_prefer_winning_mirror_and_split_proxy_vs_direct() {
    let orig = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.2.0/MeshAgent.app.tar.gz",
    )
    .unwrap();
    let attempts = build_download_attempts(
        Some(BUILTIN_MIRRORS[1]),
        &UpdaterConfig::default(),
        true,
        &orig,
    );
    assert_eq!(attempts.len(), 4);
    assert!(attempts[0].0.as_str().starts_with(BUILTIN_MIRRORS[1]));
    assert!(!attempts[0].2);
    assert!(attempts[1].0.as_str().starts_with(BUILTIN_MIRRORS[0]));
    assert!(!attempts[1].2);
    assert_eq!(attempts[2].0, orig);
    assert!(attempts[2].2);
    assert_eq!(attempts[3].0, orig);
    assert!(!attempts[3].2);
}

#[test]
fn previous_custom_mirror_cannot_reenter_after_config_change() {
    for mode in [MirrorMode::Auto, MirrorMode::Direct, MirrorMode::Custom] {
        let cfg = UpdaterConfig {
            mode,
            custom_url: "https://new.example/".into(),
            ..Default::default()
        };
        assert_eq!(
            build_route_attempts(Some("https://old.example/"), &cfg, true),
            build_check_attempts(&cfg, true)
        );
    }
}

#[test]
fn release_asset_url_must_match_repository() {
    let good = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.3.14/MeshAgent.apk",
    )
    .unwrap();
    assert!(is_allowed_release_asset("wendadawen/MeshAgent", &good));
    let evil =
        Url::parse("https://github.com/evil/MeshAgent/releases/download/v0.3.14/a.apk").unwrap();
    assert!(!is_allowed_release_asset("wendadawen/MeshAgent", &evil));
}

#[test]
fn endpoint_download_url_must_match_configured_release_repo() {
    let endpoints = vec![
        Url::parse("https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json")
            .unwrap(),
    ];
    let tagged = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
    )
    .unwrap();
    let latest = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/latest/download/MeshAgent.app.tar.gz",
    )
    .unwrap();
    assert!(is_allowed_endpoint_download(&endpoints, &tagged));
    assert!(is_allowed_endpoint_download(&endpoints, &latest));

    for rejected in [
        "http://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        "https://github.com:8443/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        "http://127.0.0.1:8080/MeshAgent.app.tar.gz",
        "https://evil.example/MeshAgent.app.tar.gz",
        "https://github.com/evil/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/../../evil/MeshAgent/a.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/%2e%2e/a.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz?next=%2e%2e",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%2fa.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%5ca.tar.gz",
        r"https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir\a.tar.gz",
        "https://user:pass@github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz",
    ] {
        let url = Url::parse(rejected).unwrap();
        assert!(
            !is_allowed_endpoint_download(&endpoints, &url),
            "应拒绝非法更新下载地址: {rejected}"
        );
        assert!(
            !is_allowed_release_asset("wendadawen/MeshAgent", &url),
            "发布资产校验应拒绝非法地址: {rejected}"
        );
    }
    assert!(
        !is_allowed_release_asset("wendadawen/MeshAgent", &latest),
        "发布资产接口不应放行 latest/download"
    );
    let upper_host = Url::parse(
        "https://GITHUB.COM/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
    )
    .unwrap();
    assert!(is_allowed_release_asset(
        "wendadawen/MeshAgent",
        &upper_host
    ));
    assert!(is_allowed_endpoint_download(&endpoints, &upper_host));
    // 空端点或无效端点必须显式拒绝，绝不静默回落放行默认仓库。
    assert!(!is_allowed_endpoint_download(&[], &tagged));
    let non_gh = vec![Url::parse("https://example.com/latest.json").unwrap()];
    assert!(!is_allowed_endpoint_download(&non_gh, &tagged));
}

#[test]
fn custom_mode_never_falls_back_to_builtin_mirrors_and_probe_policy_matches() {
    let cfg = UpdaterConfig {
        mode: MirrorMode::Custom,
        custom_url: "https://my-mirror.example.com".into(),
        auto_check: true,
    };
    assert_eq!(
        build_check_attempts(&cfg, true),
        vec![
            (Some("https://my-mirror.example.com/".into()), false),
            (None, true),
            (None, false),
        ]
    );
    assert!(should_probe_next_after_non_newer(Some(
        "https://my-mirror.example.com/"
    )));
    assert!(!should_probe_next_after_non_newer(None));
    #[cfg(feature = "desktop")]
    {
        let ep = crate::desktop_default_endpoint().expect("默认端点有效");
        assert_eq!(
            github_repo_from_endpoint(&ep).as_deref(),
            Some(crate::github_repo())
        );
    }
}

#[tokio::test]
async fn probe_check_attempts_probes_past_stale_mirrors_and_surfaces_official_error() {
    let attempts = vec![
        (Some("https://mirror-a.example.com/".into()), false),
        (Some("https://mirror-b.example.com/".into()), false),
        (None, true),
        (None, false),
    ];

    // 1. 镜像均陈旧返回无更新，官方直连发现新版本时必须采信官方版本。
    let mut visited = Vec::new();
    let outcome = probe_check_attempts(attempts.clone(), |prefix, use_proxy| {
        visited.push((prefix.clone(), use_proxy));
        async move {
            if prefix.is_some() {
                Ok(None)
            } else if use_proxy {
                Err("代理超时".into())
            } else {
                Ok(Some("0.9.0"))
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ProbeOutcome::Found {
            release: "0.9.0",
            winning_prefix: None,
        }
    );
    assert_eq!(visited.len(), 4);

    // 2. 官方代理源已确认无更新时立即收敛，不再重复探测直连。
    let mut visited = 0;
    let outcome = probe_check_attempts(attempts.clone(), |_, _| {
        visited += 1;
        async { Ok(None::<&str>) }
    })
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ProbeOutcome::UpToDate {
            official_error: None
        }
    );
    assert_eq!(visited, 3);

    // 3. 镜像返回无更新但所有官方源探测均失败时，不能静默丢失官方源错误状态。
    let outcome = probe_check_attempts(attempts.clone(), |prefix, use_proxy| async move {
        if prefix.is_some() {
            Ok(None::<&str>)
        } else if use_proxy {
            Err("代理连接拒绝".into())
        } else {
            Err("直连 GitHub 超时".into())
        }
    })
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ProbeOutcome::UpToDate {
            official_error: Some("直连 GitHub 超时".into())
        }
    );

    // 4. 全部源均失败时返回最后一次错误。
    let err = probe_check_attempts(attempts, |prefix, _| async move {
        if prefix.is_some() {
            Err::<Option<&str>, _>("镜像超时".into())
        } else {
            Err("官方源不可达".into())
        }
    })
    .await
    .unwrap_err();
    assert_eq!(err, "官方源不可达");
}

#[tokio::test]
async fn concurrent_save_config_writes_never_race_or_corrupt() {
    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-save-race-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let path = dir.join("updater.json");
    let mut set = tokio::task::JoinSet::new();
    for idx in 0..16u32 {
        let p = path.clone();
        set.spawn(async move {
            let cfg = UpdaterConfig {
                mode: if idx % 2 == 0 {
                    MirrorMode::Direct
                } else {
                    MirrorMode::Custom
                },
                custom_url: format!("https://mirror-{idx}.example.com/"),
                auto_check: idx % 2 == 0,
            };
            save_config(&p, &cfg).await
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap().unwrap();
    }
    let raw = tokio::fs::read(&path).await.unwrap();
    let parsed: UpdaterConfig = serde_json::from_slice(&raw).unwrap();
    assert!(parsed.custom_url.starts_with("https://mirror-"));
    let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    tokio::fs::remove_dir_all(&dir).await.unwrap();
    assert_eq!(names, vec!["updater.json"]);
}
