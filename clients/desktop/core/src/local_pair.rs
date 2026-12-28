//! 同机 Hub 免配对码一键直连配对（仅允许本机回环 + 同用户 0o700 目录密钥）。

use mesh_connector::HubEntry;
use mesh_protocol::{ErrorCode, ErrorPayload};

use crate::commands::{DesktopState, device_name as default_device_name};

pub async fn mesh_pair_local_hub(
    state: &DesktopState,
    device_name: Option<String>,
) -> Result<HubEntry, ErrorPayload> {
    let bundle = state
        .local_hub
        .read_local_pair_bundle()
        .await
        .map_err(|detail| ErrorPayload::new(ErrorCode::PairingCodeInvalid, detail))?;
    let link_name = match device_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => name.to_owned(),
        None => tokio::task::spawn_blocking(default_device_name)
            .await
            .unwrap_or_else(|_| "MeshAgent Link".to_owned()),
    };
    state
        .client
        .pair_local_hub(
            &bundle.name,
            &bundle.node_id,
            &bundle.pub_key,
            &bundle.lan_url,
            &bundle.secret,
            &link_name,
        )
        .await
}
