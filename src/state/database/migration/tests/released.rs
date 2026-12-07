//! Start with the schema frozen by the released binary. The matrix separately
//! generates a populated root with that actual binary.
use super::*;
use crate::compatibility::AgentCatalog;
use serde_json::Value;

fn create_v1(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    let objects: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../compatibility/contracts/runtime-schema.json"
    ))
    .unwrap();
    for kind in [
        "CREATE TABLE ",
        "CREATE VIEW ",
        "CREATE INDEX ",
        "CREATE UNIQUE INDEX ",
        "CREATE TRIGGER ",
    ] {
        for sql in objects
            .iter()
            .filter_map(|row| row["sql"].as_str())
            .filter(|sql| sql.starts_with(kind))
        {
            db.execute_batch(sql).unwrap();
        }
    }
    let marker: Value = serde_json::from_str(include_str!(
        "../../../../compatibility/contracts/database-marker.json"
    ))
    .unwrap();
    db.pragma_update(
        None,
        "application_id",
        marker["application_id"].as_i64().unwrap(),
    )
    .unwrap();
    db.pragma_update(
        None,
        "user_version",
        marker["user_version"].as_i64().unwrap(),
    )
    .unwrap();
    db.execute_batch("INSERT INTO runtime_counts VALUES(1,0,0); PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;").unwrap();
    schema::validate_released_v1(&db).unwrap();
    db
}

fn populate(db: &Connection) {
    let agent = crate::runtime::test_support::AgentBuilder::new("worker")
        .configure(|agent| agent.tool_catalog = AgentCatalog::V1)
        .build();
    let raw = serde_json::to_string(&agent).unwrap();
    let hot = schema::HOT;
    let values = hot
        .iter()
        .map(|name| format!("json_extract(?1, '$.{name}')"))
        .collect::<Vec<_>>()
        .join(",");
    let insert = format!(
        "INSERT INTO agents(id,data,process_options,{}) SELECT 'worker',?1,'{{}}',{values}",
        hot.join(",")
    );
    db.execute(&insert, [raw]).unwrap();
    db.execute_batch(
        "
        INSERT INTO requests VALUES('worker','retry','{}','{}',1);
        INSERT INTO native_sessions VALUES('worker','generation','codex','thread');
        INSERT INTO native_session_attempts VALUES('worker','generation','codex','execution');
        INSERT INTO native_session_paths VALUES('worker','generation','codex','thread','rollout',1);
        INSERT INTO native_cleanup_jobs VALUES('cleanup','{}');
        INSERT INTO native_cleanup_sessions(id,request,agent,generation,provider,thread,remaining)
            VALUES(47,'cleanup','retired','old','claude','saved',1);
        INSERT INTO native_cleanup_files VALUES(68,47,'{}');
        INSERT INTO approvals(id,agent,execution,turn,message,destructive,state,created_at)
            VALUES('ask','worker','execution','turn','continue?',0,'pending',1);
    ",
    )
    .unwrap();
}

#[test]
fn released_format_upgrade_preserves_wal_relationships_and_replay() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = root.join("runtime");
    crate::state::directory(&runtime).unwrap();
    let path = root.join(upgrade::DATABASE);
    let marker = include_bytes!("../../../../compatibility/contracts/state-marker.json");
    files::write(&root.join("format"), marker, true).unwrap();
    let db = create_v1(&path);
    populate(&db);
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    drop(db);
    for entry in fs::read_dir(&runtime).unwrap() {
        fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let wal = fs::read(runtime.join("runtime.sqlite-wal")).unwrap();
    let step = upgrade::Upgrade::inspect(&root).unwrap();
    step.validate_before(&root).unwrap();
    let engine = Engine::new(&root, &root, Path::new("format"), &|| Ok(())).unwrap();
    let receipt = engine.apply(&step, &atomic_fs::DefaultBarriers).unwrap();
    let backup = root.join("backups").join(receipt.backup);
    assert_eq!(fs::read(backup.join("format")).unwrap(), marker);
    assert_eq!(fs::read(backup.join(upgrade::DATABASE)).unwrap(), before);
    assert_eq!(
        fs::read(backup.join("runtime/runtime.sqlite-wal")).unwrap(),
        wal
    );
    let updated = Connection::open(&path).unwrap();
    schema::validate(&updated).unwrap();
    for sql in [
        "SELECT count(*) FROM requests WHERE sender='worker' AND id='retry' AND protocol=1",
        "SELECT count(*) FROM native_cleanup_files f JOIN native_cleanup_sessions s ON s.id=f.session WHERE f.id=68 AND s.id=47",
        "SELECT count(*) FROM native_session_paths p JOIN native_sessions s USING(agent,generation,provider,thread) WHERE p.path='rollout'",
        "SELECT count(*) FROM native_session_attempts WHERE execution='execution'",
        "SELECT count(*) FROM approvals WHERE id='ask' AND origin='ask' AND native_delivery IS NULL",
        "SELECT count(*) FROM agents WHERE json_extract(data,'$.tool_catalog')=1",
    ] {
        assert_eq!(
            updated.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(),
            1,
            "{sql}"
        );
    }
    assert!(
        !updated
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn released_format_refuses_catalog_two_under_old_marker() {
    let temp = tempfile::tempdir().unwrap();
    let db = create_v1(&temp.path().join("db"));
    populate(&db);
    db.execute_batch("UPDATE agents SET data=json_set(data,'$.tool_catalog',2)")
        .unwrap();
    assert!(validate(&db, 1).is_err());
}

#[test]
fn released_format_without_database_upgrades_only_the_marker() {
    let temp = tempfile::tempdir().unwrap();
    let state = crate::state::State::new(temp.path().join("state")).unwrap();
    drop(state.initialize().unwrap());
    let path = state.root.join("format");
    files::write(
        &path,
        include_bytes!("../../../../compatibility/contracts/state-marker.json"),
        true,
    )
    .unwrap();
    assert_eq!(
        state.check_format().unwrap_err().code(),
        "unsupported_schema"
    );
    let preview = state.upgrade(true).unwrap();
    assert_eq!(preview.steps, [(1, 2)]);
    assert_eq!(preview.format, 1);
    assert!(!state.root.join("backups").exists());
    assert_eq!(state.upgrade(false).unwrap().status, "upgraded");
    assert!(!state.root.join(upgrade::DATABASE).exists());
    state.check_format().unwrap();
    assert!(state.upgrade(false).unwrap().steps.is_empty());
}

#[test]
fn released_format_recovers_on_both_sides_of_marker_publication() {
    struct Interrupt<'a> {
        root: &'a Path,
        seen_format: u32,
    }
    impl atomic_fs::Barriers for Interrupt<'_> {
        fn observe(&self, step: atomic_fs::Step) -> io::Result<()> {
            if step == atomic_fs::Step::BeforeDirectorySync
                && self
                    .root
                    .join(hive_setup_support::migration::PENDING)
                    .exists()
            {
                let marker: Value = serde_json::from_slice(&fs::read(self.root.join("format"))?)?;
                if marker["format"] == self.seen_format {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
            }
            Ok(())
        }
    }
    for version in [1, 2] {
        let temp = tempfile::tempdir().unwrap();
        let state = crate::state::State::new(temp.path().join("state")).unwrap();
        drop(state.initialize().unwrap());
        let root = state.root.canonicalize().unwrap();
        files::write(&root.join("format"), b"{\"format\":1}\n", true).unwrap();
        let step = upgrade::Upgrade::inspect(&root).unwrap();
        {
            let owner = state.migration_ownership().unwrap();
            let check = || owner.check().map_err(io::Error::other);
            let engine = Engine::new(&root, &root, Path::new("format"), &check).unwrap();
            assert!(
                engine
                    .apply(
                        &step,
                        &Interrupt {
                            root: &root,
                            seen_format: version
                        }
                    )
                    .is_err()
            );
        }
        assert_eq!(
            state.check_format().unwrap_err().code(),
            "recovery_required"
        );
        let before = fs::read(root.join(hive_setup_support::migration::PENDING)).unwrap();
        let plan = state.upgrade(true).unwrap();
        assert_eq!(plan.status, "recovery_required");
        assert_eq!(plan.format, version);
        assert_eq!(
            fs::read(root.join(hive_setup_support::migration::PENDING)).unwrap(),
            before
        );
        assert_eq!(state.upgrade(false).unwrap().status, "recovered");
        state.check_format().unwrap();
    }
}
