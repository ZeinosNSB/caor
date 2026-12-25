use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::history::HistoryId;
use crate::protocol::{Command, MAX_COMMAND, OperatorRequest, Request, ReviewCursor, failure};

const ENDPOINT: &str = "operator-bridge-endpoint.json";
const DRAFT_PREFIX: &str = "operator-bridge-draft-";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub socket: PathBuf,
    pub history: HistoryId,
    pub engine_instance: String,
    pub publisher_epoch: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    publisher_epoch: String,
    expires_at_ms: u64,
    request: Request,
}

pub(crate) fn publish(home: &Path, binding: &Binding) -> Result<()> {
    let file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer(file.as_file(), binding)?;
    file.as_file().sync_all()?;
    file.persist(home.join(ENDPOINT))?;
    File::open(home)?.sync_all()?;
    Ok(())
}

fn owned_directory(path: &Path) -> Result<File> {
    ensure!(path.is_absolute(), "App home must have an absolute path");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.uid() == caor_runtime::sys::effective_uid() && metadata.mode() & 0o022 == 0,
        "expected an owned local App directory not writable by group/other"
    );
    Ok(file)
}

fn private_socket_directory(path: &Path) -> Result<File> {
    ensure!(
        path.is_absolute(),
        "socket directory must have an absolute path"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.uid() == caor_runtime::sys::effective_uid() && metadata.mode() & 0o777 == 0o700,
        "expected a private 0700 socket directory"
    );
    Ok(file)
}

fn private_bytes(path: &Path, max: usize) -> Result<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = file.metadata()?;
    ensure!(
        before.is_file()
            && before.uid() == caor_runtime::sys::effective_uid()
            && before.mode() & 0o022 == 0
            && before.nlink() == 1
            && before.len() <= max as u64,
        "expected an owned bounded regular file"
    );
    let mut bytes = Vec::new();
    (&mut file).take(max as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let fingerprint = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
            m.nlink(),
        )
    };
    ensure!(
        fingerprint(&before) == fingerprint(&after) && bytes.len() as u64 == after.len(),
        "file changed during read"
    );
    Ok(bytes)
}

fn verify_socket(socket: &Path) -> Result<()> {
    ensure!(
        socket.is_absolute() && socket.file_name().is_some_and(|name| name == "tool.sock"),
        "unexpected endpoint name"
    );
    let operator = socket.parent().context("missing socket directory")?;
    let channels = operator.parent().context("missing channel root")?;
    ensure!(
        operator.file_name().is_some_and(|name| name == "operator")
            && channels
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("channels-")),
        "unexpected Operator socket layout"
    );
    private_socket_directory(channels)?;
    private_socket_directory(operator)?;
    let meta = fs::symlink_metadata(socket)?;
    ensure!(
        meta.file_type().is_socket()
            && meta.uid() == caor_runtime::sys::effective_uid()
            && meta.mode() & 0o777 == 0o600,
        "expected a private Operator socket"
    );
    Ok(())
}

fn read_call(binding: &Binding, id: &str, command: Command) -> Result<Value> {
    crate::service::call(
        &binding.socket,
        &serde_json::to_vec(&Request {
            v: 1,
            request_id: id.into(),
            history: Some(binding.history.clone()),
            command,
        })?,
    )
}

fn check_engine(binding: &Binding, id: &str) -> Result<()> {
    verify_socket(&binding.socket)?;
    let described = read_call(binding, id, Command::Describe)?;
    ensure!(
        described["ok"] == true
            && described["request_id"] == id
            && described["result"]["principal"] == "operator"
            && described["result"]["engine_instance"] == binding.engine_instance
            && described["result"]["history"] == json!(binding.history)
            && described["result"]["capabilities"]
                .as_array()
                .is_some_and(|c| c.contains(&json!("operator_ipc_limits_v1"))),
        "endpoint binding differs from the running Operator engine"
    );
    Ok(())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn submit(home: &Path, binding: &Binding, id: &str) -> Result<Value> {
    let path = home.join(format!("{DRAFT_PREFIX}{id}"));
    let draft = private_bytes(&path, MAX_COMMAND)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Draft>(&bytes).ok());
    let Some(draft) = draft else {
        return Ok(failure(
            Some(id),
            "INVALID_DRAFT",
            "draft is missing, unstable or invalid",
        ));
    };
    ensure!(
        draft.request.request_id == id && draft.request.v == 1,
        "draft and command identity do not match"
    );
    let now = crate::service::now_ms()?;
    let expiry = u128::from(draft.expires_at_ms);
    if expiry <= now || expiry > now + 4000 || draft.publisher_epoch != binding.publisher_epoch {
        let _ = fs::remove_file(&path);
        return Ok(failure(
            Some(id),
            "STALE_PUBLISHER",
            "draft was not submitted",
        ));
    }
    if draft.request.history.as_ref() != Some(&binding.history) {
        let _ = fs::remove_file(&path);
        return Ok(failure(
            Some(id),
            "HISTORY_MISMATCH",
            "draft does not identify the bound engine history",
        ));
    }
    let packet = OperatorRequest::accepted(draft.request);
    let bytes = serde_json::to_vec(&packet)?;
    ensure!(bytes.len() < MAX_COMMAND, "Operator frame too large");
    crate::git_operations::failpoint("bridge_before_dispatch")?;
    let response = crate::service::call(&binding.socket, &bytes)?;
    crate::git_operations::failpoint("bridge_after_dispatch")?;
    ensure!(
        response["request_id"] == id,
        "reply has no matching request ID"
    );
    // Keep ambiguous drafts for inspection. Status lookup never depends on draft bytes.
    if response["ok"] == true || response["error"]["code"] != "OUTCOME_UNKNOWN" {
        let _ = fs::remove_file(&path);
    }
    Ok(response)
}

fn status(home: &Path, binding: &Binding, id: &str, original: HistoryId) -> Result<Value> {
    if original.state_id != binding.history.state_id
        || original.lineage_id != binding.history.lineage_id
    {
        return Ok(failure(
            Some(id),
            "STATE_MISMATCH",
            "pending request belongs to a different state root",
        ));
    }
    let lookup = read_call(
        binding,
        id,
        Command::ReceiptGet {
            request_id: id.into(),
            generation: Some(original.generation.clone()),
        },
    )?;
    ensure!(
        lookup["request_id"] == id,
        "receipt response does not match request"
    );
    let mut view = json!({"v":1,"ok":true,"request_id":id,"history":binding.history,
        "historical":original.generation != binding.history.generation, "lookup":lookup});
    if lookup["ok"] == true {
        let path = home.join(format!("{DRAFT_PREFIX}{id}"));
        if private_bytes(&path, MAX_COMMAND)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Draft>(&bytes).ok())
            .is_some_and(|draft| {
                draft.request.request_id == id && draft.request.history.as_ref() == Some(&original)
            })
        {
            let _ = fs::remove_file(path);
        }
        let response = &lookup["result"];
        if let Some(operation) = response["result"]["operation_id"]
            .as_str()
            .or_else(|| response["operation_id"].as_str())
        {
            let observed = read_call(
                binding,
                id,
                Command::OperationStatus {
                    operation_id: operation.into(),
                },
            )?;
            if observed["ok"] == true
                && observed["result"]["request_id"] == id
                && observed["result"]["operation_id"] == operation
                && observed["result"]["generation"] == original.generation
            {
                view["operation"] = observed["result"].clone();
            }
        }
    }
    Ok(view)
}

pub(crate) enum Action {
    Submit,
    Status(HistoryId),
    Inspect(HistoryId, String),
    Queue {
        history: HistoryId,
        limit: u8,
        cursor: Option<ReviewCursor>,
    },
}

pub(crate) fn run(home: &Path, id: &str, action: Action) -> Result<()> {
    let reading = matches!(action, Action::Queue { .. } | Action::Inspect(..));
    ensure!(valid_id(id), "invalid request ID");
    let directory = owned_directory(home)?;
    #[cfg(target_os = "linux")]
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    #[cfg(target_os = "macos")]
    let pinned = PathBuf::from(format!("/dev/fd/{}", directory.as_raw_fd()));
    let result = (|| {
        let binding: Binding =
            serde_json::from_slice(&private_bytes(&pinned.join(ENDPOINT), 4096)?)?;
        check_engine(&binding, id)?;
        match action {
            Action::Status(history) => status(&pinned, &binding, id, history),
            Action::Submit => submit(&pinned, &binding, id),
            Action::Inspect(history, operation_id) => {
                if history != binding.history {
                    return Ok(failure(
                        Some(id),
                        "HISTORY_MISMATCH",
                        "operation request belongs to another history",
                    ));
                }
                let response = read_call(
                    &binding,
                    id,
                    Command::GitOperationInspect {
                        operation_id: operation_id.clone(),
                    },
                )?;
                ensure!(
                    response["request_id"] == id
                        && (response["ok"] == false
                            || (response["ok"] == true
                                && response["history"] == json!(history)
                                && response["result"]["operation_id"] == operation_id)),
                    "operation response mismatch"
                );
                Ok(response)
            }
            Action::Queue {
                history,
                limit,
                cursor,
            } => {
                if history != binding.history {
                    return Ok(failure(
                        Some(id),
                        "HISTORY_MISMATCH",
                        "review page belongs to another history",
                    ));
                }
                let response = read_call(&binding, id, Command::ReviewQueue { cursor, limit })?;
                ensure!(
                    response["request_id"] == id
                        && (response["ok"] == false
                            || (response["ok"] == true
                                && response["history"] == json!(history)
                                && response["result"]["history"] == json!(history))),
                    "review response mismatch"
                );
                Ok(response)
            }
        }
    })()
    .unwrap_or_else(|_: anyhow::Error| {
        if reading {
            return failure(Some(id), "UNAVAILABLE", "could not read Operator data");
        }
        failure(
            Some(id),
            "OUTCOME_UNKNOWN",
            "bridge could not confirm the request; query its receipt",
        )
    });
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, &result)?;
    writeln!(output)?;
    Ok(())
}
