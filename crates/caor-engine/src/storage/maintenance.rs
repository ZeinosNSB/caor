use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::require;
use crate::history::History;

pub const DRIVER_DIRECTORY: &str = "git-operation-receipts";
pub const EVIDENCE_DIRECTORY: &str = "verification-evidence";
const SCRATCH_DIRECTORY: &str = "verification-scratch";
pub const DRIVER_LIMIT: usize = 256 * 1024;
pub const EVIDENCE_LIMIT: usize = 32768;

pub struct MaintenanceLock(File);

impl Drop for MaintenanceLock {
    fn drop(&mut self) {
        // Closing is insufficient if a concurrent fork inherited the open
        // file description before exec. Release the advisory lock explicitly.
        let _ = self.0.unlock();
    }
}

pub fn lock(root: &Path) -> Result<MaintenanceLock> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("storage-maintenance.lock"))?;
    let info = lock.metadata()?;
    ensure!(
        info.is_file() && info.nlink() == 1 && info.uid() == uid() && info.mode() & 0o077 == 0,
        "invalid storage lock"
    );
    lock.try_lock()
        .context("another storage maintenance action is active")?;
    Ok(MaintenanceLock(lock))
}

pub fn uid() -> u32 {
    caor_runtime::sys::effective_uid()
}

pub fn open_database(root: &Path, write: bool) -> Result<Connection> {
    let path = root.join("engine.sqlite3");
    let identity = crate::engine::database_file_identity(&path)?;
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(&path, flags)?;
    ensure!(
        identity == crate::engine::database_file_identity(&path)?,
        "database was replaced"
    );
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    db.pragma_update(None, "foreign_keys", true)?;
    if write {
        db.pragma_update(None, "synchronous", "FULL")?;
    }
    Ok(db)
}

fn available_bytes(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and info is sized for statvfs output.
    let result = unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: statvfs succeeded and initialized its output.
    let info = unsafe { info.assume_init() };
    #[allow(clippy::useless_conversion)]
    let avail = u64::from(info.f_bavail);
    Ok(avail.saturating_mul(info.f_frsize))
}

pub fn check_command_budget(db: &Connection, root: &Path, added: usize) -> Result<()> {
    let (used, budget, floor): (i64, Option<i64>, Option<i64>) = db.query_row(
        "SELECT command_key_bytes,command_key_budget,free_space_floor FROM storage_policy WHERE id=1",
        [], |row| Ok((row.get(0)?, row.get(1)?,row.get(2)?)),
    )?;
    let added_i64 = i64::try_from(added).unwrap_or(i64::MAX);
    require(
        budget.is_none_or(|budget| used.saturating_add(added_i64) <= budget),
        "STORAGE_BUDGET_EXCEEDED",
        "permanent command identity budget exhausted; inspect storage before admitting new work",
    )?;
    if let Some(floor) = floor {
        let floor_u64 = u64::try_from(floor)
            .map_err(|_| anyhow::anyhow!("configured free-space floor must be nonnegative"))?;
        require(
            available_bytes(root)? >= floor_u64,
            "STORAGE_BUDGET_EXCEEDED",
            "state filesystem is below the configured free-space floor",
        )?;
    }
    Ok(())
}

pub fn set_budget(
    root: &Path,
    generation: &str,
    bytes: Option<i64>,
    free_floor: bool,
) -> Result<Value> {
    ensure!(
        bytes.is_none_or(|bytes| bytes > 0),
        "budget must be positive"
    );
    let _lock = lock(root)?;
    let mut db = open_database(root, true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    active(&tx, root, generation)?;
    let statement = if free_floor {
        "UPDATE storage_policy SET free_space_floor=?1 WHERE id=1"
    } else {
        "UPDATE storage_policy SET command_key_budget=?1 WHERE id=1"
    };
    tx.execute(statement, [bytes])?;
    tx.commit()?;
    status(&db, root)
}

fn active(db: &Connection, root: &Path, generation: &str) -> Result<History> {
    let history = History::load(db)?;
    ensure!(
        history.id.generation == generation
            && history.mode == "active"
            && !root.join("restore-quarantine").try_exists()?
            && !root.join("restore-journal.json").try_exists()?,
        "stale or quarantined history"
    );
    crate::recovery::check_anchor(root, &history.id)?;
    Ok(history)
}

pub fn status(db: &Connection, root: &Path) -> Result<Value> {
    let history = History::load(db)?;
    let page: i64 = db.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let pages: i64 = db.pragma_query_value(None, "page_count", |r| r.get(0))?;
    let free: i64 = db.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    let values: Value = db.query_row(
        "SELECT json_object(
            'command_key_payload_bytes',command_key_bytes,'command_key_budget',command_key_budget,
            'free_space_floor',free_space_floor,
            'command_keys',(SELECT count(*) FROM command_key),
            'command_replies',(SELECT count(*) FROM command_reply),
            'verification_artifact_bytes',(SELECT coalesce(sum(artifact_bytes),0) FROM verification_evidence),
            'verification_artifacts',(SELECT count(*) FROM verification_evidence),
            'deletions_pending',(SELECT count(*) FROM driver_receipt_retirement WHERE phase='deleting'),
            'unresolved_operations',(SELECT count(*) FROM git_operation WHERE phase IN ('unresolved','abandoned')),
            'repo_fences',(SELECT count(*) FROM git_repo_fence))
         FROM storage_policy WHERE id=1",
        [], |r| r.get::<_, String>(0),
    ).and_then(|s| serde_json::from_str(&s).map_err(|err|
        rusqlite::Error::FromSqlConversionFailure(0,rusqlite::types::Type::Text,Box::new(err))))?;
    Ok(
        json!({"ok":true,"history":history.id,"mode":history.mode,"high_seq":history.high_seq,
        "retained_after":history.retained_after,"page_size":page,"pages":pages,"reclaimable_pages":free,
        "db_bytes":fs::metadata(root.join("engine.sqlite3"))?.len(),"filesystem_available_bytes":available_bytes(root)?,
        "wal_bytes":file_size(&root.join("engine.sqlite3-wal"))?,"storage":values}),
    )
}

fn file_size(path: &Path) -> Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => Ok(info.len()),
        Ok(_) => anyhow::bail!("unexpected storage entry type"),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

const EVENT_BATCH: i64 = 512;
const REPLY_BATCH: i64 = 128;
const ACTIVITY_BATCH: i64 = 512;

// No background timer or inherited activation. Each call authorizes one
// bounded batch, and names the current generation explicitly.
pub fn prune(
    root: &Path,
    generation: &str,
    retired: Option<&str>,
    keep_events: i64,
    apply: bool,
) -> Result<Value> {
    ensure!(
        keep_events >= if retired.is_some() { 0 } else { 100 },
        "retain at least 100 recent sequences in the active generation"
    );
    let _lock = lock(root)?;
    let mut db = open_database(root, apply)?;
    let behavior = if apply {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db.transaction_with_behavior(behavior)?;
    let current = active(&tx, root, generation)?;
    let selected = retired.unwrap_or(generation);
    let (high_seq, previous_floor) = if retired.is_some() {
        tx.query_row(
            "SELECT high_seq,retained_after FROM journal_cursor JOIN history USING(generation)
            WHERE generation=?1 AND mode='historical'",
            [selected],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .context("selected event generation is not historical")?
    } else {
        (current.high_seq, current.retained_after)
    };
    let through = high_seq
        .saturating_sub(keep_events)
        .min(previous_floor.saturating_add(EVENT_BATCH))
        .max(previous_floor);
    let events: i64 = tx.query_row(
        "SELECT count(*) FROM event WHERE generation=?1 AND seq>?2 AND seq<=?3",
        params![selected, previous_floor, through],
        |r| r.get(0),
    )?;
    // No eligible command currently creates a Git operation or provider
    // effect. Keep the explicit Git exclusion to protect future callers.
    let replies = {
        let mut stmt = tx.prepare(
            "SELECT r.generation,r.principal,r.request_id FROM command_reply r
             WHERE r.expires_after<=unixepoch()
               AND NOT EXISTS (SELECT 1 FROM git_operation o WHERE
                 (o.generation,o.principal,o.request_id)=(r.generation,r.principal,r.request_id))
             ORDER BY r.expires_after LIMIT ?1",
        )?;
        stmt.query_map([REPLY_BATCH], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let activity_pruned = if apply {
        tx.execute(
            "DELETE FROM event WHERE generation=?1 AND seq>?2 AND seq<=?3",
            params![selected, previous_floor, through],
        )?;
        tx.execute(
            "UPDATE journal_cursor SET retained_after=?2 WHERE generation=?1",
            params![selected, through],
        )?;
        let mut delete = tx.prepare_cached(
            "DELETE FROM command_reply WHERE (generation,principal,request_id)=(?1,?2,?3)",
        )?;
        for (g, p, id) in &replies {
            delete.execute(params![g, p, id])?;
        }
        let pruned = crate::activity::prune_batch(&tx, ACTIVITY_BATCH)?;
        failpoint("before_prune_commit")?;
        pruned
    } else {
        crate::activity::count_prunable(&tx, ACTIVITY_BATCH)?
    };
    tx.commit()?;
    Ok(
        json!({"ok":true,"applied":apply,"history":current.id,"event_generation":selected,"high_seq":high_seq,
        "previous_floor":previous_floor,"through":through,"events":events,"replies":replies.len(),"activity":activity_pruned}),
    )
}

pub fn checkpoint(root: &Path) -> Result<Value> {
    let _lock = lock(root)?;
    let db = open_database(root, true)?;
    let (busy, frames, checkpointed): (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    Ok(
        json!({"ok":true,"busy":busy!=0,"wal_frames":frames,"checkpointed_frames":checkpointed,
        "reader_or_writer_lag":frames>checkpointed}),
    )
}

pub fn operation_name(id: &str) -> Result<String> {
    ensure!(
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid operation ID"
    );
    Ok(format!("{id}.json"))
}

pub fn directory(path: &Path) -> Result<File> {
    let fd = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let info = fd.metadata()?;
    ensure!(
        info.uid() == uid() && info.mode() & 0o022 == 0,
        "invalid artifact directory owner or permissions"
    );
    Ok(fd)
}

use std::os::fd::AsRawFd;

pub fn from_dir(dir: &File, name: &str) -> std::path::PathBuf {
    #[cfg(target_os = "linux")]
    let base = Path::new("/proc/self/fd");
    #[cfg(target_os = "macos")]
    let base = Path::new("/dev/fd");
    base.join(dir.as_raw_fd().to_string()).join(name)
}

pub struct ArtifactFile {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub dev: String,
    pub ino: String,
}

pub fn read_artifact(dir: &File, name: &str, limit: usize) -> Result<Option<ArtifactFile>> {
    let fd = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(from_dir(dir, name))
    {
        Ok(fd) => fd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let info = fd.metadata()?;
    ensure!(
        info.is_file()
            && info.nlink() == 1
            && info.uid() == uid()
            && info.mode() & 0o077 == 0
            && info.len() <= limit as u64,
        "invalid artifact file"
    );
    let mut bytes = Vec::new();
    (&fd).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let after = fd.metadata()?;
    ensure!(
        bytes.len() as u64 == info.len()
            && info.len() == after.len()
            && info.mtime() == after.mtime()
            && info.mtime_nsec() == after.mtime_nsec()
            && info.ctime() == after.ctime()
            && info.ctime_nsec() == after.ctime_nsec(),
        "artifact changed during read"
    );
    Ok(Some(ArtifactFile {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes,
        dev: info.dev().to_string(),
        ino: info.ino().to_string(),
    }))
}

pub fn validate_driver(bytes: &[u8], id: &str, generation: &str, instance: &str) -> Result<Value> {
    let record: Value = serde_json::from_slice(bytes)?;
    ensure!(
        record["operation"] == id
            && record["generation"] == generation
            && record["instance"] == instance,
        "driver receipt does not bind to the claim"
    );
    let observation = &record["observation"];
    ensure!(
        observation
            .as_object()
            .is_some_and(|object| object.len() == 1
                && (object
                    .get("Applied")
                    .and_then(Value::as_array)
                    .is_some_and(|pair| pair.len() == 2
                        && pair[0].is_object()
                        && (pair[1].is_object() || pair[1].is_null()))
                    || object.get("Absent").is_some_and(Value::is_object))),
        "invalid driver observation shape"
    );
    Ok(observation.clone())
}

pub fn retire_driver(root: &Path, generation: &str, id: &str, apply: bool) -> Result<Value> {
    let name = operation_name(id)?;
    let _lock = lock(root)?;
    let db = open_database(root, apply)?;
    active(&db, root, generation)?;
    // An operation in an immutable settled phase with no fence cannot be
    // scheduled, reconciled, or republish an observation through the engine.
    let (origin, instance, phase, evidence): (String, String, String, String) = db
        .query_row(
            "SELECT generation,claim_instance,phase,evidence FROM git_operation o
         WHERE operation_id=?1 AND generation=?2 AND phase IN ('applied','absent')
           AND NOT EXISTS(SELECT 1 FROM git_repo_fence f WHERE f.operation_id=o.operation_id)",
            params![id, generation],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .context("driver receipt is not known to be settled and unfenced")?;
    let directory = directory(&root.join(DRIVER_DIRECTORY))?;
    let dir_info = directory.metadata()?;
    let dir_dev = dir_info.dev().to_string();
    let dir_ino = dir_info.ino().to_string();
    let record: Option<(String, i64, String, String, String, String, String)> = {
        use rusqlite::OptionalExtension;
        db.query_row(
            "SELECT sha256,bytes,directory_dev,directory_ino,file_dev,file_ino,phase
             FROM driver_receipt_retirement WHERE operation_id=?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?
    };
    let artifact = read_artifact(&directory, &name, DRIVER_LIMIT)?;
    if let Some(file) = &artifact {
        let observation = validate_driver(&file.bytes, id, &origin, &instance)?;
        let mut observed = if phase == "applied" {
            observation["Applied"][0].clone()
        } else {
            observation["Absent"].clone()
        };
        if phase == "applied" {
            observed
                .as_object_mut()
                .context("invalid applied observation")?
                .insert("operation_id".into(), json!(id));
        }
        ensure!(
            observed.is_object() && observed == serde_json::from_str::<Value>(&evidence)?,
            "observation is not redundant with committed settlement"
        );
    }
    if let Some((sha, bytes, ddev, dino, fdev, fino, retirement)) = &record {
        if retirement == "deleted" {
            ensure!(
                artifact.is_none(),
                "previously retired receipt unexpectedly present"
            );
            return Ok(json!({"ok":true,"operation_id":id,"phase":"deleted"}));
        }
        ensure!(
            ddev == &dir_dev
                && dino == &dir_ino
                && artifact.as_ref().is_none_or(|file| &file.sha256 == sha
                    && file.bytes.len() as i64 == *bytes
                    && &file.dev == fdev
                    && &file.ino == fino),
            "deletion target identity changed"
        );
    } else {
        let file = artifact
            .as_ref()
            .context("missing receipt without durable deletion intent")?;
        if apply {
            db.execute(
                "INSERT INTO driver_receipt_retirement
                (operation_id,sha256,bytes,directory_dev,directory_ino,file_dev,file_ino,phase)
                VALUES (?1,?2,?3,?4,?5,?6,?7,'deleting')",
                params![
                    id,
                    file.sha256,
                    file.bytes.len() as i64,
                    dir_dev,
                    dir_ino,
                    file.dev,
                    file.ino
                ],
            )?;
        }
    }
    if apply {
        failpoint("driver_delete_intent")?;
        if let Some(file) = artifact {
            let entry = fs::symlink_metadata(from_dir(&directory, &name))?;
            ensure!(
                entry.is_file()
                    && entry.dev().to_string() == file.dev
                    && entry.ino().to_string() == file.ino,
                "deletion target replaced"
            );
            fs::remove_file(from_dir(&directory, &name))?;
        }
        directory.sync_all()?;
        failpoint("driver_deleted")?;
        db.execute(
            "UPDATE driver_receipt_retirement SET phase='deleted' WHERE operation_id=?1",
            [id],
        )?;
    }
    Ok(
        json!({"ok":true,"operation_id":id,"applied":apply,"phase":if apply {"deleted"} else {"eligible"}}),
    )
}

pub fn verification_scratch(root: &Path) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::DirBuilderExt;
    let path = root.join(SCRATCH_DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    directory(&path)?;
    tempfile::Builder::new()
        .prefix("checkout-")
        .tempdir_in(path)
        .map_err(Into::into)
}

// Top-level counts only. Never follow an inode out of state and never
// traverse a potentially active checkout to estimate its disk consumption.
pub fn inventory(root: &Path) -> Result<Value> {
    Ok(
        json!({"verification_evidence":entries(&root.join(EVIDENCE_DIRECTORY),None)?,
        "driver_receipts":entries(&root.join(DRIVER_DIRECTORY),None)?,
        "verification_scratch":entries(&root.join(SCRATCH_DIRECTORY),None)?,
        "backup_staging_in_state_root":entries(root,Some(".orch-bundle-"))?}),
    )
}

pub fn entries(path: &Path, prefix: Option<&str>) -> Result<Value> {
    const LIMIT: usize = 4096;
    let dir = match directory(path) {
        Ok(dir) => dir,
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == ErrorKind::NotFound) =>
        {
            return Ok(Value::Null);
        }
        Err(err) => return Err(err),
    };
    let (mut files, mut dirs, mut bytes, mut other) = (0, 0, 0u64, 0);
    let mut truncated = false;
    for (i, entry) in fs::read_dir(from_dir(&dir, "."))?.enumerate() {
        if i == LIMIT {
            truncated = true;
            break;
        }
        let entry = entry?;
        if prefix.is_some_and(|prefix| !entry.file_name().to_string_lossy().starts_with(prefix)) {
            continue;
        }
        let entry = match fs::symlink_metadata(entry.path()) {
            Ok(info) => info,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if entry.is_file() {
            files += 1;
            bytes = bytes.saturating_add(entry.len());
        } else if entry.is_dir() {
            dirs += 1;
        } else {
            other += 1;
        }
    }
    Ok(
        json!({"regular_files":files,"directory_entries":dirs,"regular_file_bytes":bytes,
        "other_entries":other,"truncated":truncated,"recursive":false}),
    )
}

pub fn failpoint(point: &str) -> Result<()> {
    ensure!(
        !cfg!(debug_assertions)
            || std::env::var("CAOR_TEST_STORAGE_FAILURE").as_deref() != Ok(point),
        "injected storage interruption at {point}"
    );
    Ok(())
}
