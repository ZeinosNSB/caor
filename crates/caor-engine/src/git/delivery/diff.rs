use super::*;
use serde::Serialize;

fn utf8_page_end(bytes: &[u8], offset: usize, page: usize) -> usize {
    let raw_end = (offset + page).min(bytes.len());
    if raw_end >= bytes.len() || (bytes[raw_end] & 0xC0) != 0x80 {
        return raw_end;
    }
    let mut end = raw_end;
    let mut backed = 0;
    while end > offset && backed < 3 && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
        backed += 1;
    }
    let seq_len = match bytes[end] {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return raw_end,
    };
    if end > offset
        && raw_end - end < seq_len
        && end + seq_len <= bytes.len()
        && std::str::from_utf8(&bytes[end..end + seq_len]).is_ok()
    {
        end
    } else {
        raw_end
    }
}

const DIFF_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const DIFF_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiffCacheKey {
    common_dir: PathBuf,
    base_oid: String,
    candidate_oid: String,
    paths: Vec<String>,
}

#[derive(Default)]
struct DiffCache {
    entries: std::collections::VecDeque<(DiffCacheKey, std::sync::Arc<[u8]>, bool)>,
    total_bytes: usize,
}

impl DiffCache {
    fn get(&mut self, key: &DiffCacheKey) -> Option<(std::sync::Arc<[u8]>, bool)> {
        let idx = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(idx)?;
        let result = (std::sync::Arc::clone(&entry.1), entry.2);
        self.entries.push_back(entry);
        Some(result)
    }

    fn insert(&mut self, key: DiffCacheKey, bytes: std::sync::Arc<[u8]>, truncated: bool) {
        let size = bytes.len();
        if size > DIFF_CACHE_MAX_BYTES {
            return;
        }
        if let Some(idx) = self.entries.iter().position(|(k, _, _)| k == &key)
            && let Some((_, old, _)) = self.entries.remove(idx)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        while self.entries.len() >= DIFF_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(size) > DIFF_CACHE_MAX_BYTES
        {
            let Some((_, old, _)) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.entries.push_back((key, bytes, truncated));
    }
}

fn diff_cache() -> &'static std::sync::Mutex<DiffCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<DiffCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(DiffCache::default()))
}

pub fn inspect_candidate(
    db: &Connection,
    candidate: &crate::verification::ReviewCandidate,
    reviewer: i64,
    grant: i64,
    path: Option<&str>,
    cursor: Option<&str>,
) -> Result<Value> {
    use sha2::{Digest, Sha256};
    const PAGE: usize = 4096;
    const LIMIT: usize = 256 * 1024;
    let crate::worker_roles::RoleScope::Worktree { paths } = &candidate.scope else {
        return reject("INVALID_SCOPE", "review requires a Writer scope");
    };
    if let Some(path) = path {
        require(
            path.len() <= 2048
                && !path.contains([',', '\0', '\\'])
                && !path.is_empty()
                && normalize_scope(path)? == path
                && path_in_scope(path, &paths.join(","))
                && !path.split('/').any(|s| s.eq_ignore_ascii_case(".git")),
            "INVALID_SCOPE",
            "review path must be inside the assigned scope",
        )?;
    }
    let key = serde_json::to_vec(&(candidate, reviewer, grant, path))?;
    let token = |offset: usize| {
        format!(
            "{offset}-{:x}",
            Sha256::new()
                .chain_update(&key)
                .chain_update(offset.to_be_bytes())
                .finalize()
        )
    };
    let offset = if let Some(cursor) = cursor {
        let offset = cursor
            .split_once('-')
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .unwrap_or(0);
        require(
            offset > 0 && offset < LIMIT && token(offset) == cursor,
            "INVALID_CURSOR",
            "cursor does not match this review",
        )?;
        offset
    } else {
        0
    };
    let repo = crate::automation::checked_repository(
        db,
        &candidate.generation,
        candidate.policy_revision,
    )?;
    let cache_paths: Vec<String> = if let Some(path) = path {
        vec![path.to_owned()]
    } else {
        paths.clone()
    };
    let cache_key = DiffCacheKey {
        common_dir: repo.git_common_dir.clone(),
        base_oid: candidate.base_oid.clone(),
        candidate_oid: candidate.candidate_oid.clone(),
        paths: cache_paths,
    };
    let (bytes, truncated) = if let Some(hit) = diff_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cache_key)
    {
        repo.validate()?;
        hit
    } else {
        let mut args = vec![
            "--no-pager",
            "--literal-pathspecs",
            "--bare",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=all",
            "--no-relative",
            "--diff-algorithm=myers",
            &candidate.base_oid,
            &candidate.candidate_oid,
            "--",
        ];
        if let Some(path) = path {
            args.push(path)
        } else {
            args.extend(paths.iter().map(String::as_str))
        }
        let mut raw = crate::verification::git_diff_bytes(&repo.git_common_dir, &args, LIMIT)?;
        repo.validate()?;
        let truncated = raw.len() > LIMIT;
        raw.truncate(LIMIT);
        let shared: std::sync::Arc<[u8]> = raw.into();
        diff_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cache_key, std::sync::Arc::clone(&shared), truncated);
        (shared, truncated)
    };
    let end = utf8_page_end(&bytes, offset, PAGE);
    require(offset <= end, "INVALID_CURSOR", "review page unavailable")?;
    let next = (end < bytes.len()).then(|| token(end));
    Ok(
        json!({"candidate":candidate,"verification_outcome":"passed","diff":String::from_utf8_lossy(&bytes[offset..end]),"next_cursor":next,"truncated":truncated}),
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileDiffStat {
    pub path: String,
    pub added: u64,
    pub deleted: u64,
    pub status: String,
}

/// Computes per-file verified diff statistics between `base_oid` and
/// `candidate_oid` using sanitized `/usr/bin/git --bare`.
pub fn git_diff_numstat(
    common_dir: &Path,
    base_oid: &str,
    candidate_oid: &str,
) -> Result<Vec<FileDiffStat>> {
    const LIMIT: usize = 256 * 1024;
    let numstat_args = [
        "--no-pager",
        "-c",
        "core.quotePath=false",
        "--literal-pathspecs",
        "--bare",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
        "--numstat",
        base_oid,
        candidate_oid,
    ];
    let status_args = [
        "--no-pager",
        "-c",
        "core.quotePath=false",
        "--literal-pathspecs",
        "--bare",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
        "--name-status",
        base_oid,
        candidate_oid,
    ];
    let raw_numstat = crate::verification::git_diff_bytes(common_dir, &numstat_args, LIMIT)?;
    let raw_status = crate::verification::git_diff_bytes(common_dir, &status_args, LIMIT)?;
    let mut statuses = std::collections::BTreeMap::<String, String>::new();
    for line in String::from_utf8_lossy(&raw_status).lines() {
        if let Some((code, path)) = line.split_once('\t') {
            statuses.insert(path.to_owned(), code.to_owned());
        }
    }
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&raw_numstat).lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let added = a.parse::<u64>().unwrap_or(0);
        let deleted = d.parse::<u64>().unwrap_or(0);
        let status = statuses
            .get(path)
            .cloned()
            .unwrap_or_else(|| "M".to_owned());
        out.push(FileDiffStat {
            path: path.to_owned(),
            added,
            deleted,
            status,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct LineRemap {
    pub line_start: i64,
    pub line_end: i64,
    pub drifted: bool,
}

/// Parses `git diff -U0` hunk headers between `from_oid` and `to_oid` for a
/// single file to remap a finding's `[line_start, line_end]` range and detect
/// whether a hunk directly modified the commented lines.
pub fn remap_line_range(
    common_dir: &Path,
    from_oid: &str,
    to_oid: &str,
    file_path: &str,
    line_start: i64,
    line_end: i64,
) -> Result<LineRemap> {
    if from_oid == to_oid {
        return Ok(LineRemap {
            line_start,
            line_end,
            drifted: false,
        });
    }
    const LIMIT: usize = 256 * 1024;
    let args = [
        "--no-pager",
        "--literal-pathspecs",
        "--bare",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--ignore-submodules=all",
        "-U0",
        from_oid,
        to_oid,
        "--",
        file_path,
    ];
    let raw = crate::verification::git_diff_bytes(common_dir, &args, LIMIT)?;
    Ok(apply_u0_hunks(
        &String::from_utf8_lossy(&raw),
        line_start,
        line_end,
    ))
}

pub(crate) fn apply_u0_hunks(diff_text: &str, line_start: i64, line_end: i64) -> LineRemap {
    let mut start_delta: i64 = 0;
    let mut end_delta: i64 = 0;
    let mut drifted = false;
    for line in diff_text.lines() {
        let Some(rest) = line.strip_prefix("@@ -") else {
            continue;
        };
        let Some((hunk, _)) = rest.split_once(" @@") else {
            continue;
        };
        let Some((old_part, new_part)) = hunk.split_once(" +") else {
            continue;
        };
        let (old_start, old_count) = parse_hunk_span(old_part);
        let (_, new_count) = parse_hunk_span(new_part);
        let old_end = if old_count == 0 {
            old_start
        } else {
            old_start + old_count - 1
        };
        if old_count == 0 {
            // Pure insertion after old_start.
            if old_start < line_start {
                start_delta += new_count;
                end_delta += new_count;
            } else if old_start < line_end {
                drifted = true;
                end_delta += new_count;
            }
        } else if old_end < line_start {
            let shift = new_count - old_count;
            start_delta += shift;
            end_delta += shift;
        } else if old_start <= line_end {
            drifted = true;
            end_delta += new_count - old_count;
        }
    }
    let mapped_start = (line_start + start_delta).max(1);
    let mapped_end = (line_end + end_delta).max(mapped_start);
    LineRemap {
        line_start: mapped_start,
        line_end: mapped_end,
        drifted,
    }
}

fn parse_hunk_span(part: &str) -> (i64, i64) {
    if let Some((s, c)) = part.split_once(',') {
        (
            s.parse::<i64>().unwrap_or(0).max(0),
            c.parse::<i64>().unwrap_or(1).max(0),
        )
    } else {
        (part.parse::<i64>().unwrap_or(0).max(0), 1)
    }
}

#[cfg(test)]
mod diff_cache_tests {
    use super::*;

    fn key(id: &str) -> DiffCacheKey {
        DiffCacheKey {
            common_dir: PathBuf::from("/tmp/repo/.git"),
            base_oid: "base".into(),
            candidate_oid: id.into(),
            paths: vec!["src/lib.rs".into()],
        }
    }

    #[test]
    fn diff_cache_hits_promotes_mru_overwrites_and_evicts() {
        let mut cache = DiffCache::default();
        let k1 = key("1");
        let k2 = key("2");
        cache.insert(k1.clone(), vec![1u8; 4].into(), false);
        cache.insert(k2.clone(), vec![2u8; 4].into(), true);
        assert_eq!(cache.total_bytes, 8);
        assert!(!cache.get(&k1).unwrap().1);
        assert_eq!(cache.entries.back().unwrap().0, k1);

        // Overwrite k1 updates total_bytes without leaking old byte count.
        cache.insert(k1.clone(), vec![3u8; 2].into(), true);
        assert_eq!(cache.total_bytes, 6);
        assert_eq!(cache.entries.len(), 2);

        // Skip entries larger than DIFF_CACHE_MAX_BYTES.
        cache.insert(
            key("huge"),
            vec![0u8; DIFF_CACHE_MAX_BYTES + 1].into(),
            false,
        );
        assert_eq!(cache.entries.len(), 2);

        // Evict oldest when hitting DIFF_CACHE_MAX_ENTRIES.
        for i in 0..DIFF_CACHE_MAX_ENTRIES {
            cache.insert(key(&format!("e{i}")), vec![0u8; 1].into(), false);
        }
        assert_eq!(cache.entries.len(), DIFF_CACHE_MAX_ENTRIES);
        assert!(cache.get(&k2).is_none());
    }
}

#[cfg(test)]
mod utf8_tests {
    use super::utf8_page_end;

    #[test]
    fn utf8_page_end_preserves_multibyte_chars_and_progresses_on_invalid_bytes() {
        // 2-byte 'é' (C3 A9) straddling offset 4096.
        let mut data = vec![b'a'; 4095];
        data.extend_from_slice("é".as_bytes());
        data.extend_from_slice(b"tail");
        assert_eq!(utf8_page_end(&data, 0, 4096), 4095);

        // 3-byte 'ệ' (E1 BB 87) straddling offset 4096.
        let mut data = vec![b'a'; 4094];
        data.extend_from_slice("ệ".as_bytes());
        data.extend_from_slice(b"tail");
        assert_eq!(utf8_page_end(&data, 0, 4096), 4094);

        // 4-byte '😀' (F0 9F 98 80) straddling offset 4096.
        let mut data = vec![b'a'; 4093];
        data.extend_from_slice("😀".as_bytes());
        data.extend_from_slice(b"tail");
        assert_eq!(utf8_page_end(&data, 0, 4096), 4093);

        // Consecutive raw continuation bytes must not stall pagination.
        let raw = vec![0x80u8; 4100];
        assert_eq!(utf8_page_end(&raw, 0, 4096), 4096);
        assert_eq!(utf8_page_end(&raw, 4096, 4096), 4100);
    }
}

#[cfg(test)]
mod combine_gate_tests {
    use super::{CombinePlan, combine_profile_from_snapshot, settle_combined};
    use crate::engine::Engine;
    use serde_json::json;

    #[test]
    fn combine_profile_enforces_snapshot_and_rejects_malformed_or_weaker_argv() {
        let snap = r#"{"test_argv":["/bin/sh","-c","true"],"timeout_ms":7000}"#;

        // test_argv: None inherits exact snapshot argv + timeout.
        let inherited = combine_profile_from_snapshot(Some(snap), None).unwrap();
        let val = serde_json::to_value(inherited).unwrap();
        assert_eq!(val["argv"], json!(["/bin/sh", "-c", "true"]));
        assert_eq!(val["timeout_ms"], json!(7000));

        // Exact matching argv succeeds.
        assert!(
            combine_profile_from_snapshot(
                Some(snap),
                Some(vec!["/bin/sh".into(), "-c".into(), "true".into()]),
            )
            .is_ok()
        );

        // Weaker/different argv is rejected.
        let err =
            combine_profile_from_snapshot(Some(snap), Some(vec!["/bin/true".into()])).unwrap_err();
        assert!(err.to_string().contains("active Run verifier command"));

        // Non-string element in snapshot test_argv fails closed instead of silently dropping.
        let bad_elem = r#"{"test_argv":["/bin/true",123],"timeout_ms":5000}"#;
        let err = combine_profile_from_snapshot(Some(bad_elem), None).unwrap_err();
        assert!(err.to_string().contains("must contain only strings"));

        // Missing test_argv in non-null snapshot fails closed.
        let missing = r#"{"timeout_ms":5000}"#;
        let err = combine_profile_from_snapshot(Some(missing), None).unwrap_err();
        assert!(err.to_string().contains("missing test_argv"));

        // null or absent snapshot preserves legacy behavior.
        assert!(combine_profile_from_snapshot(Some("null"), None).is_ok());
        assert!(combine_profile_from_snapshot(None, None).is_ok());
    }

    #[test]
    fn settle_combined_records_failure_reason_and_rejects_scope_only_for_automatic_runs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::initialize(dir.path()).unwrap();
        let db = engine.connect().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let base = "0".repeat(39) + "1";
        let orig = "0".repeat(39) + "2";

        db.execute_batch(&format!(
            "INSERT INTO git_repo(id,canonical_root,git_common_dir) VALUES (1,'{r}','{r}/.git');
             INSERT INTO objective VALUES (1,'Synthetic','Evidence');
             INSERT INTO automation_policy(generation,revision,repo_id,policy,repo_identity)
               VALUES ((SELECT generation FROM history WHERE mode='active'),1,1,'{{}}','{{}}');
             INSERT INTO automation_run(id,generation,objective_id,policy_revision,base_oid,
                 profile_snapshots,verifier_snapshot,runtime_snapshot,provider_requests_used)
               VALUES (1,(SELECT generation FROM history WHERE mode='active'),1,1,'{base}',
                 '{{}}','{{\"test_argv\":[\"/bin/true\"],\"timeout_ms\":5000}}','{{}}',0);
             INSERT INTO task(id,objective_id,revision,brief,criterion,state)
               VALUES (1,1,1,'Task','Criterion','reported');
             INSERT INTO automation_task_revision(task_id,task_rev,run_id,brief,criterion,worker_role,scope,worker_profile)
               VALUES (1,1,1,'Task','Criterion','{{}}','{{\"kind\":\"worktree\",\"paths\":[\"code\"]}}','{{}}');
             INSERT INTO attempt(id,task_id,task_rev,state,scope_kind)
               VALUES (1,1,1,'reported','worktree');
             INSERT INTO report(id,attempt_id,kind,summary)
               VALUES (1,1,'final','done');
             INSERT INTO git_worktree(id,repo_id,attempt_id,worktree_path,branch,base_oid,work_scope,state)
               VALUES (1,1,1,'/tmp/wt-test','b','{base}','code','active');
             INSERT INTO git_delivery(id,worktree_id,attempt_id,report_id,base_oid,candidate_oid,
                 target_ref,expected_old_oid,evidence_digest,effect_state,requires_combined_candidate)
               VALUES (1,1,1,1,'{base}','{orig}','refs/heads/main','{base}','sha','previewed',1);",
            r = repo.display()
        ))
        .unwrap();

        let plan = CombinePlan {
            delivery: 1,
            worktree: 1,
            report: 1,
            original: orig,
            target: "refs/heads/main".into(),
            expected: base,
            profile: crate::verification::Profile::new(Some(vec!["/bin/true".into()]), Some(5000))
                .unwrap(),
        };

        // Failed combined verification keeps delivery blocked and records error_reason.
        settle_combined(
            &db,
            dir.path(),
            "op-fail",
            &plan,
            &json!({"sealed": false, "verification_outcome": "failed"}),
        )
        .unwrap();
        let (state, req_combine, err_reason): (String, i64, Option<String>) = db
            .query_row(
                "SELECT effect_state, requires_combined_candidate, error_reason FROM git_delivery WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "previewed");
        assert_eq!(req_combine, 1);
        assert_eq!(err_reason.as_deref(), Some("combined_verification_failed"));

        // Inconclusive combined verification records inconclusive reason.
        settle_combined(
            &db,
            dir.path(),
            "op-inc",
            &plan,
            &json!({"sealed": false, "verification_outcome": "inconclusive"}),
        )
        .unwrap();
        let err_reason: Option<String> = db
            .query_row(
                "SELECT error_reason FROM git_delivery WHERE id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            err_reason.as_deref(),
            Some("combined_verification_inconclusive")
        );

        // scope_only must be rejected for an automatic Run with verifier_snapshot.
        let err = settle_combined(
            &db,
            dir.path(),
            "op-scope",
            &plan,
            &json!({"sealed": true, "verification_outcome": "scope_only"}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("passing full verification"),
            "unexpected error: {err:#}"
        );
    }
}
