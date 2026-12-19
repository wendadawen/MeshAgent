//! 桌面端更新安装包落地执行与 Windows 停服恢复编排。

use tauri_plugin_updater::Update;

pub(super) async fn install_blocking(
    update: Update,
    bytes: Vec<u8>,
) -> (Option<Update>, Result<(), String>) {
    match tokio::task::spawn_blocking(move || {
        let res = update.install(&bytes).map_err(|err| err.to_string());
        (update, res)
    })
    .await
    {
        Ok((update, res)) => (Some(update), res),
        Err(err) => (None, Err(format!("安装任务异常中止: {err}"))),
    }
}

#[cfg(any(windows, test))]
pub(super) async fn install_on_windows<T, IFut, RFut>(
    stopped: Result<bool, String>,
    update: T,
    install: impl FnOnce(T) -> IFut,
    release_gate: impl FnOnce(),
    restart: impl FnOnce() -> RFut,
) -> (Option<T>, Result<(), String>)
where
    IFut: Future<Output = (Option<T>, Result<(), String>)>,
    RFut: Future<Output = Result<(), String>>,
{
    let stopped = match stopped {
        Ok(stopped) => stopped,
        Err(err) => {
            release_gate();
            return (Some(update), Err(format!("安装前停止内嵌 Hub 失败: {err}")));
        }
    };
    let (returned, result) = install(update).await;
    if let Err(err) = result {
        release_gate();
        let mut message = format!("安装更新失败: {err}");
        if stopped && let Err(err) = restart().await {
            message.push_str(&format!("；恢复内嵌 Hub 失败: {err}"));
        }
        return (returned, Err(message));
    }
    (returned, Ok(()))
}

#[cfg(test)]
mod tests {
    use super::install_on_windows;

    #[tokio::test]
    async fn windows_install_restores_only_the_hub_stopped_by_this_attempt() {
        use std::cell::Cell;

        for stopped in [false, true] {
            for installed in [false, true] {
                let mut restarted = false;
                let released = Cell::new(false);
                let (pending, result) = install_on_windows(
                    Ok(stopped),
                    "待安装",
                    |u| async move {
                        (
                            Some(u),
                            if installed {
                                Ok(())
                            } else {
                                Err("磁盘不足".into())
                            },
                        )
                    },
                    || {
                        released.set(true);
                    },
                    || async {
                        assert!(released.get(), "恢复 Hub 前必须先释放更新闸门");
                        restarted = true;
                        Ok(())
                    },
                )
                .await;
                assert_eq!(pending, Some("待安装"));
                assert_eq!(released.get(), !installed);
                assert_eq!(restarted, stopped && !installed);
                assert_eq!(result.is_ok(), installed);
            }
        }
        let mut released = false;
        let (_, result) = install_on_windows(
            Ok(true),
            (),
            |u| async move { (Some(u), Err("磁盘不足".into())) },
            || {
                released = true;
            },
            || async { Err("端口占用".into()) },
        )
        .await;
        assert!(released);
        assert!(matches!(result, Err(msg) if msg.contains("磁盘不足") && msg.contains("端口占用")));
        let mut attempted = false;
        let mut released = false;
        let (pending, result) = install_on_windows(
            Err("无法停止".into()),
            "待安装",
            |_| async {
                attempted = true;
                (None, Ok(()))
            },
            || {
                released = true;
            },
            || async { Ok(()) },
        )
        .await;
        assert!(result.is_err() && !attempted && released);
        assert_eq!(pending, Some("待安装"));
    }
}
