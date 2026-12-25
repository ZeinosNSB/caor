//! Opt-in Tier 2 (`inferred`) session log miner for identity-verified agent logs.
//!
//! Strictly operates on a caller-supplied, already-verified regular session log file.
//! Never follows symlinks, never opens special files, never scans user home
//! directories, never reads credentials, and never substitutes for Tier 3
//! verification evidence.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::BufReader;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Result, ensure};
use caor_engine::activity::MAX_ACTIVITY_PER_ATTEMPT;
use caor_protocol::MAX_FRAME;
use caor_protocol::observability::{ActivityOp, ActivitySource, ActivityStatus, ActivityTier};
use memchr::memmem;
use serde_json::Value;

const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PENDING_CALLS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinedTouch {
    pub op: ActivityOp,
    pub file_path: String,
    pub tool_name: String,
}

/// Parses a single verified regular JSONL session log using `O_NOFOLLOW`,
/// bounded file/line sizes, SIMD byte prefiltering (`memchr::memmem`), and
/// call/result pairing (`!is_error` only).
pub fn mine_jsonl_file(path: &Path) -> Result<Vec<MinedTouch>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "session log must be a regular file");
    ensure!(
        meta.len() <= MAX_LOG_BYTES,
        "session log exceeds {} byte limit",
        MAX_LOG_BYTES
    );

    let mut reader = BufReader::new(file);
    let mut pending: HashMap<String, MinedTouch> = HashMap::new();
    let mut confirmed: Vec<MinedTouch> = Vec::new();
    let cap = MAX_ACTIVITY_PER_ATTEMPT as usize;

    while confirmed.len() < cap {
        let bytes = match caor_protocol::read_line(&mut reader, MAX_FRAME) {
            Ok(b) if b.is_empty() => break,
            Ok(b) => b,
            Err(_) => break,
        };
        let has_interesting = memmem::find(&bytes, b"tool_use").is_some()
            || memmem::find(&bytes, b"tool_result").is_some()
            || memmem::find(&bytes, b"FileChange").is_some();
        if !has_interesting {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };

        if let Some(blocks) = val.pointer("/message/content").and_then(Value::as_array) {
            for b in blocks {
                if confirmed.len() >= cap {
                    break;
                }
                match b["type"].as_str() {
                    Some("tool_use") if pending.len() < MAX_PENDING_CALLS => {
                        let Some(id) = b["id"].as_str() else {
                            continue;
                        };
                        let Some(name) = b["name"].as_str() else {
                            continue;
                        };
                        let Some(op) = map_tool_op(name) else {
                            continue;
                        };
                        let Some(fp) = b["input"]["file_path"]
                            .as_str()
                            .or_else(|| b["input"]["path"].as_str())
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        pending.insert(
                            id.to_owned(),
                            MinedTouch {
                                op,
                                file_path: fp.to_owned(),
                                tool_name: name.to_owned(),
                            },
                        );
                    }
                    Some("tool_result") => {
                        let Some(id) = b["tool_use_id"].as_str() else {
                            continue;
                        };
                        let is_err = b["is_error"].as_bool().unwrap_or(false);
                        if let Some(touch) = pending.remove(id)
                            && !is_err
                        {
                            confirmed.push(touch);
                        }
                    }
                    _ => {}
                }
            }
        }

        if val.pointer("/item/type").and_then(Value::as_str) == Some("FileChange")
            && val.pointer("/item/status").and_then(Value::as_str) == Some("completed")
            && let Some(changes) = val.pointer("/item/changes").and_then(Value::as_array)
        {
            for ch in changes {
                if confirmed.len() >= cap {
                    break;
                }
                let Some(fp) = ch["path"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let op = match ch["kind"].as_str() {
                    Some("add") => ActivityOp::Create,
                    Some("update") => ActivityOp::Modify,
                    Some("delete") => ActivityOp::Delete,
                    _ => continue,
                };
                confirmed.push(MinedTouch {
                    op,
                    file_path: fp.to_owned(),
                    tool_name: "FileChange".to_owned(),
                });
            }
        }
    }

    Ok(confirmed)
}

/// Records mined Tier 2 (`inferred`) touches into SQLite in a single transaction,
/// stopping immediately if the per-attempt cap is reached.
pub fn ingest_mined_touches(
    engine: &caor_engine::engine::Engine,
    attempt_id: i64,
    session_id: &str,
    touches: &[MinedTouch],
) -> Result<usize> {
    let mut db = engine.connect()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut inserted = 0;
    for t in touches {
        let recorded = caor_engine::activity::record(
            &tx,
            &caor_engine::activity::RecordActivityInput {
                attempt_id,
                provider_run_id: None,
                session_id: Some(session_id),
                source: ActivitySource::SessionLog,
                tier: ActivityTier::Inferred,
                op: t.op,
                file_path: &t.file_path,
                tool_name: Some(&t.tool_name),
                tool_status: ActivityStatus::Ok,
                ts_ms: None,
            },
        )?;
        if recorded.is_some() {
            inserted += 1;
        } else {
            break;
        }
    }
    tx.commit()?;
    Ok(inserted)
}

fn map_tool_op(name: &str) -> Option<ActivityOp> {
    match name {
        "Read" | "view_file" | "read_file" => Some(ActivityOp::Read),
        "Write" | "write_to_file" => Some(ActivityOp::Create),
        "Edit" | "MultiEdit" | "NotebookEdit" | "replace_file_content" => Some(ActivityOp::Modify),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn mines_confirmed_tool_calls_and_skips_errors() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"u1","name":"Edit","input":{{"file_path":"src/lib.rs"}}}},{{"type":"tool_use","id":"u2","name":"Write","input":{{"file_path":"src/fail.rs"}}}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"u1","is_error":false}},{{"type":"tool_result","tool_use_id":"u2","is_error":true}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"item_completed","item":{{"type":"FileChange","status":"completed","changes":[{{"kind":"add","path":"src/new.rs"}}]}}}}"#
        )
        .unwrap();

        let touches = mine_jsonl_file(f.path()).unwrap();
        assert_eq!(touches.len(), 2);
        assert_eq!(touches[0].file_path, "src/lib.rs");
        assert_eq!(touches[0].op, ActivityOp::Modify);
        assert_eq!(touches[1].file_path, "src/new.rs");
        assert_eq!(touches[1].op, ActivityOp::Create);
    }

    #[test]
    fn rejects_symlink_session_logs() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.jsonl");
        std::fs::write(&target, "").unwrap();
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(mine_jsonl_file(&link).is_err());
    }
}
