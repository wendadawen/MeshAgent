//! 本机后台发现：从数据目录读取 `server.json` 与 `local.token`。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// `server.json` 中的本机后台登记信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerRecord {
    pub ws_url: String,
    pub listen_addr: String,
    pub node_id: String,
    pub node_name: String,
    pub pid: u64,
}

/// 实际用于连接的地址、令牌与节点身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectTarget {
    pub ws_url: String,
    pub token: String,
    pub host_id: String,
    pub name: String,
}

/// 解析数据目录：显式参数优先，其次 `MESHAGENT_HOME`，最后 `~/.meshagent`。
pub(crate) fn resolve_data_dir(
    flag: Option<&Path>,
    meshagent_home: Option<&str>,
    home: Option<&str>,
) -> PathBuf {
    if let Some(dir) = flag {
        return dir.to_path_buf();
    }
    if let Some(dir) = nonempty(meshagent_home) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = nonempty(home) {
        return PathBuf::from(dir).join(".meshagent");
    }
    PathBuf::from(".meshagent")
}

/// 结合环境变量与可选覆盖项，得到数据目录下的连接目标。
pub(crate) fn connect_target_from_env(
    url: Option<String>,
    token: Option<String>,
    data_dir_flag: Option<&Path>,
) -> Result<ConnectTarget, String> {
    let mesh_home = std::env::var("MESHAGENT_HOME").ok();
    let home = std::env::var("HOME").ok();
    let data_dir = resolve_data_dir(data_dir_flag, mesh_home.as_deref(), home.as_deref());
    resolve_connect_target(url, token, &data_dir)
}

/// 用命令行覆盖项与数据目录文件合成连接目标。两者都显式给出时不读磁盘。
pub(crate) fn resolve_connect_target(
    url_override: Option<String>,
    token_override: Option<String>,
    data_dir: &Path,
) -> Result<ConnectTarget, String> {
    let record = if url_override.is_none() {
        Some(read_server_record(data_dir)?)
    } else {
        None
    };
    let token = match token_override {
        Some(value) => require_nonempty(value, "令牌")?,
        None => read_token(data_dir)?,
    };
    let ws_url = match url_override {
        Some(value) => require_nonempty(value, "WebSocket 地址")?,
        None => record
            .as_ref()
            .map(|item| item.ws_url.clone())
            .ok_or_else(|| "缺少 WebSocket 地址".to_owned())?,
    };
    let (host_id, name) = match record {
        Some(item) => (item.node_id, item.node_name),
        None => ("local".to_owned(), "MeshAgent".to_owned()),
    };
    Ok(ConnectTarget {
        ws_url,
        token,
        host_id,
        name,
    })
}

/// 解析 `server.json` 文本。
pub(crate) fn parse_server_json(text: &str) -> Result<ServerRecord, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|err| format!("server.json 不是合法 JSON: {err}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "server.json 必须是 JSON 对象".to_owned())?;
    Ok(ServerRecord {
        ws_url: require_string(obj, "ws_url")?,
        listen_addr: require_string(obj, "listen_addr")?,
        node_id: require_string(obj, "node_id")?,
        node_name: require_string(obj, "node_name")?,
        pid: require_pid(obj)?,
    })
}

fn read_server_record(data_dir: &Path) -> Result<ServerRecord, String> {
    let path = data_dir.join("server.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
    parse_server_json(&text)
}

fn read_token(data_dir: &Path) -> Result<String, String> {
    let path = data_dir.join("local.token");
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
    require_nonempty(text, "local.token")
}

fn require_string(obj: &Map<String, Value>, key: &str) -> Result<String, String> {
    let Some(value) = obj.get(key) else {
        return Err(format!("server.json 缺少字段 {key}"));
    };
    match value.as_str() {
        Some(text) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Some(_) => Err(format!("server.json 字段 {key} 不能为空")),
        None => Err(format!("server.json 字段 {key} 必须是字符串")),
    }
}

fn require_pid(obj: &Map<String, Value>) -> Result<u64, String> {
    let Some(value) = obj.get("pid") else {
        return Err("server.json 缺少字段 pid".into());
    };
    value
        .as_u64()
        .ok_or_else(|| "server.json 字段 pid 必须是非负整数".to_owned())
}

fn require_nonempty(value: String, label: &str) -> Result<String, String> {
    let text = value.trim().to_owned();
    if text.is_empty() {
        return Err(format!("{label} 不能为空"));
    }
    Ok(text)
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SCRATCH: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let n = SCRATCH.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mesh-cli-discovery-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn data_dir_priority() {
        let flag = PathBuf::from("/flag");
        assert_eq!(
            resolve_data_dir(Some(&flag), Some("/mesh"), Some("/home")),
            flag
        );
        assert_eq!(
            resolve_data_dir(None, Some("/mesh"), Some("/home")),
            PathBuf::from("/mesh")
        );
        assert_eq!(
            resolve_data_dir(None, Some("  "), Some("/home")),
            PathBuf::from("/home/.meshagent")
        );
        assert_eq!(
            resolve_data_dir(None, None, None),
            PathBuf::from(".meshagent")
        );
    }

    #[test]
    fn parse_server_json_reads_required_fields() -> Result<(), String> {
        let record = parse_server_json(
            r#"{"ws_url":" ws://127.0.0.1:9 ","listen_addr":"127.0.0.1:9","node_id":"node-1","node_name":"工作站","pid":42,"extra":true}"#,
        )?;
        assert_eq!(record.ws_url, "ws://127.0.0.1:9");
        assert_eq!(record.listen_addr, "127.0.0.1:9");
        assert_eq!(record.node_id, "node-1");
        assert_eq!(record.node_name, "工作站");
        assert_eq!(record.pid, 42);
        Ok(())
    }

    #[test]
    fn parse_server_json_rejects_broken_payload() {
        assert!(parse_server_json("{").is_err());
        assert!(parse_server_json("[]").is_err());
        assert!(parse_server_json("{}").is_err());
        assert!(
            parse_server_json(
                r#"{"ws_url":"","listen_addr":"a","node_id":"n","node_name":"m","pid":1}"#
            )
            .is_err()
        );
        assert!(
            parse_server_json(
                r#"{"ws_url":"ws://x","listen_addr":"a","node_id":"n","node_name":"m","pid":-1}"#
            )
            .is_err()
        );
    }

    #[test]
    fn resolve_target_from_files_and_overrides() -> Result<(), String> {
        let scratch = Scratch::new();
        std::fs::write(
            scratch.0.join("server.json"),
            r#"{"ws_url":"ws://127.0.0.1:9","listen_addr":"127.0.0.1:9","node_id":"node-1","node_name":"工作站","pid":42}"#,
        )
        .map_err(|err| err.to_string())?;
        std::fs::write(scratch.0.join("local.token"), "  secret \n")
            .map_err(|err| err.to_string())?;

        let loaded = resolve_connect_target(None, None, &scratch.0)?;
        assert_eq!(loaded.ws_url, "ws://127.0.0.1:9");
        assert_eq!(loaded.token, "secret");
        assert_eq!(loaded.host_id, "node-1");
        assert_eq!(loaded.name, "工作站");

        let url_only = resolve_connect_target(Some(" ws://override ".into()), None, &scratch.0)?;
        assert_eq!(url_only.ws_url, "ws://override");
        assert_eq!(url_only.token, "secret");
        assert_eq!(url_only.host_id, "local");

        let token_only = resolve_connect_target(None, Some(" other ".into()), &scratch.0)?;
        assert_eq!(token_only.ws_url, "ws://127.0.0.1:9");
        assert_eq!(token_only.token, "other");
        assert_eq!(token_only.host_id, "node-1");

        let explicit = resolve_connect_target(
            Some("ws://direct".into()),
            Some("tok".into()),
            Path::new("/this/directory/does/not/exist"),
        )?;
        assert_eq!(explicit.ws_url, "ws://direct");
        assert_eq!(explicit.token, "tok");
        assert_eq!(explicit.host_id, "local");
        assert!(resolve_connect_target(Some("  ".into()), Some("tok".into()), &scratch.0).is_err());
        Ok(())
    }
}
