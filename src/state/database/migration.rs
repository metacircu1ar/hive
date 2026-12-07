//! Offline migration preflight never opens authoritative SQLite or its SHM.
mod queries;
pub(in crate::state) mod upgrade;
use super::schema;
use crate::error::{Error, Result};
use crate::sqlite::RuntimeResult as _;
use hive_setup_support::migration::database::Copy;
use rusqlite::Connection;
use std::path::Path;

pub(crate) fn inspect(path: &Path) -> Result<()> {
    inspect_version(path, crate::compatibility::STATE.current)
}

pub(super) fn inspect_version(path: &Path, format: u32) -> Result<()> {
    let _admission = super::database_admission();
    if !super::check_files(path)? {
        return Ok(());
    }
    let copied = Copy::open(path, &atomic_fs::DefaultBarriers).map_err(Error::state_io_from)?;
    {
        let connection = Connection::open(copied.path()).runtime()?;
        validate(&connection, format)?;
        let integrity: String = connection
            .query_row(queries::INSPECT_PRAGMA, [], |r| r.get(0))
            .runtime()?;
        if integrity != "ok" {
            return Err(Error::database_error(
                "Migration database integrity check failed.",
            ));
        }
    }
    copied.check_source().map_err(Error::state_io_from)
}

fn validate(db: &Connection, format: u32) -> Result<()> {
    if format == super::super::format::RELEASED_V1 {
        schema::validate_released_v1(db)?;
        validate_v1_records(db)
    } else {
        schema::validate(db)
    }
}

fn validate_v1_records(db: &Connection) -> Result<()> {
    let mut statement = db.prepare(queries::AGENTS).runtime()?;
    let mut rows = statement.query([]).runtime()?;
    while let Some(row) = rows.next().runtime()? {
        let data: String = row.get(0).runtime()?;
        let agent = crate::runtime::decode_agent(&data)?;
        if !agent.profile.released_v1()
            || agent.tool_catalog != crate::compatibility::AgentCatalog::V1
        {
            return Err(Error::database_error(
                "Agent record is outside released state format 1.",
            ));
        }
    }
    if !db
        .query_row(queries::REPLAY_FORMAT, [], |row| row.get::<_, bool>(0))
        .runtime()?
    {
        return Err(Error::database_error(
            "Request replay is outside released state format 1.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
