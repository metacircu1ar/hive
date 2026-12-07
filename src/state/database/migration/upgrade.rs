//! Move the released Hive database to format 2 on the engine's private stage.
use super::{queries, schema, validate};
use crate::{sqlite::RuntimeResult as _, state::format};
use hive_setup_support::{files, migration::Step};
use rusqlite::Connection;
use std::{
    io,
    path::{Path, PathBuf},
};

pub(in crate::state) const DATABASE: &str = "runtime/runtime.sqlite";

pub(in crate::state) struct Upgrade {
    database: bool,
}

impl Upgrade {
    pub(in crate::state) fn inspect(root: &Path) -> crate::error::Result<Self> {
        let database = super::super::check_files(&root.join(DATABASE))?;
        Ok(Self { database })
    }

    fn validate_database(&self, root: &Path, version: u32) -> io::Result<()> {
        if format::migration_marker(root).map_err(io::Error::other)? != Some(version) {
            return Err(io::Error::other(
                "Migration marker disagrees with the expected state format.",
            ));
        }
        let path = root.join(DATABASE);
        if super::super::check_files(&path).map_err(io::Error::other)? != self.database {
            return Err(io::Error::other("Migration database presence changed."));
        }
        super::inspect_version(&path, version).map_err(io::Error::other)
    }
}

impl Step for Upgrade {
    fn from(&self) -> u32 {
        format::RELEASED_V1
    }

    fn to(&self) -> u32 {
        2
    }

    fn files(&self, _root: &Path) -> io::Result<Vec<PathBuf>> {
        Ok([
            "format",
            DATABASE,
            "runtime/runtime.sqlite-wal",
            "runtime/runtime.sqlite-shm",
            "runtime/runtime.sqlite-journal",
        ]
        .map(PathBuf::from)
        .into())
    }

    fn databases(&self) -> Vec<PathBuf> {
        if self.database {
            vec![PathBuf::from(DATABASE)]
        } else {
            Vec::new()
        }
    }

    fn validate_before(&self, root: &Path) -> io::Result<()> {
        self.validate_database(root, self.from())
    }

    fn validate_after(&self, root: &Path) -> io::Result<()> {
        self.validate_database(root, self.to())
    }

    fn vacuum(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let db = Connection::open(source).map_err(io::Error::other)?;
        validate(&db, self.from()).map_err(io::Error::other)?;
        let target = destination.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "SQLite backup target requires UTF-8.",
            )
        })?;
        db.execute("VACUUM INTO ?1", [target])
            .map_err(io::Error::other)?;
        let backup = Connection::open(destination).map_err(io::Error::other)?;
        validate(&backup, self.from()).map_err(io::Error::other)?;
        integrity(&backup)
    }

    fn transform(&self, staged: &Path) -> io::Result<()> {
        if self.database {
            rebuild(&staged.join(DATABASE), self.to()).map_err(io::Error::other)?;
        }
        files::write(&staged.join("format"), format::BYTES, true)
    }
}

fn rebuild(path: &Path, version: u32) -> crate::error::Result<()> {
    let canonical = schema::reference()?;
    let mut db = Connection::open(path).runtime()?;
    db.pragma_update(None, "foreign_keys", false).runtime()?;
    let tx = db.transaction().runtime()?;
    let mut definitions = canonical.prepare(queries::DEFINITION).runtime()?;
    for &(table, columns) in queries::REBUILT_TABLES {
        let definition: String = definitions.query_row([table], |row| row.get(0)).runtime()?;
        tx.execute_batch(&queries::rebuild_table(table, columns, &definition))
            .runtime()?;
    }
    for name in queries::REBUILT_DEPENDENTS {
        let definition: String = definitions.query_row([name], |row| row.get(0)).runtime()?;
        tx.execute_batch(&definition).runtime()?;
    }
    tx.pragma_update(None, "user_version", version).runtime()?;
    integrity(&tx).map_err(crate::error::Error::state_io_from)?;
    schema::validate(&tx)?;
    tx.commit().runtime()
}

fn integrity(db: &Connection) -> io::Result<()> {
    let stored: String = db
        .query_row(queries::INTEGRITY, [], |row| row.get(0))
        .map_err(io::Error::other)?;
    let mut keys = db
        .prepare(queries::FOREIGN_KEYS)
        .map_err(io::Error::other)?;
    if stored != "ok" || keys.exists([]).map_err(io::Error::other)? {
        return Err(io::Error::other(
            "Migration database integrity or foreign key check failed.",
        ));
    }
    Ok(())
}
