use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::engine::{Engine, FakeProvider};
use crate::git_operations as git;
use crate::protocol::{
    Actor, Command, CompletionMode, MAX_COMMAND, MAX_FRAME, OperatorRequest, Request, failure,
    read_line,
};

pub(crate) const FRAME_TIME: Duration = Duration::from_secs(2);
const READER_SLOTS: usize = 4;
const LEGACY_SLOTS: usize = 2;
const SOCKET_BACKLOG: usize = 8;
const LEGACY_BACKLOG: usize = 4;

// Socket connect authorization is independent of the role and history checks
// performed inside Engine. Same-UID callers share the Operator trust domain.
pub(crate) fn check_peer(stream: &UnixStream) -> Result<()> {
    caor_runtime::sys::check_peer_same_uid(stream)
}

struct Deadline<'a> {
    stream: &'a UnixStream,
    end: Instant,
}

impl Deadline<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "IPC frame deadline",
            ));
        }
        Ok(remaining)
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(target)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, source: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(source)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn read_frame(
    stream: &UnixStream,
    max: usize,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    read_line(
        &mut BufReader::new(Deadline {
            stream,
            end: Instant::now() + timeout,
        }),
        max,
    )
}

struct ReplyFrame(Vec<u8>);

impl Write for ReplyFrame {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_FRAME - self.0.len() {
            return Err(io::Error::other("response frame limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn reply(stream: &UnixStream, value: &Value) -> Result<()> {
    let mut frame = ReplyFrame(Vec::new());
    let mut bytes = match serde_json::to_writer(&mut frame, value) {
        Ok(()) => frame.0,
        Err(_) => serde_json::to_vec(&failure(
            value["request_id"].as_str(),
            "RESPONSE_TOO_LARGE",
            "response exceeds frame limit; request a bounded page",
        ))?,
    };
    bytes.push(b'\n');
    Deadline {
        stream,
        end: Instant::now() + FRAME_TIME,
    }
    .write_all(&bytes)?;
    Ok(())
}

pub(crate) fn reject_busy(stream: &UnixStream) {
    // Listener must not wait for a client that has not finished its frame.
    if stream.set_nonblocking(true).is_ok() {
        let _ = (&*stream).write(b"{\"v\":1,\"ok\":false,\"request_id\":null,\"error\":{\"code\":\"INGRESS_BUSY\",\"message\":\"connection was not admitted\"}}\n");
    }
}

fn legacy_lane(call: &OperatorRequest) -> bool {
    use Command::*;
    let command = &call.command;
    (call.completion == CompletionMode::Wait && git::is_driver(command))
        || matches!(
            command,
            GitDeliveryPreview { .. }
                | GitDeliveryReconcile { .. }
                | GitOperationInspect { .. }
                | GitOperationReconcile { .. }
                | GitOperationAbandon { .. }
                | Accept { .. }
        )
}

fn described(engine: &Engine, provider: &FakeProvider, call: OperatorRequest) -> Value {
    let describe = matches!(call.command, Command::Describe);
    let completion = call.completion;
    let mut result = dispatch(engine, provider, call.request(), completion);
    if describe && result["ok"] == true {
        let capabilities = result["result"]["capabilities"]
            .as_array_mut()
            .expect("control capabilities");
        capabilities.push(json!("operator_ipc_limits_v1"));
        if result["result"]["mode"] == "active" {
            result["result"]["capabilities"]
                .as_array_mut()
                .expect("control capabilities")
                .push(json!("accepted_git_operations_v1"));
            result["result"]["async_operations"] = json!(git::DRIVER_VERBS);
        }
        result["result"]["limits"] = json!({
            "readers": READER_SLOTS, "socket_queue": SOCKET_BACKLOG,
            "legacy_slots": LEGACY_SLOTS, "legacy_queue": LEGACY_BACKLOG,
            "async_slots": git::ASYNC_EXECUTORS, "async_backlog": git::ASYNC_CAPACITY,
            "frame_deadline_ms": FRAME_TIME.as_millis(), "event_page": 100,
        });
    }
    result
}

pub(crate) fn dispatch(
    engine: &Engine,
    provider: &FakeProvider,
    request: Request,
    mode: CompletionMode,
) -> Value {
    let id = request.request_id.clone();
    let read = request.command.is_read();
    let history = request.history.clone();
    let result = match mode {
        CompletionMode::Wait => {
            let driver = git::is_driver(&request.command);
            engine
                .handle(Actor::Operator, request, provider)
                .and_then(|response| {
                    if driver && response["disposition"] == "accepted" {
                        wait_for_terminal(engine, provider, &id, history, response)
                    } else {
                        Ok(response)
                    }
                })
        }
        CompletionMode::Accepted => engine.accept_operator(request, provider),
    };
    match result {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "Operator dispatch failed");
            if read {
                failure(Some(&id), "UNAVAILABLE", "engine could not read state")
            } else {
                failure(
                    Some(&id),
                    "OUTCOME_UNKNOWN",
                    "look up this request before retrying",
                )
            }
        }
    }
}

fn wait_for_terminal(
    engine: &Engine,
    provider: &FakeProvider,
    id: &str,
    history: Option<crate::history::HistoryId>,
    acceptance: Value,
) -> Result<Value> {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        let lookup = Request {
            v: 1,
            request_id: id.into(),
            history: history.clone(),
            command: Command::ReceiptGet {
                request_id: id.into(),
                generation: None,
            },
        };
        let reply = engine.handle(Actor::Operator, lookup, provider)?;
        if reply["ok"] != true {
            break;
        }
        if reply["result"]["result"]["phase"] != "planned" {
            return Ok(reply["result"].clone());
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut response = failure(
        Some(id),
        "OUTCOME_UNKNOWN",
        "operation has no terminal reply yet; look up this request",
    );
    response["operation_id"] = acceptance["result"]["operation_id"].clone();
    Ok(response)
}

pub(crate) fn listen(listener: UnixListener, engine: &Engine, provider: &FakeProvider) {
    let (send, sockets) = mpsc::sync_channel::<UnixStream>(SOCKET_BACKLOG);
    let (legacy_send, legacy) = mpsc::sync_channel::<(UnixStream, OperatorRequest)>(LEGACY_BACKLOG);
    let sockets = Mutex::new(sockets);
    let legacy = Mutex::new(legacy);
    thread::scope(|scope| {
        for _ in 0..LEGACY_SLOTS {
            scope.spawn(|| {
                loop {
                    let work = legacy.lock().expect("legacy queue").recv();
                    let Ok((stream, call)) = work else { return };
                    let response = described(engine, provider, call);
                    let _ = reply(&stream, &response);
                }
            });
        }
        for _ in 0..READER_SLOTS {
            let legacy_send = legacy_send.clone();
            let sockets = &sockets;
            scope.spawn(move || {
                loop {
                    let item = sockets.lock().expect("socket queue").recv();
                    let Ok(stream) = item else { return };
                    if check_peer(&stream).is_err() {
                        continue;
                    }
                    let parsed = read_frame(&stream, MAX_COMMAND, FRAME_TIME)
                        .ok()
                        .and_then(|line| serde_json::from_slice::<OperatorRequest>(&line).ok());
                    let Some(call) = parsed else {
                        let _ = reply(
                            &stream,
                            &failure(
                                None,
                                "INVALID_REQUEST",
                                "expected one bounded Operator JSON line",
                            ),
                        );
                        continue;
                    };
                    if legacy_lane(&call) {
                        if let Err(mpsc::TrySendError::Full((stream, call))) =
                            legacy_send.try_send((stream, call))
                        {
                            let _ = reply(
                                &stream,
                                &failure(
                                    Some(&call.request_id),
                                    "EXECUTION_BUSY",
                                    "legacy execution queue is full",
                                ),
                            );
                        }
                    } else {
                        let response = described(engine, provider, call);
                        let _ = reply(&stream, &response);
                    }
                }
            });
        }
        drop(legacy_send);
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if let Err(mpsc::TrySendError::Full(stream)) = send.try_send(stream) {
                        reject_busy(&stream);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::error!(error = %error, "Operator listener closed");
                    break;
                }
            }
        }
        drop(send);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_reader_cannot_hold_writer_past_frame_budget() {
        let (writer, _slow_reader) = UnixStream::pair().unwrap();
        let start = Instant::now();
        let frame = json!({"response":"x".repeat(MAX_FRAME / 2)});
        let result = reply(&writer, &frame);
        assert!(result.is_err());
        assert!(start.elapsed() >= FRAME_TIME - Duration::from_millis(100));
        assert!(start.elapsed() < FRAME_TIME + Duration::from_secs(2));
    }

    #[test]
    fn oversized_reply_returns_a_small_correlated_error() {
        let (writer, reader) = UnixStream::pair().unwrap();
        reply(
            &writer,
            &json!({"request_id":"oversize","response":"x".repeat(MAX_FRAME)}),
        )
        .unwrap();
        let received = read_frame(&reader, MAX_FRAME, FRAME_TIME).unwrap();
        let decoded: Value = serde_json::from_slice(&received).unwrap();
        assert_eq!(decoded["error"]["code"], "RESPONSE_TOO_LARGE");
        assert_eq!(decoded["request_id"], "oversize");
    }
}
