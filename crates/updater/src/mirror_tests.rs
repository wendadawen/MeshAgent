use super::*;

#[test]
fn applies_mirror_only_to_clean_github_hosts() {
    let gh =
        Url::parse("https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json")
            .unwrap();
    let rewritten = apply_mirror_prefix(Some("https://mirror.example.com"), &gh);
    assert_eq!(
        rewritten.as_str(),
        "https://mirror.example.com/https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json"
    );

    for untouched in [
        "https://example.com/file.tar.gz",
        "http://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json",
        "https://user:secret@github.com/wendadawen/MeshAgent/releases/download/v1/a.apk",
        "https://:secret@github.com/wendadawen/MeshAgent/releases/download/v1/a.apk",
        "https://user@github.com/wendadawen/MeshAgent/releases/download/v1/a.apk",
        "https://github.com:8443/wendadawen/MeshAgent/releases/download/v1/a.apk",
    ] {
        let url = Url::parse(untouched).unwrap();
        assert_eq!(
            apply_mirror_prefix(Some("https://mirror.example.com"), &url),
            url,
            "不得向非默认端口、含凭据或非 GitHub 地址拼接镜像前缀: {untouched}"
        );
    }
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
fn download_attempts_keep_official_first_when_official_won_and_skip_mirrors_for_non_github() {
    let gh = Url::parse(
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.2.0/MeshAgent.app.tar.gz",
    )
    .unwrap();
    // winning_prefix = None 表示官方源在检查阶段胜出：代理与直连必须排在内置镜像之前。
    let official_won = build_download_attempts(None, &UpdaterConfig::default(), true, &gh);
    assert_eq!(official_won.len(), 4);
    assert_eq!(
        (
            official_won[0].0.clone(),
            official_won[0].1.clone(),
            official_won[0].2
        ),
        (gh.clone(), None, true)
    );
    assert_eq!(
        (
            official_won[1].0.clone(),
            official_won[1].1.clone(),
            official_won[1].2
        ),
        (gh.clone(), None, false)
    );
    assert_eq!(official_won[2].1.as_deref(), Some(BUILTIN_MIRRORS[0]));
    assert!(!official_won[2].2);
    assert_eq!(official_won[3].1.as_deref(), Some(BUILTIN_MIRRORS[1]));
    assert!(!official_won[3].2);

    let official_direct = build_download_attempts(None, &UpdaterConfig::default(), false, &gh);
    assert_eq!(official_direct.len(), 3);
    assert_eq!(
        (
            official_direct[0].0.clone(),
            official_direct[0].1.clone(),
            official_direct[0].2
        ),
        (gh.clone(), None, false)
    );
    assert_eq!(official_direct[1].1.as_deref(), Some(BUILTIN_MIRRORS[0]));
    assert_eq!(official_direct[2].1.as_deref(), Some(BUILTIN_MIRRORS[1]));

    // 非 GitHub URL 不得绑定镜像前缀，且必须保持代理优先、直连回落。
    let other = Url::parse("https://example.com/pkg.apk").unwrap();
    let other_attempts = build_download_attempts(
        Some(BUILTIN_MIRRORS[0]),
        &UpdaterConfig::default(),
        true,
        &other,
    );
    assert_eq!(
        other_attempts,
        vec![(other.clone(), None, true), (other, None, false)]
    );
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
            build_route_attempts(RoutePreference::Mirror("https://old.example/"), &cfg, true),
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
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz?redirect=https://evil.example",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz?",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz#frag",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz#",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/%252e%252e/a.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%252fa.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/dir%255ca.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%00.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%2500.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%3fnext=evil.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%23frag.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%0d%0a.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%7f.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%e2%80%ae.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%c0%af.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a%e0%80%af.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/CON",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/NUL.tar.gz",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/LPT1.json",
        "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/asset.",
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
    // GitHub owner/repo 大小写不敏感，必须放行合法资产。
    let mixed_repo = Url::parse(
        "https://github.com/Wendadawen/meshagent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
    )
    .unwrap();
    assert!(is_allowed_release_asset(
        "wendadawen/MeshAgent",
        &mixed_repo
    ));
    assert!(is_allowed_endpoint_download(&endpoints, &mixed_repo));
    // 空端点、无效端点或非 /releases/download/ 路径形状必须显式拒绝。
    assert!(!is_allowed_endpoint_download(&[], &tagged));
    let non_gh = vec![Url::parse("https://example.com/latest.json").unwrap()];
    assert!(!is_allowed_endpoint_download(&non_gh, &tagged));
    for bad_ep in [
        "https://github.com/wendadawen/MeshAgent/releases",
        "https://github.com/wendadawen/MeshAgent/releases/edit/v1.0.0",
        "https://github.com/wendadawen/MeshAgent/releases/download/v1.0.0",
        "https://github.com/wendadawen/MeshAgent/releases/latest/download/a/extra",
    ] {
        let ep = Url::parse(bad_ep).unwrap();
        assert_eq!(
            github_repo_from_endpoint(&ep),
            None,
            "必须拒绝非法端点路径形状: {bad_ep}"
        );
    }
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
    let err = probe_check_attempts(attempts.clone(), |prefix, _| async move {
        if prefix.is_some() {
            Err::<Option<&str>, _>("镜像超时".into())
        } else {
            Err("官方源不可达".into())
        }
    })
    .await
    .unwrap_err();
    assert_eq!(err, "官方源不可达");

    // 5. V50-1021：镜像返回旧的合法中间版 0.6.0 时不得短路，必须继续向官方源核验；官方 0.9.0 胜出。
    let mut replay_visited = Vec::new();
    let replay = probe_check_attempts(attempts.clone(), |prefix, use_proxy| {
        replay_visited.push((prefix.clone(), use_proxy));
        async move {
            if prefix.is_some() {
                Ok(Some("0.6.0"))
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
        replay,
        ProbeOutcome::Found {
            release: "0.9.0",
            winning_prefix: None,
        }
    );
    // 已有镜像候选后跳过 mirror-b，直问官方代理与官方直连。
    assert_eq!(replay_visited.len(), 3);

    // 6. V50-1021：官方确认无更新时优于镜像重放；官方全部不可达时才回落已校验镜像候选。
    let auth_none = probe_check_attempts(attempts.clone(), |prefix, _| async move {
        if prefix.is_some() {
            Ok(Some("0.6.0"))
        } else {
            Ok(None)
        }
    })
    .await
    .unwrap();
    assert_eq!(
        auth_none,
        ProbeOutcome::UpToDate {
            official_error: None
        }
    );
    let fallback = probe_check_attempts(attempts, |prefix, _| async move {
        if prefix.is_some() {
            Ok(Some("0.6.0"))
        } else {
            Err("官方源不可达".into())
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fallback,
        ProbeOutcome::Found {
            release: "0.6.0",
            winning_prefix: Some("https://mirror-a.example.com/".into()),
        }
    );

    // 7. V50-1024：仅含镜像候选且全部返回 Ok(None) 时不得伪报 official_error: None。
    let mirror_only = probe_check_attempts(
        vec![(Some("https://mirror-a.example.com/".into()), false)],
        |_, _| async { Ok(None::<&str>) },
    )
    .await
    .unwrap();
    assert!(matches!(
        mirror_only,
        ProbeOutcome::UpToDate {
            official_error: Some(_)
        }
    ));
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

#[tokio::test]
async fn load_config_falls_back_to_auto_when_custom_url_is_invalid() {
    let dir = std::env::temp_dir().join(format!(
        "mesh-updater-cfg-fallback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("updater.json");
    tokio::fs::write(
        &path,
        br#"{"mode":"custom","customUrl":"http://insecure.example.com","autoCheck":false}"#,
    )
    .await
    .unwrap();
    let loaded = load_config(&path).await;
    assert_eq!(loaded.mode, MirrorMode::Auto);
    assert!(loaded.custom_url.is_empty());
    assert!(!loaded.auto_check);

    // 端口 :0 同样必须被拒绝并回落到 Auto。
    tokio::fs::write(
        &path,
        br#"{"mode":"custom","customUrl":"https://mirror.example.com:0/","autoCheck":true}"#,
    )
    .await
    .unwrap();
    let loaded_zero = load_config(&path).await;
    assert_eq!(loaded_zero.mode, MirrorMode::Auto);
    assert!(loaded_zero.custom_url.is_empty());
    assert!(loaded_zero.auto_check);

    // V50-659：超大配置、硬链与软链必须被拒绝并回落默认值。
    let valid_json = br#"{"mode":"direct","customUrl":"","autoCheck":false}"#;
    let outside = dir.join("outside.json");
    tokio::fs::write(&outside, valid_json).await.unwrap();
    let oversized = format!(
        r#"{{"mode":"direct","customUrl":"https://mirror.example.com/{}","autoCheck":false}}"#,
        "a".repeat(MAX_CONFIG_BYTES as usize + 10)
    );
    tokio::fs::write(&path, oversized).await.unwrap();
    assert_eq!(load_config(&path).await, UpdaterConfig::default());

    #[cfg(unix)]
    {
        tokio::fs::remove_file(&path).await.unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert_eq!(load_config(&path).await, UpdaterConfig::default());

        tokio::fs::remove_file(&path).await.unwrap();
        std::fs::hard_link(&outside, &path).unwrap();
        assert_eq!(load_config(&path).await, UpdaterConfig::default());
    }

    tokio::fs::remove_dir_all(&dir).await.unwrap();
}
