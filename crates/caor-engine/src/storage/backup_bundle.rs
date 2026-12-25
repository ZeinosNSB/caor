use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::history::{History, HistoryId};
use crate::maintenance::{
    self as storage, DRIVER_DIRECTORY, DRIVER_LIMIT, EVIDENCE_DIRECTORY, EVIDENCE_LIMIT,
};

const DATABASE: &str = "engine.sqlite3";
const MANIFEST: &str = "manifest.json";
const COMPLETE: &str = "COMPLETE";
const MAX_MANIFEST: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;
const MAX_BUNDLE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DigestRecord {
    bytes: u64,
    sha256: String,
}

impl From<&storage::ArtifactFile> for DigestRecord {
    fn from(file: &storage::ArtifactFile) -> Self {
        Self {
            bytes: file.bytes.len() as u64,
            sha256: file.sha256.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Verification,
    Driver,
}

impl Kind {
    fn directory(self) -> &'static str {
        match self {
            Self::Verification => EVIDENCE_DIRECTORY,
            Self::Driver => DRIVER_DIRECTORY,
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Verification => EVIDENCE_LIMIT,
            Self::Driver => DRIVER_LIMIT,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    kind: Kind,
    operation: String,
    content: Option<DigestRecord>,
    // A missing driver observation can be a real unknown outcome. It can
    // never stand in for the manifest of committed verification evidence.
    classified_as: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u8,
    engine_version: String,
    schema: i64,
    history: HistoryId,
    mode: String,
    high_seq: i64,
    retained_after: i64,
    database: DigestRecord,
    entries: Vec<Entry>,
    external_inventory: Value,
}

fn exists_dir(path: &Path) -> Result<Option<File>> {
    match storage::directory(path) {
        Ok(directory) => Ok(Some(directory)),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn create_directory(path: &Path) -> Result<File> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => (),
        Err(err) => return Err(err.into()),
    }
    storage::directory(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

fn database_digest(path: &Path) -> Result<DigestRecord> {
    let input = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = input.metadata()?;
    ensure!(
        before.is_file()
            && before.nlink() == 1
            && before.uid() == storage::uid()
            && before.mode() & 0o077 == 0
            && before.len() <= MAX_BUNDLE_BYTES,
        "not a private bounded bundle database"
    );
    let mut hasher = Sha256::new();
    let bytes = std::io::copy(&mut (&input).take(MAX_BUNDLE_BYTES + 1), &mut hasher)?;
    let after = input.metadata()?;
    ensure!(
        bytes == before.len()
            && after.len() == before.len()
            && after.ctime() == before.ctime()
            && after.ctime_nsec() == before.ctime_nsec(),
        "bundle database changed while reading"
    );
    Ok(DigestRecord {
        bytes,
        sha256: format!("{:x}", hasher.finalize()),
    })
}

fn bundle_db(root: &Path) -> Result<Connection> {
    for name in [
        "engine.sqlite3-wal",
        "engine.sqlite3-shm",
        "engine.sqlite3-journal",
    ] {
        ensure!(
            matches!(fs::symlink_metadata(root.join(name)), Err(error) if error.kind()==ErrorKind::NotFound),
            "bundle contains a database sidecar"
        );
    }
    let db = Connection::open_with_flags(root.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version == i64::from(crate::engine::SCHEMA_VERSION),
        "unsupported bundle schema"
    );
    let integrity: String = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    ensure!(
        integrity == "ok" && !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "bundle failed SQLite integrity or foreign-key verification"
    );
    Ok(db)
}

fn inventory(db: &Connection) -> Result<Value> {
    // IDs and expected refs/OIDs/registration identities are from the
    // snapshot. Current external registrations are inventoried by M2 restore.
    Ok(db
        .query_row(
            "SELECT json_object(
      'scope','recorded_database_observations',
      'repositories',(SELECT count(*) FROM git_repo),
      'worktrees',(SELECT count(*) FROM managed_worktree),
      'refs_with_recorded_effects',(SELECT count(*) FROM git_operation WHERE kind='ref_apply'),
      'operations',(SELECT count(*) FROM git_operation),
      'repository_fences',(SELECT count(*) FROM git_repo_fence),
      'provider_runs',(SELECT count(*) FROM provider_run))",
            [],
            |r| r.get::<_, String>(0),
        )
        .and_then(|s| {
            serde_json::from_str(&s).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        })?)
}

struct Candidate<'a> {
    kind: Kind,
    id: &'a str,
    generation: &'a str,
    instance: &'a str,
    digest: Option<DigestRecord>,
    retired: bool,
    required: bool,
}

fn candidates(db: &Connection, mut visit: impl FnMut(Candidate<'_>) -> Result<()>) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT o.operation_id,o.generation,coalesce(o.claim_instance,''),o.kind,o.phase,
          e.artifact_bytes,e.artifact_sha256,
          EXISTS(SELECT 1 FROM driver_receipt_retirement r WHERE r.operation_id=o.operation_id)
         FROM git_operation o LEFT JOIN verification_evidence e USING(operation_id)
         WHERE o.claim_instance IS NOT NULL OR e.operation_id IS NOT NULL
         ORDER BY o.operation_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let generation: String = row.get(1)?;
        let instance: String = row.get(2)?;
        let kind: String = row.get(3)?;
        let phase: String = row.get(4)?;
        let digest = match (
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<String>>(6)?,
        ) {
            (Some(bytes), Some(sha256)) => Some(DigestRecord {
                bytes: bytes.try_into()?,
                sha256,
            }),
            _ => None,
        };
        if digest.is_some()
            || (matches!(kind.as_str(), "verify" | "combine")
                && matches!(phase.as_str(), "claimed" | "unresolved" | "abandoned"))
        {
            visit(Candidate {
                kind: Kind::Verification,
                id: &id,
                generation: &generation,
                instance: &instance,
                required: digest.is_some(),
                digest,
                retired: false,
            })?;
        }
        if !instance.is_empty() {
            visit(Candidate {
                kind: Kind::Driver,
                id: &id,
                generation: &generation,
                instance: &instance,
                digest: None,
                retired: row.get(7)?,
                required: matches!(phase.as_str(), "applied" | "absent"),
            })?;
        }
    }
    Ok(())
}

fn inspect(
    candidate: &Candidate<'_>,
    dir: Option<&File>,
) -> Result<(Option<storage::ArtifactFile>, String)> {
    let name = storage::operation_name(candidate.id)?;
    if candidate.retired {
        return Ok((None, "redundant_observation_retired".into()));
    }
    let artifact = if let Some(dir) = dir {
        storage::read_artifact(dir, &name, candidate.kind.limit())?
    } else {
        None
    };
    let Some(file) = artifact.as_ref() else {
        ensure!(
            !candidate.required,
            "registered evidence or settled driver receipt missing for {}",
            candidate.id
        );
        return Ok((None, "not_observed".into()));
    };
    let class = match candidate.kind {
        Kind::Driver => {
            storage::validate_driver(
                &file.bytes,
                candidate.id,
                candidate.generation,
                candidate.instance,
            )?;
            "driver_observation"
        }
        Kind::Verification => {
            let json: Value = serde_json::from_slice(&file.bytes)?;
            ensure!(
                json["operation"] == candidate.id,
                "verification evidence has wrong operation"
            );
            if let Some(expected) = &candidate.digest {
                ensure!(
                    *expected == DigestRecord::from(file),
                    "mismatched verification evidence for {}",
                    candidate.id
                );
                "registered_verification"
            } else {
                "unregistered_observation"
            }
        }
    };
    Ok((artifact, class.into()))
}

fn publish(stage: &Path, dest: &Path) -> Result<()> {
    let old = CString::new(stage.as_os_str().as_bytes())?;
    let new = CString::new(dest.as_os_str().as_bytes())?;
    // SAFETY: both paths are null-terminated and remain alive for the rename syscall.
    let result = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                old.as_ptr(),
                libc::AT_FDCWD,
                new.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renameatx_np(
                libc::AT_FDCWD,
                old.as_ptr(),
                libc::AT_FDCWD,
                new.as_ptr(),
                libc::RENAME_EXCL,
            )
        }
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error())
            .context("publish bundle without replacing destination");
    }
    Ok(())
}

// A deterministic subprocess fixture can stop backup after its SQLite
// snapshot. Release builds have no pause, and the stage remains private.
fn test_snapshot_barrier(stage: &Path) -> Result<()> {
    if !cfg!(debug_assertions)
        || std::env::var("CAOR_TEST_STORAGE_FAILURE").as_deref() != Ok("backup_snapshot_barrier")
    {
        return Ok(());
    }
    let ready = stage.join("SNAPSHOT_READY");
    let resume = stage.join("RESUME");
    write_private(&ready, b"")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !resume.try_exists()? {
        ensure!(
            std::time::Instant::now() < deadline,
            "test snapshot barrier expired"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::remove_file(ready)?;
    fs::remove_file(resume)?;
    Ok(())
}

pub fn create(root: &Path, dest: &Path) -> Result<Value> {
    let _lock = storage::lock(root)?;
    let source = storage::open_database(root, false)?;
    let source_history = History::load(&source)?.id;
    crate::recovery::check_anchor(root, &source_history)?;
    ensure!(
        !root.join("restore-journal.json").try_exists()?,
        "restore publication is unfinished"
    );
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent_fd = storage::directory(parent)?;
    let dest = storage::from_dir(
        &parent_fd,
        dest.file_name()
            .context("bundle destination must name a directory")?
            .to_str()
            .context("bundle name must be UTF-8")?,
    );
    ensure!(
        !dest
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".orch-bundle-")),
        "backup destination uses the reserved staging prefix"
    );
    ensure!(!dest.try_exists()?, "backup destination already exists");

    let stage = tempfile::Builder::new()
        .prefix(".orch-bundle-")
        .tempdir_in(storage::from_dir(&parent_fd, "."))?;
    let db_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(stage.path().join(DATABASE))?;
    let input_pages: i64 = source.pragma_query_value(None, "page_count", |r| r.get(0))?;
    let page_size: i64 = source.pragma_query_value(None, "page_size", |r| r.get(0))?;
    ensure!(
        input_pages.saturating_mul(page_size) <= MAX_BUNDLE_BYTES as i64,
        "source exceeds bundle budget"
    );
    source.execute(
        "VACUUM INTO ?1",
        [stage
            .path()
            .join(DATABASE)
            .to_str()
            .context("snapshot path")?],
    )?;
    db_file.sync_all()?;
    drop(source);
    storage::failpoint("backup_database_written")?;
    test_snapshot_barrier(stage.path())?;
    let digest = database_digest(&stage.path().join(DATABASE))?;
    let db = bundle_db(stage.path())?;
    let history = History::load(&db)?;
    ensure!(
        source_history == history.id,
        "snapshot history changed during backup"
    );
    let verification = exists_dir(&root.join(EVIDENCE_DIRECTORY))?;
    let driver = exists_dir(&root.join(DRIVER_DIRECTORY))?;
    let mut total = digest.bytes;
    let mut entries = Vec::new();
    candidates(&db, |candidate| {
        ensure!(entries.len() < MAX_ENTRIES, "bundle entry budget reached");
        let dir = match candidate.kind {
            Kind::Verification => verification.as_ref(),
            Kind::Driver => driver.as_ref(),
        };
        let (artifact, classified_as) = inspect(&candidate, dir)?;
        if let Some(file) = &artifact {
            total += file.bytes.len() as u64;
            ensure!(total <= MAX_BUNDLE_BYTES, "bundle byte budget reached");
            let output = create_directory(&stage.path().join(candidate.kind.directory()))?;
            write_private(
                &storage::from_dir(&output, &storage::operation_name(candidate.id)?),
                &file.bytes,
            )?;
        }
        entries.push(Entry {
            kind: candidate.kind,
            operation: candidate.id.to_owned(),
            content: artifact.as_ref().map(DigestRecord::from),
            classified_as,
        });
        Ok(())
    })?;
    let manifest = Manifest {
        format: 1,
        engine_version: env!("CARGO_PKG_VERSION").into(),
        schema: db.pragma_query_value(None, "user_version", |row| row.get(0))?,
        history: history.id,
        mode: history.mode,
        high_seq: history.high_seq,
        retained_after: history.retained_after,
        database: digest,
        entries,
        external_inventory: inventory(&db)?,
    };
    drop(db);
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    ensure!(
        manifest_bytes.len() <= MAX_MANIFEST
            && total + manifest_bytes.len() as u64 + 64 <= MAX_BUNDLE_BYTES,
        "bundle manifest exceeds storage budget"
    );
    write_private(&stage.path().join(MANIFEST), &manifest_bytes)?;
    for name in [DRIVER_DIRECTORY, EVIDENCE_DIRECTORY] {
        if let Some(dir) = exists_dir(&stage.path().join(name))? {
            dir.sync_all()?;
        }
    }
    storage::failpoint("backup_before_marker")?;
    write_private(
        &stage.path().join(COMPLETE),
        format!("{:x}", Sha256::digest(&manifest_bytes)).as_bytes(),
    )?;
    storage::directory(stage.path())?.sync_all()?;
    storage::failpoint("backup_before_publish")?;
    publish(stage.path(), &dest)?;
    parent_fd.sync_all()?;
    Ok(summary(&manifest))
}

fn summary(manifest: &Manifest) -> Value {
    json!({"ok":true,"format":manifest.format,"history":manifest.history,"schema_version":manifest.schema,
        "high_seq":manifest.high_seq,"retained_after":manifest.retained_after,"database_bytes":manifest.database.bytes,
        "evidence_files":manifest.entries.iter().filter(|entry|entry.content.is_some()).count(),
        "evidence_bytes":manifest.entries.iter().filter_map(|entry|entry.content.as_ref()).map(|file|file.bytes).sum::<u64>(),
        "unobserved":manifest.entries.iter().filter(|entry|entry.classified_as=="not_observed").count(),
        "external_inventory":manifest.external_inventory})
}

fn reject_stage(path: &Path) -> Result<()> {
    let actual = path.canonicalize()?;
    ensure!(
        !actual
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".orch-bundle-")),
        "backup staging directories are not recovery points"
    );
    Ok(())
}

fn verified(path: &Path) -> Result<(Manifest, String)> {
    let dir = storage::directory(path)?;
    let manifest_file =
        storage::read_artifact(&dir, MANIFEST, MAX_MANIFEST)?.context("missing backup manifest")?;
    let marker = storage::read_artifact(&dir, COMPLETE, 64)?.context("backup is incomplete")?;
    ensure!(
        marker.bytes == manifest_file.sha256.as_bytes(),
        "backup manifest digest mismatch"
    );
    let manifest: Manifest = serde_json::from_slice(&manifest_file.bytes)?;
    ensure!(
        manifest.format == 1
            && manifest.schema == i64::from(crate::engine::SCHEMA_VERSION)
            && manifest.entries.len() <= MAX_ENTRIES
            && !manifest.engine_version.is_empty(),
        "unsupported bundle manifest"
    );
    let root = storage::from_dir(&dir, ".");
    ensure!(
        database_digest(&root.join(DATABASE))? == manifest.database,
        "backup database digest mismatch"
    );
    let db = bundle_db(&root)?;
    let history = History::load(&db)?;
    ensure!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == manifest.schema
            && history.id == manifest.history
            && history.mode == manifest.mode
            && history.high_seq == manifest.high_seq
            && history.retained_after == manifest.retained_after
            && inventory(&db)? == manifest.external_inventory,
        "manifest does not match SQLite snapshot"
    );
    let verification = exists_dir(&root.join(EVIDENCE_DIRECTORY))?;
    let driver = exists_dir(&root.join(DRIVER_DIRECTORY))?;
    let mut entries = manifest.entries.iter();
    let mut total = manifest.database.bytes + manifest_file.bytes.len() as u64 + 64;
    candidates(&db, |candidate| {
        let entry = entries.next().context("missing artifact manifest entry")?;
        ensure!(
            entry.kind == candidate.kind && entry.operation == candidate.id,
            "artifact manifest identity mismatch"
        );
        let dir = match candidate.kind {
            Kind::Verification => verification.as_ref(),
            Kind::Driver => driver.as_ref(),
        };
        let (artifact, classification) = inspect(&candidate, dir)?;
        ensure!(
            entry.classified_as == classification
                && entry.content == artifact.as_ref().map(DigestRecord::from),
            "artifact manifest content mismatch"
        );
        total += artifact.map_or(0, |file| file.bytes.len() as u64);
        ensure!(total <= MAX_BUNDLE_BYTES, "bundle byte budget exceeded");
        Ok(())
    })?;
    ensure!(
        entries.next().is_none(),
        "unexpected artifact manifest entry"
    );
    Ok((manifest, manifest_file.sha256))
}

pub fn verify(path: &Path) -> Result<Value> {
    reject_stage(path)?;
    let (manifest, _) = verified(path)?;
    Ok(summary(&manifest))
}

pub fn restore(bundle: &Path, root: &Path) -> Result<Value> {
    // Caller (`service::restore_bundle` via `recovery_control`) already holds `storage::lock(root)`.
    reject_stage(bundle)?;
    let dir = storage::directory(bundle)?;
    let (manifest, digest) = verified(&storage::from_dir(&dir, "."))?;
    let source_db = storage::from_dir(&dir, DATABASE);
    let mut copy = tempfile::NamedTempFile::new_in(root)?;
    let input = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source_db)?;
    ensure!(input.metadata()?.is_file(), "invalid snapshot file");
    std::io::copy(&mut input.take(manifest.database.bytes + 1), &mut copy)?;
    copy.as_file().sync_all()?;
    ensure!(
        database_digest(copy.path())? == manifest.database,
        "backup changed before restore"
    );
    let mut target_dirs: std::collections::BTreeMap<&'static str, (File, bool)> =
        std::collections::BTreeMap::new();
    for entry in manifest.entries {
        let Some(expected) = entry.content else {
            continue;
        };
        let name = storage::operation_name(&entry.operation)?;
        let dir_name = entry.kind.directory();
        let source = storage::directory(&storage::from_dir(&dir, dir_name))?;
        let file = storage::read_artifact(&source, &name, entry.kind.limit())?
            .context("backup artifact disappeared")?;
        ensure!(
            expected == DigestRecord::from(&file),
            "backup artifact changed before restore"
        );
        let (into, dirty) = match target_dirs.entry(dir_name) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((create_directory(&root.join(dir_name))?, false))
            }
        };
        if let Some(existing) = storage::read_artifact(into, &name, entry.kind.limit())? {
            ensure!(
                expected == DigestRecord::from(&existing),
                "restore artifact collision"
            );
        } else {
            let mut incoming = tempfile::NamedTempFile::new_in(storage::from_dir(into, "."))?;
            incoming.write_all(&file.bytes)?;
            incoming.as_file().sync_all()?;
            incoming.persist_noclobber(storage::from_dir(into, &name))?;
            *dirty = true;
        }
    }
    for (into, dirty) in target_dirs.into_values() {
        if dirty {
            into.sync_all()?;
        }
    }
    File::open(root)?.sync_all()?;
    storage::failpoint("restore_bundle_artifacts_ready")?;
    crate::recovery::install_from(root, copy.path(), Some(&digest))
}
