//! SQLite v4 表结构定义、只读完整性/约束核验与无损索引补齐。

use sqlx::{Connection, SqliteConnection, SqlitePool};

use crate::storage::StoreError;

pub(super) const SCHEMA_VERSION: i64 = 4;

pub(super) const CREATE_BLOB_REFS_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_events_blob_refs ON events(seq) \
     WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
       AND instr(payload_json, 'mesh-blob:sha256:') > 0";

pub(super) const CREATE_SESSION_RESET_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_events_session_reset_seq ON events(session_id, seq) \
     WHERE event_type = 'context_updated' \
       AND instr(payload_json, '\"reset\":\"switch\"') > 0";

pub(super) const CREATE_COLLAB_UNIQUE_ROUND_INDEX_SQL: &str = "CREATE UNIQUE INDEX IF NOT EXISTS idx_collab_turns_parent_child_round \
     ON collab_turns(parent_id, child_id, round)";

pub(super) const REQUIRED_INDEX_DDLS: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_sessions_parent_id ON sessions(parent_id)",
    "CREATE INDEX IF NOT EXISTS idx_sessions_archived_updated \
        ON sessions(archived, updated_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_sessions_parent_archived_created \
        ON sessions(parent_id, archived, created_at, id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_parent \
        ON collab_turns(parent_id, created_at, round, turn_id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_parent_child \
        ON collab_turns(parent_id, child_id, created_at, round, turn_id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_child_id ON collab_turns(child_id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_unhandled_parent \
        ON collab_turns(parent_id, created_at, round, turn_id) WHERE handled_at IS NULL",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_running \
        ON collab_turns(status, parent_id) WHERE status = 'running'",
    "CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq)",
    "CREATE INDEX IF NOT EXISTS idx_events_session_type_seq ON events(session_id, event_type, seq)",
    CREATE_BLOB_REFS_INDEX_SQL,
    CREATE_SESSION_RESET_INDEX_SQL,
];

pub(super) const SCHEMA: &[&str] = &[
    "CREATE TABLE meta (\
        key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE sessions (\
        id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
        model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
        status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
        archived INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, pinned_at INTEGER, context_used INTEGER, \
        context_limit INTEGER NOT NULL DEFAULT 0, \
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
        last_user_message_at INTEGER NOT NULL DEFAULT 0, \
        effort TEXT, fast INTEGER NOT NULL DEFAULT 0, thinking INTEGER NOT NULL DEFAULT 0, \
        context_tier TEXT, agent_profiles_json TEXT, \
        auto_continue_paused INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX idx_sessions_parent_id ON sessions(parent_id)",
    "CREATE INDEX idx_sessions_archived_updated ON sessions(archived, updated_at DESC)",
    "CREATE INDEX idx_sessions_parent_archived_created \
        ON sessions(parent_id, archived, created_at, id)",
    "CREATE TABLE collab_turns (\
        turn_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL, child_id TEXT NOT NULL, \
        round INTEGER NOT NULL, status TEXT NOT NULL, start_seq INTEGER, end_seq INTEGER, \
        error TEXT, handled_at INTEGER, created_at INTEGER NOT NULL, finished_at INTEGER)",
    "CREATE INDEX idx_collab_turns_parent \
        ON collab_turns(parent_id, created_at, round, turn_id)",
    "CREATE INDEX idx_collab_turns_parent_child \
        ON collab_turns(parent_id, child_id, created_at, round, turn_id)",
    "CREATE INDEX idx_collab_turns_child_id ON collab_turns(child_id)",
    "CREATE INDEX idx_collab_turns_unhandled_parent \
        ON collab_turns(parent_id, created_at, round, turn_id) WHERE handled_at IS NULL",
    "CREATE INDEX idx_collab_turns_running \
        ON collab_turns(status, parent_id) WHERE status = 'running'",
    CREATE_COLLAB_UNIQUE_ROUND_INDEX_SQL,
    "CREATE TABLE events (\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
        session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)",
    "CREATE INDEX idx_events_session_seq ON events(session_id, seq)",
    "CREATE INDEX idx_events_session_type_seq ON events(session_id, event_type, seq)",
    CREATE_BLOB_REFS_INDEX_SQL,
    CREATE_SESSION_RESET_INDEX_SQL,
    "CREATE TABLE links (\
        id TEXT PRIMARY KEY, name TEXT NOT NULL, \
        token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
        last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE external_mcps (\
        name TEXT PRIMARY KEY, payload_json TEXT NOT NULL)",
];

const REQUIRED_PRIMARY_KEYS: &[(&str, &str)] = &[
    ("meta", "key"),
    ("sessions", "id"),
    ("collab_turns", "turn_id"),
    ("events", "seq"),
    ("links", "id"),
    ("external_mcps", "name"),
];

fn is_constraint_keyword(token: &str) -> bool {
    matches!(
        token.to_ascii_uppercase().as_str(),
        "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN" | "CONSTRAINT"
    )
}

fn schema_table_columns<'a>(stmts: &[&'a str]) -> Vec<(&'a str, Vec<&'a str>)> {
    stmts
        .iter()
        .filter_map(|stmt| {
            let rest = stmt.trim().strip_prefix("CREATE TABLE ")?;
            let (table, body) = rest.split_once('(')?;
            let cols = body
                .trim_end()
                .strip_suffix(')')?
                .split(',')
                .filter_map(|def| def.split_whitespace().next())
                .filter(|tok| !is_constraint_keyword(tok))
                .collect();
            Some((table.trim(), cols))
        })
        .collect()
}

/// 同代 v4 允许在线无损补齐的增量列（旧 v4 库升级时先验约束再在单事务内 ADD COLUMN + 回填）。
const ADDITIVE_V4_COLUMNS: &[(&str, &str, &str, &str)] = &[(
    "sessions",
    "last_user_message_at",
    "ALTER TABLE sessions ADD COLUMN last_user_message_at INTEGER NOT NULL DEFAULT 0",
    "UPDATE sessions SET last_user_message_at = updated_at WHERE last_user_message_at = 0",
)];

enum SchemaState {
    ReadyV4,
    NeedsAdditiveV4(Vec<usize>),
    Empty,
}

async fn verify_table_constraints(conn: &mut SqliteConnection) -> Result<(), StoreError> {
    for &(table, pk_col) in REQUIRED_PRIMARY_KEYS {
        let pragma = format!("PRAGMA table_info({table})");
        let cols: Vec<(i64, String, String, i64, Option<String>, i64)> = sqlx::query_as(&pragma)
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        let Some(info) = cols.iter().find(|c| c.1 == pk_col) else {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但表 {table} 缺少主键列 {pk_col}，禁止自动覆写"
            )));
        };
        if info.5 != 1 {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但表 {table}.{pk_col} 缺失 PRIMARY KEY 约束，禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
            )));
        }
        if cols.iter().filter(|c| c.5 > 0).count() != 1 {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但表 {table}.{pk_col} 存在复合 PRIMARY KEY 约束，禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
            )));
        }
        if table == "events" && pk_col == "seq" && !info.2.eq_ignore_ascii_case("INTEGER") {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但表 events.seq 列类型非 INTEGER（实际为 {}），禁止自动覆写",
                info.2
            )));
        }
    }
    let events_ddl: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'events'",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| StoreError::Init(err.to_string()))?;
    if !events_ddl
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("AUTOINCREMENT"))
    {
        return Err(StoreError::Init(format!(
            "数据库版本为 v{SCHEMA_VERSION} 但表 events.seq 缺少 AUTOINCREMENT 约束（可能导致序号复用），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
        )));
    }
    let link_indexes: Vec<(i64, String, i64, String, i64)> =
        sqlx::query_as("PRAGMA index_list(links)")
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    let mut has_unique_token_hash = false;
    for (_, name, unique, _, partial) in link_indexes {
        if unique == 0 || partial != 0 {
            continue;
        }
        let info_sql = format!("PRAGMA index_info(\"{}\")", name.replace('"', "\"\""));
        let idx_cols: Vec<(i64, i64, Option<String>)> = sqlx::query_as(&info_sql)
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        if idx_cols.len() == 1 && idx_cols[0].2.as_deref() == Some("token_hash") {
            has_unique_token_hash = true;
            break;
        }
    }
    if !has_unique_token_hash {
        return Err(StoreError::Init(format!(
            "数据库版本为 v{SCHEMA_VERSION} 但表 links.token_hash 缺少 UNIQUE 约束，禁止自动覆写"
        )));
    }
    Ok(())
}

async fn inspect_schema(conn: &mut SqliteConnection) -> Result<SchemaState, StoreError> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if version == SCHEMA_VERSION {
        let existing: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(&mut *conn)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        let required = schema_table_columns(SCHEMA);
        let missing: Vec<&str> = required
            .iter()
            .map(|(table, _)| *table)
            .filter(|name| !existing.iter().any(|row| row == name))
            .collect();
        if !missing.is_empty() {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但缺少必要表（{}），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）",
                missing.join(", ")
            )));
        }
        let mut missing_additive = Vec::new();
        for (table, required_cols) in &required {
            let pragma = format!("PRAGMA table_info({table})");
            let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
                sqlx::query_as(&pragma)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(|err| StoreError::Init(err.to_string()))?;
            let mut missing_cols: Vec<&str> = Vec::new();
            for &col in required_cols {
                if cols.iter().any(|info| info.1 == col) {
                    continue;
                }
                if let Some(idx) = ADDITIVE_V4_COLUMNS
                    .iter()
                    .position(|&(t, c, _, _)| t == *table && c == col)
                {
                    missing_additive.push(idx);
                } else {
                    missing_cols.push(col);
                }
            }
            if !missing_cols.is_empty() {
                return Err(StoreError::Init(format!(
                    "数据库版本为 v{SCHEMA_VERSION} 但表 {table} 缺少必要列（{}），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）",
                    missing_cols.join(", ")
                )));
            }
        }
        verify_table_constraints(conn).await?;
        if missing_additive.is_empty() {
            return Ok(SchemaState::ReadyV4);
        }
        return Ok(SchemaState::NeedsAdditiveV4(missing_additive));
    }
    if version != 0 {
        return Err(StoreError::Init(format!(
            "不支持的数据库版本 user_version = {version}（仅支持 v{SCHEMA_VERSION}），禁止自动迁移或覆写；请更新程序或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
        )));
    }
    let object_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if object_count > 0 {
        return Err(StoreError::Init(format!(
            "检测到非空且无版本号的旧版数据库（user_version = 0），v{SCHEMA_VERSION} 不再自动迁移或覆写旧数据；请更换全新的数据目录（--data-dir / MESHAGENT_HOME）后重试"
        )));
    }
    Ok(SchemaState::Empty)
}

/// 运行只读 `PRAGMA quick_check(1)` 核验数据库页与索引完整性，发现损坏时拒绝打开且不改写原文件。
pub(super) async fn verify_integrity(conn: &mut SqliteConnection) -> Result<(), StoreError> {
    let result: String = sqlx::query_scalar("PRAGMA quick_check(1)")
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| StoreError::Init(format!("数据库完整性校验失败: {err}")))?;
    if !result.eq_ignore_ascii_case("ok") {
        return Err(StoreError::Init(format!(
            "数据库完整性校验失败（{result}），禁止继续写入以免扩大损坏；请先备份后检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
        )));
    }
    Ok(())
}

/// 校验同代 v4 库或对空库执行单事务原子建表并标记 `PRAGMA user_version = 4`。
pub(super) async fn init_or_verify_schema(
    conn: &mut SqliteConnection,
    read_only: bool,
) -> Result<(), StoreError> {
    if read_only {
        return match inspect_schema(conn).await? {
            SchemaState::ReadyV4 => Ok(()),
            SchemaState::NeedsAdditiveV4(_) => Err(StoreError::Init(format!(
                "只读数据库缺少 v{SCHEMA_VERSION} 增量列，请先以可写模式启动一次完成无损升级"
            ))),
            SchemaState::Empty => Err(StoreError::Init(format!(
                "只读数据库为空或未初始化为 v{SCHEMA_VERSION}，无法在只读模式下建表"
            ))),
        };
    }
    init_schema_with(conn, SCHEMA).await
}

/// 为既有 v4 库补齐全部 7 个核心索引与协作轮次唯一索引（老库已含重复轮号时仅告警不阻塞启动）。
pub(super) async fn ensure_indexes(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS pending_messages(
      session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
      id TEXT NOT NULL, position INTEGER, preview TEXT, images_json TEXT NOT NULL, question_id TEXT,
      PRIMARY KEY(session_id,id))",
    )
    .execute(pool)
    .await
    .map_err(|err| StoreError::Init(err.to_string()))?;
    for ddl in REQUIRED_INDEX_DDLS {
        sqlx::query(ddl)
            .execute(pool)
            .await
            .map_err(|err| StoreError::Init(format!("初始化数据库索引失败: {err}")))?;
    }
    if let Err(err) = sqlx::query(CREATE_COLLAB_UNIQUE_ROUND_INDEX_SQL)
        .execute(pool)
        .await
    {
        tracing::warn!("为既有 v4 库补建协作轮次唯一索引失败（可能存在历史重复轮号）: {err}");
    }
    Ok(())
}

pub(super) async fn init_schema_with(
    conn: &mut SqliteConnection,
    stmts: &[&str],
) -> Result<(), StoreError> {
    // 先只读检查，拒绝旧库或未知版本时不开启写事务、不改写原文件。
    match inspect_schema(conn).await? {
        SchemaState::ReadyV4 => return Ok(()),
        SchemaState::NeedsAdditiveV4(_) => {
            let mut tx = conn
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
            if let SchemaState::NeedsAdditiveV4(indices) = inspect_schema(&mut tx).await? {
                for idx in indices {
                    let (_, _, alter_sql, backfill_sql) = ADDITIVE_V4_COLUMNS[idx];
                    sqlx::query(alter_sql)
                        .execute(&mut *tx)
                        .await
                        .map_err(|err| StoreError::Init(err.to_string()))?;
                    sqlx::query(backfill_sql)
                        .execute(&mut *tx)
                        .await
                        .map_err(|err| StoreError::Init(err.to_string()))?;
                }
            }
            tx.commit()
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
            return Ok(());
        }
        SchemaState::Empty => {}
    }

    // 空库在单次 BEGIN IMMEDIATE 事务内二次核对、建表并写入 user_version = 4。
    let mut tx = conn
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if matches!(inspect_schema(&mut tx).await?, SchemaState::ReadyV4) {
        tx.commit()
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        return Ok(());
    }
    for stmt in stmts {
        sqlx::query(stmt)
            .execute(&mut *tx)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    }
    sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
        .execute(&mut *tx)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    tx.commit()
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    Ok(())
}
