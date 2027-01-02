//! MeshAgent 工作台专属运行时提示词动态拼装。
//!
//! 按会话角色（主会话 / 子会话）与本次实际挂载的内置 MCP 动态生成精简英文指令，
//! 经 `SessionLaunchSpec.system_prompt` 下发给各厂商驱动，避免引用未挂载工具或硬禁内置能力。

use mesh_protocol::{ExternalMcpServer, Session};

use crate::workspace::BG_MCP_NAME;

/// 内置协作 MCP 唯一真源名称（由 `team` 与 `gateway` 共同复用，杜绝多处硬编码）。
pub const TEAM_MCP_NAME: &str = "mesh_team";
/// 内置隔离浏览器 MCP 唯一真源名称。
pub const BROWSER_MCP_NAME: &str = "browser";

const HEADER_MAIN: &str = "You are running inside MeshAgent (synced across desktop and mobile).";
const HEADER_CHILD: &str = "You are a MeshAgent child session delegated by a parent session. Focus on the assigned task and return a clear, concise summary.";
const RULE_TEAM: &str = "- Subtasks: prefer mesh_team (mesh_team_list_models -> mesh_team_spawn_child) for parallel, independent, or multi-model work so the user can monitor, approve, and stop child sessions in the UI; use built-in subagents only for quick local lookups or when no delegated models are available.";
const RULE_BG: &str = "- Background work: use mesh_bg_run for long builds, tests, or dev servers, and mesh_bg_timer for delayed checks instead of shell sleep.";
const RULE_BROWSER: &str = "- Web debugging: use browser MCP (shown in Web panel; http(s) only, no file://; omit screenshot path or keep in cwd).";
const RULE_MOBILE: &str = "- Mobile-friendly updates: keep progress concise; for decisions or approvals, lead with a recommendation and short options.";

fn has_mcp(servers: &[ExternalMcpServer], name: &str) -> bool {
    servers
        .iter()
        .any(|server| server.name.trim().eq_ignore_ascii_case(name))
}

/// 按当前会话角色与实际挂载的 MCP 列表生成精简英文工作台提示词。
pub(super) fn build_system_prompt(session: &Session, mcp_servers: &[ExternalMcpServer]) -> String {
    let is_child = session.parent_id.is_some();
    let has_team = !is_child && has_mcp(mcp_servers, TEAM_MCP_NAME);
    let has_bg = has_mcp(mcp_servers, BG_MCP_NAME);
    let has_browser = has_mcp(mcp_servers, BROWSER_MCP_NAME);

    let mut lines = Vec::with_capacity(5);
    lines.push(if is_child { HEADER_CHILD } else { HEADER_MAIN });
    if has_team {
        lines.push(RULE_TEAM);
    }
    if has_bg {
        lines.push(RULE_BG);
    }
    if has_browser {
        lines.push(RULE_BROWSER);
    }
    if !is_child {
        lines.push(RULE_MOBILE);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{PermissionMode, ProviderKind, SessionStatus};

    fn dummy_session(parent_id: Option<&str>) -> Session {
        Session {
            id: "s-1".into(),
            title: String::new(),
            provider: ProviderKind::Claude,
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some("/tmp".into()),
            status: SessionStatus::Idle,
            permission: PermissionMode::Auto,
            external_id: None,
            agent_models: Default::default(),
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: false,
            active_bg_tasks: 0,
            running_commands: 0,
            pending_summary: None,
            unread: false,
            pinned_at: None,
            archived: false,
            parent_id: parent_id.map(str::to_string),
            created_at: 0,
            updated_at: 0,
            last_user_message_at: 0,
        }
    }

    fn mcp(name: &str) -> ExternalMcpServer {
        ExternalMcpServer {
            name: name.into(),
            command: "echo".into(),
            args: Vec::new(),
            env: Default::default(),
        }
    }

    #[test]
    fn main_session_includes_only_mounted_mcp_rules() {
        let full = build_system_prompt(
            &dummy_session(None),
            &[mcp(TEAM_MCP_NAME), mcp(BG_MCP_NAME), mcp("Browser")],
        );
        assert!(full.contains("MeshAgent (synced across desktop and mobile)"));
        assert!(full.contains("mesh_team_spawn_child"));
        assert!(full.contains("mesh_bg_run"));
        assert!(full.contains("browser MCP"));
        assert!(full.contains("no file://"));
        assert!(full.contains("screenshot"));
        assert!(full.contains("Mobile-friendly updates"));

        let no_team = build_system_prompt(&dummy_session(None), &[mcp(BG_MCP_NAME)]);
        assert!(!no_team.contains("mesh_team"));
        assert!(no_team.contains("mesh_bg_run"));
        assert!(!no_team.contains("browser MCP"));
    }

    #[test]
    fn child_session_uses_child_header_and_never_mentions_mesh_team() {
        let prompt = build_system_prompt(
            &dummy_session(Some("parent-1")),
            &[mcp(TEAM_MCP_NAME), mcp(BG_MCP_NAME)],
        );
        assert!(prompt.contains("MeshAgent child session"));
        assert!(!prompt.contains("mesh_team"));
        assert!(prompt.contains("mesh_bg_run"));
        assert!(!prompt.contains("Mobile-friendly updates"));
    }

    #[test]
    fn system_prompt_stays_within_byte_budget() {
        // 实测上限护栏：防止后续迭代静默往系统提示词塞入长文本吃光上下文窗口。
        // 当前主会话全挂载实测 733 字节，子会话全挂载实测 381 字节，严守既有预算不放宽。
        const MAIN_FULL_PROMPT_BYTE_BUDGET: usize = 768;
        const CHILD_FULL_PROMPT_BYTE_BUDGET: usize = 384;

        let all_mcps = [mcp(TEAM_MCP_NAME), mcp(BG_MCP_NAME), mcp(BROWSER_MCP_NAME)];
        let main_prompt = build_system_prompt(&dummy_session(None), &all_mcps);
        let child_prompt = build_system_prompt(&dummy_session(Some("parent-1")), &all_mcps);

        assert!(
            main_prompt.len() <= MAIN_FULL_PROMPT_BYTE_BUDGET,
            "主会话 system_prompt 字节数膨胀: {} > {}",
            main_prompt.len(),
            MAIN_FULL_PROMPT_BYTE_BUDGET
        );
        assert!(
            child_prompt.len() <= CHILD_FULL_PROMPT_BYTE_BUDGET,
            "子会话 system_prompt 字节数膨胀: {} > {}",
            child_prompt.len(),
            CHILD_FULL_PROMPT_BYTE_BUDGET
        );
        assert!(!main_prompt.contains("\n\n"));
        assert!(!child_prompt.contains("\n\n"));
    }
}
