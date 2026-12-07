//! SQL owned by this store operation; statement text is a profiler key.

pub(super) const INSPECT_PRAGMA: &str = "PRAGMA quick_check";
pub(super) const INTEGRITY: &str = "PRAGMA integrity_check";
pub(super) const FOREIGN_KEYS: &str = "PRAGMA foreign_key_check";
pub(super) const DEFINITION: &str = "SELECT sql FROM sqlite_master WHERE name = ?1";
pub(super) const AGENTS: &str = "SELECT data FROM agent_records";
pub(super) const REPLAY_FORMAT: &str =
    "SELECT NOT EXISTS(SELECT 1 FROM requests WHERE protocol != 1)";

// Copy identity columns explicitly, including the cleanup table's INTEGER
// PRIMARY KEY. These strings only interpolate internal schema constants.
pub(super) const REBUILT_TABLES: &[(&str, &str)] = &[
    ("native_sessions", "agent, generation, provider, thread"),
    (
        "native_session_attempts",
        "agent, generation, provider, execution",
    ),
    (
        "native_cleanup_sessions",
        "id, request, agent, generation, provider, thread, remaining, deleted, absent, retained, bytes, warning",
    ),
    (
        "approvals",
        "id, agent, execution, turn, title, message, schema, destructive, state, action, content, reason, created_at, closed_at, response_message",
    ),
];

pub(super) const REBUILT_DEPENDENTS: &[&str] = &[
    "native_session_owners",
    "approvals_pending",
    "approvals_listing",
    "approvals_history",
    "approvals_agent_history",
    "task_approval_changed",
];

pub(super) fn rebuild_table(table: &str, columns: &str, definition: &str) -> String {
    format!(
        "CREATE TEMP TABLE hive_upgrade_rows AS SELECT {columns} FROM {table};
         DROP TABLE {table};
         {definition};
         INSERT INTO {table}({columns}) SELECT {columns} FROM temp.hive_upgrade_rows;
         DROP TABLE temp.hive_upgrade_rows;"
    )
}
