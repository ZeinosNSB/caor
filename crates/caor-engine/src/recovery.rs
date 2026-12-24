use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{Engine, database_file_identity};
use crate::history::{self, History, HistoryId};

mod held_attempt;

pub use held_attempt::{
    ACTIVE_ATTEMPT, OCCUPIED_RUN, RESERVED_EFFECT, UNCERTAIN_FAKE_EFFECT, held_attempt,
    supervisor_hold,
};

const DATABASE: &str = "engine.sqlite3";
const ANCHOR: &str = "history-anchor.json";
const JOURNAL: &str = "restore-journal.json";
const NEXT: &str = "restore-next.sqlite3";
const QUARANTINE: &str = "restore-quarantine";

#[derive(Serialize, Deserialize)]
struct Anchor {
    history: HistoryId,
    file: (u64, u64),
}

#[derive(Serialize, Deserialize)]
struct Journal {
    target: HistoryId,
    recovery_id: String,
}

fn persist_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(directory.join(name))?;
    durable_directory(directory)
}

fn durable_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn load<T: serde::de::DeserializeOwned>(path: PathBuf) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_db(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

fn write_db(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

fn identify(db: &Connection) -> Result<(i64, Option<HistoryId>)> {
    let version = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok((
        version,
        if version == i64::from(crate::engine::SCHEMA_VERSION) {
            Some(History::load(db)?.id)
        } else {
            None
        },
    ))
}

fn anchor(root: &Path) -> Result<Option<Anchor>> {
    load(root.join(ANCHOR))
}

pub fn check_anchor(root: &Path, history: &HistoryId) -> Result<()> {
    let saved = anchor(root)?.context("missing enrolled history anchor")?;
    ensure!(
        saved.history == *history && saved.file == database_file_identity(&root.join(DATABASE))?,
        "database does not match enrolled history anchor"
    );
    Ok(())
}

fn checkpoint(db: &Connection) -> Result<()> {
    let (busy, frames, checkpointed): (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    ensure!(
        busy == 0 && frames == checkpointed,
        "could not checkpoint state WAL"
    );
    Ok(())
}

pub fn write_anchor(root: &Path, history: HistoryId) -> Result<()> {
    persist_json(
        root,
        ANCHOR,
        &Anchor {
            history,
            file: database_file_identity(&root.join(DATABASE))?,
        },
    )
}

/// Idempotent install. The staged database already includes the new quarantined
/// generation before the durable journal authorizes replacing the live file.
pub fn resume_install(root: &Path) -> Result<()> {
    let Some(journal): Option<Journal> = load(root.join(JOURNAL))? else {
        return Ok(());
    };
    let destination = root.join(DATABASE);
    let stage = root.join(NEXT);
    if stage.try_exists()? {
        verify_target(&stage, &journal)?;
        if destination.try_exists()? {
            checkpoint(&write_db(&destination)?)?;
        }
        for suffix in ["-wal", "-shm"] {
            let path = root.join(format!("{DATABASE}{suffix}"));
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        durable_directory(root)?;
        failpoint("wal_checkpointed")?;
        fs::rename(stage, &destination)?;
        durable_directory(root)?;
        failpoint("database_replaced")?;
    }
    verify_target(&destination, &journal)?;
    write_anchor(root, journal.target)?;
    failpoint("anchor_installed")?;
    fs::remove_file(root.join(JOURNAL))?;
    durable_directory(root)
}

fn verify_target(path: &Path, journal: &Journal) -> Result<()> {
    let db = read_db(path)?;
    let integrity: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    ensure!(
        integrity == "ok",
        "restored database failed integrity check"
    );
    let history = History::load(&db)?;
    let recovery_id: String = db.query_row(
        "SELECT recovery_id FROM history WHERE generation=?1",
        [&history.id.generation],
        |r| r.get(0),
    )?;
    ensure!(
        history.id == journal.target
            && history.mode == "quarantined"
            && recovery_id == journal.recovery_id,
        "restore journal and candidate database do not match"
    );
    Ok(())
}

pub fn open_service(root: &Path) -> Result<Engine> {
    // A resumed install and a discovered database replacement can both
    // change the evidence inventory under a maintenance process.
    let _maintenance = crate::maintenance::lock(root)?;
    resume_install(root)?;
    let path = root.join(DATABASE);
    let saved = anchor(root)?;
    if let Some(anchor) = &saved {
        let file = database_file_identity(&path)?;
        let (_, found) = identify(&read_db(&path)?)?;
        if file != anchor.file || found.as_ref() != Some(&anchor.history) {
            // Copy before changing any recovered history. Root binding never
            // trusts the imported database's identity or pending effects.
            let source = tempfile::NamedTempFile::new_in(root)?;
            snapshot(&read_db(&path)?, &source)?;
            install(root, source.path())?;
        }
    } else if root.join("database-file").try_exists()? {
        let (dev, ino) = database_file_identity(&path)?;
        if fs::read_to_string(root.join("database-file"))? != format!("{dev}:{ino}\n") {
            let source = tempfile::NamedTempFile::new_in(root)?;
            snapshot(&read_db(&path)?, &source)?;
            install(root, source.path())?;
        }
    }
    Engine::initialize(root)
}

pub fn snapshot(db: &Connection, file: &tempfile::NamedTempFile) -> Result<()> {
    let path = file
        .path()
        .to_str()
        .context("snapshot path must be UTF-8")?;
    db.execute("VACUUM INTO ?1", [path])?;
    file.as_file().sync_all()?;
    Ok(())
}

pub fn install(root: &Path, backup: &Path) -> Result<Value> {
    install_from(root, backup, None)
}

pub fn install_from(root: &Path, backup: &Path, bundle_digest: Option<&str>) -> Result<Value> {
    resume_install(root)?;
    let src = read_db(backup)?;
    let check: String = src.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    let version: i64 = src.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(check == "ok" && version >= 1, "invalid source database");
    let incoming = tempfile::NamedTempFile::new_in(root)?;
    snapshot(&src, &incoming)?;
    drop(src);
    let path = root.join(DATABASE);
    let prior_anchor = anchor(root)?;
    if path.try_exists()? {
        let db = read_db(&path)?;
        let copy = tempfile::NamedTempFile::new_in(root)?;
        snapshot(&db, &copy)?;
        copy.persist(root.join("engine.sqlite3.pre-restore.bak"))?;
        durable_directory(root)?;
    }
    let mut db = write_db(incoming.path())?;
    db.pragma_update(None, "journal_mode", "DELETE")?;
    Engine::migrate(&mut db)?;
    let schema: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let source = History::load(&tx)?;
    let bound = prior_anchor.as_ref().map(|a| &a.history);
    let recovery_id = history::opaque_id()?;
    let target = HistoryId {
        generation: history::opaque_id()?,
        state_id: bound
            .map(|b| Ok(b.state_id.clone()))
            .unwrap_or_else(history::opaque_id)?,
        lineage_id: match bound {
            Some(b) if b.lineage_id == source.id.lineage_id => b.lineage_id.clone(),
            _ => history::opaque_id()?,
        },
    };
    tx.execute(
        "UPDATE history SET mode='historical',legacy_writes=0 WHERE mode<>'historical'",
        [],
    )?;
    tx.execute(
        "INSERT INTO history VALUES (?1,?2,?3,?4,?5,'quarantined',0)",
        params![
            target.generation,
            target.state_id,
            target.lineage_id,
            source.id.generation,
            recovery_id
        ],
    )?;
    if let Some(digest) = bundle_digest {
        tx.execute(
            "INSERT INTO recovery_bundle_source VALUES (?1,?2)",
            params![target.generation, digest],
        )?;
    }
    tx.execute(
        "INSERT INTO journal_cursor VALUES (?1,?2,?2)",
        params![target.generation, source.high_seq],
    )?;
    tx.execute(
        "UPDATE git_operation SET phase='unresolved',evidence='{\"reason\":\"restored_history\"}'
                WHERE phase='claimed'",
        [],
    )?;
    tx.execute(
        "UPDATE managed_worktree SET phase='quarantined' WHERE phase IN ('planned','usable')",
        [],
    )?;
    tx.execute("UPDATE agent_grant SET revoked=1 WHERE revoked=0", [])?;
    tx.execute(
        "UPDATE supervisor_continuation
         SET state=CASE state WHEN 'claimed' THEN 'held' ELSE 'superseded' END
         WHERE state IN ('pending','claimed')",
        [],
    )?;
    // In-flight effects cannot be attributed after swapping history. Do not
    // launch pending historical effects or release a live provider slot.
    tx.execute(
        "UPDATE effect SET state='uncertain' WHERE state IN ('pending','claimed')",
        [],
    )?;
    tx.execute(
        "UPDATE provider_run SET state='uncertain',reason='restored_history'
                WHERE state IN ('requested','starting','ready','stopping')",
        [],
    )?;
    tx.execute(
        "UPDATE git_delivery SET effect_state='uncertain',error_reason='restored_history'
                WHERE effect_state IN ('pending','claimed')",
        [],
    )?;
    for (kind, query) in [
        ("repository", "SELECT id FROM git_repo"),
        (
            "worktree",
            "SELECT id FROM git_worktree WHERE state<>'cleaned'",
        ),
        (
            "attempt",
            "SELECT id FROM attempt WHERE state IN ('queued','active','cancelling')",
        ),
        (
            "provider_run",
            "SELECT id FROM provider_run WHERE state='uncertain'",
        ),
    ] {
        tx.execute(
            &format!("INSERT INTO recovery_hold SELECT ?1,?2,id,'restored_history' FROM ({query})"),
            params![target.generation, kind],
        )?;
    }
    tx.commit()?;
    drop(db);
    incoming.as_file().sync_all()?;
    incoming.persist(root.join(NEXT))?;
    durable_directory(root)?;
    failpoint("generation_staged")?;
    persist_json(
        root,
        JOURNAL,
        &Journal {
            target: target.clone(),
            recovery_id,
        },
    )?;
    failpoint("journal_published")?;
    resume_install(root)?;
    Ok(
        json!({"ok":true,"restore_quarantined":true,"restored_path":path,
        "pre_restore_backup":root.join("engine.sqlite3.pre-restore.bak"),
        "schema_version":schema,"history":target,"bundle_manifest_sha256":bundle_digest}),
    )
}

pub fn inventory(root: &Path) -> Result<Value> {
    let db = read_db(&root.join(DATABASE))?;
    let history = History::load(&db)?;
    let mut stmt = db.prepare(
        "SELECT kind,subject_id,reason FROM recovery_hold
        WHERE generation=?1 ORDER BY kind,subject_id",
    )?;
    let holds = stmt
        .query_map([&history.id.generation], |r| {
            Ok(json!({
                "kind":r.get::<_,String>(0)?,"id":r.get::<_,i64>(1)?,"reason":r.get::<_,String>(2)?
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let current_roots = repository_paths(&db)?;
    let prior_file = root.join("engine.sqlite3.pre-restore.bak");
    let previous_roots = if prior_file.try_exists()? {
        repository_paths(&read_db(&prior_file)?)?
    } else {
        Default::default()
    };
    let repos: Vec<Value> = current_roots
        .union(&previous_roots)
        .map(|registration| {
            let (path, common) = registration;
            let observation =
                crate::git_delivery::recovery_inventory(Path::new(path), Path::new(common));
            json!({"repository":path,"common_dir":common,"observation":observation,
            "in_restored_db":current_roots.contains(registration),
            "in_displaced_db":previous_roots.contains(registration)})
        })
        .collect();
    let operations = if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
        WHERE type='table' AND name='git_operation')",
        [],
        |r| r.get(0),
    )? {
        crate::git_operations::project(&db)?
    } else {
        Vec::new()
    };
    Ok(
        json!({"history":history.id,"mode":history.mode,"holds":holds,"repositories":repos,
        "git_operations":operations,"external_state_witness":"local_inventory_only"}),
    )
}

fn repository_paths(db: &Connection) -> Result<std::collections::BTreeSet<(String, String)>> {
    let known: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
        WHERE type='table' AND name='git_repo')",
        [],
        |r| r.get(0),
    )?;
    if !known {
        return Ok(Default::default());
    }
    let mut stmt = db.prepare("SELECT canonical_root,git_common_dir FROM git_repo ORDER BY id")?;
    let paths = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(paths)
}

pub fn release(root: &Path, expected_generation: &str, reason: &str) -> Result<Value> {
    crate::engine::validate_text(reason)?;
    let inventory = inventory(root)?;
    let mut db = write_db(&root.join(DATABASE))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let history = History::load(&tx)?;
    ensure!(
        history.id.generation == expected_generation,
        "HISTORY_MISMATCH"
    );
    ensure!(history.mode == "quarantined", "state is not quarantined");
    ensure!(
        inventory["history"]["generation"] == expected_generation,
        "inventory is stale"
    );
    let contract: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        contract == i64::from(crate::engine::SCHEMA_VERSION),
        "incompatible recovery review contract"
    );
    tx.execute(
        "INSERT INTO recovery_review(generation,acknowledged_by,reason,inventory,storage_contract)
                VALUES (?1,?2,?3,?4,?5)",
        params![
            expected_generation,
            format!("local-uid:{}", fs::metadata("/proc/self")?.uid()),
            reason,
            inventory.to_string(),
            contract,
        ],
    )?;
    tx.execute(
        "UPDATE history SET mode='active' WHERE generation=?1",
        [expected_generation],
    )?;
    history::event(&tx, "recovery.released", 0)?;
    tx.commit()?;
    if root.join(QUARANTINE).try_exists()? {
        fs::remove_file(root.join(QUARANTINE))?;
        durable_directory(root)?;
    }
    Ok(json!({"ok":true,"history":history.id,"holds_preserved":true}))
}

use std::os::unix::fs::MetadataExt;

fn failpoint(point: &str) -> Result<()> {
    if cfg!(debug_assertions) && std::env::var("CAOR_TEST_RESTORE_FAILURE").as_deref() == Ok(point)
    {
        anyhow::bail!("injected restore interruption at {point}");
    }
    Ok(())
}
