//! Invocation-local OMP RPC and loopback transport. Runs as the sandbox init.
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use caor_engine::protocol::read_line;
use caor_runtime::managed::OutputProcess;
use caor_runtime::process::version_reply;

const CLI: &str = "/pkg/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js";
const ROUTE: &str = "/v1/chat/completions";
const REQUEST_LIMIT: usize = 64 * 1024;
const RESPONSE_LIMIT: usize = 200 * 1024;
const EVIDENCE_LIMIT: usize = 32 * 1024;
const RPC_WAIT: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
struct Plan {
    prompt: String,
    managed_model: Model,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    context_window: u32,
    max_tokens: u32,
}

#[derive(Deserialize)]
struct Manifest {
    launch_args: Vec<String>,
    system_prompt: String,
    tools: Vec<Tool>,
}

#[derive(Deserialize)]
struct Tool {
    op: String,
    name: String,
}

#[derive(Deserialize)]
struct Receipt {
    op: String,
    details: Value,
}

fn bounded_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "OMP fixture or evidence exceeds its limit"
    );
    Ok(bytes)
}

fn read_request(stream: &TcpStream, authorized: &AtomicBool) -> Result<Vec<u8>> {
    ensure!(
        authorized.load(Ordering::Acquire),
        "OMP prompt is not authorized"
    );
    // Only accept the one fixed completion endpoint with a bounded, fixed-size body.
    let mut reader = BufReader::new(stream);
    let mut headers = (&mut reader).take(8193);
    let mut length = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    let request = read_line(&mut headers, 8192)?;
    ensure!(
        request == b"POST /v1/chat/completions HTTP/1.1\r",
        "unsupported OMP loopback request"
    );
    loop {
        let line = read_line(&mut headers, 8192)?;
        ensure!(Instant::now() < deadline, "OMP loopback header timeout");
        if line == b"\r" {
            break;
        }
        let line = std::str::from_utf8(&line)?;
        let (name, value) = line
            .split_once(':')
            .context("malformed OMP loopback header")?;
        ensure!(
            !name.eq_ignore_ascii_case("transfer-encoding"),
            "unsupported OMP request encoding"
        );
        if name.eq_ignore_ascii_case("content-length") {
            ensure!(length.is_none(), "duplicate OMP content length");
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let size = length.context("missing OMP content length")?;
    ensure!(
        (1..=REQUEST_LIMIT).contains(&size),
        "OMP body outside its size limit"
    );
    let mut body = vec![0; size];
    let mut read = 0;
    while read < size {
        ensure!(Instant::now() < deadline, "OMP loopback body timeout");
        let n = reader.read(&mut body[read..])?;
        ensure!(n != 0, "incomplete OMP body");
        read += n;
    }
    Ok(body)
}

fn forward(body: &[u8]) -> Result<Vec<u8>> {
    let mut relay = UnixStream::connect("/model.sock")?;
    relay.set_write_timeout(Some(Duration::from_secs(3)))?;
    relay.set_read_timeout(Some(Duration::from_secs(290)))?;
    // Carry the relay's status and framing (including chunked SSE) unchanged.
    write!(
        relay,
        "POST {ROUTE} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    )?;
    relay.write_all(body)?;
    let mut reply = Vec::new();
    relay
        .take((RESPONSE_LIMIT + 1) as u64)
        .read_to_end(&mut reply)?;
    ensure!(
        reply.len() <= RESPONSE_LIMIT && complete_reply(&reply),
        "incomplete OMP relay response"
    );
    Ok(reply)
}

fn complete_reply(reply: &[u8]) -> bool {
    let Some(end) = reply.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
        return false;
    };
    let Ok(head) = std::str::from_utf8(&reply[..end]) else {
        return false;
    };
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    if !(status.starts_with("HTTP/1.1 ") || status.starts_with("HTTP/1.0 ")) {
        return false;
    }
    let body = &reply[end + 4..];
    let mut framing = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        let complete = if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>() == Ok(body.len())
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            value.trim().eq_ignore_ascii_case("chunked") && complete_chunks(body)
        } else {
            continue;
        };
        if framing.replace(complete).is_some() {
            return false;
        }
    }
    // A close-delimited response is an allowed HTTP/1.0 fixture response.
    framing.unwrap_or_else(|| status.starts_with("HTTP/1.0 ") || body.is_empty())
}

fn complete_chunks(mut body: &[u8]) -> bool {
    while let Some(end) = body.windows(2).position(|bytes| bytes == b"\r\n") {
        let Ok(size) = std::str::from_utf8(&body[..end]) else {
            return false;
        };
        let Ok(size) = usize::from_str_radix(size, 16) else {
            return false;
        };
        body = &body[end + 2..];
        if size == 0 {
            // The host relay does not emit extensions or trailers.
            return body == b"\r\n";
        }
        let Some(rest) = body.get(size..).and_then(|rest| rest.strip_prefix(b"\r\n")) else {
            return false;
        };
        body = rest;
    }
    false
}

fn serve_loopback(listener: TcpListener, authorized: &AtomicBool) {
    for mut stream in listener.incoming().map_while(Result::ok) {
        let timeout = Some(Duration::from_secs(2));
        if stream.set_read_timeout(timeout).is_err() || stream.set_write_timeout(timeout).is_err() {
            continue;
        }
        let reply = match read_request(&stream, authorized) {
            Ok(body) if authorized.load(Ordering::Acquire) => forward(&body),
            Ok(_) => Err(anyhow::anyhow!("OMP prompt authorization closed")),
            Err(_) => {
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
        };
        let _ = match reply {
            Ok(bytes) => stream.write_all(&bytes),
            Err(_) => {
                // A response can be lost after the relay accepted the request.
                // Close inference for this invocation before the native client retries.
                authorized.store(false, Ordering::Release);
                stream.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
            }
        };
    }
}

fn bun() -> Command {
    let mut command = Command::new("/runtime/bun");
    command.arg(CLI);
    command
}

fn send(input: &mut ChildStdin, message: Value) -> Result<()> {
    serde_json::to_writer(&mut *input, &message)?;
    input.write_all(b"\n")?;
    input.flush()?;
    Ok(())
}

fn emit(message: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &message)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn event(worker: &OutputProcess, timeout: Duration) -> Result<Option<Value>> {
    use mpsc::RecvTimeoutError::*;
    match worker.messages.recv_timeout(timeout) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(Timeout) => Ok(None),
        Err(Disconnected) => bail!("OMP RPC disconnected"),
    }
}

fn session(
    worker: &OutputProcess,
    input: &mut ChildStdin,
    id: &str,
    expected: &Value,
) -> Result<String> {
    send(input, json!({"type":"get_state","id":id}))?;
    let deadline = Instant::now() + RPC_WAIT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some(reply) = event(worker, remaining)? else {
            continue;
        };
        if reply["type"] == "response" && reply["id"] == id {
            ensure!(reply["success"] == true, "OMP get_state failed");
            let data = &reply["data"];
            let session = data["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .context("OMP get_state did not return a session identifier")?;
            ensure!(
                expected
                    .as_object()
                    .is_some_and(|model| model.iter().all(|(k, v)| data["model"][k] == *v)),
                "OMP session model differs from managed binding"
            );
            return Ok(session.to_owned());
        }
    }
    bail!("OMP get_state timed out")
}

fn check_scope() -> Result<()> {
    let mut scope = UnixStream::connect("/worker.sock")?;
    let timeout = Some(Duration::from_secs(3));
    scope.set_read_timeout(timeout)?;
    scope.set_write_timeout(timeout)?;
    scope.write_all(b"{\"v\":1,\"request_id\":\"managed-scope-readiness\",\"op\":\"inbox.list\",\"body\":{\"limit\":1}}\n")?;
    let reply = read_line(&mut BufReader::new(scope), 511)?;
    ensure!(
        serde_json::from_slice::<Value>(&reply)? == json!({"ready":true}),
        "OMP readiness scope check failed"
    );
    Ok(())
}

fn receipts(path: &Path) -> Result<Vec<Value>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let bytes = bounded_file(path, EVIDENCE_LIMIT)?;
    if bytes.is_empty() {
        return Ok(items);
    }
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    for line in bytes.split(|byte| *byte == b'\n') {
        let item: Receipt = serde_json::from_slice(line)?;
        if matches!(
            item.op.as_str(),
            "objective.get"
                | "supervisor.briefing"
                | "supervisor.continuation_ack"
                | "task.create"
                | "automation.plan"
                | "inbox.list"
                | "assignment.get"
                | "message.ack"
                | "report.submit"
        ) {
            items.push(item.details);
        }
    }
    Ok(items)
}

fn drive(
    worker: &mut OutputProcess,
    input: &mut ChildStdin,
    control: &Receiver<io::Result<Vec<u8>>>,
    authorized: &AtomicBool,
    tools: &mut [String],
    expected_model: &Value,
    invocation: (&str, String),
) -> Result<()> {
    let (cli_version, prompt) = invocation;
    let ready = Path::new("/home/worker/extension-ready.json");
    let evidence = Path::new("/home/worker/tool-trace.jsonl");
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready.exists() {
        ensure!(
            worker.try_wait()?.is_none() && Instant::now() < deadline,
            "OMP extension readiness failed"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let mut available: Vec<String> = serde_json::from_slice(&bounded_file(ready, EVIDENCE_LIMIT)?)?;
    available.sort();
    tools.sort();
    ensure!(
        available == tools && !evidence.exists(),
        "OMP tool inventory or initial evidence differs"
    );
    let before = session(worker, input, "session-before", expected_model)?;
    check_scope()?;
    emit(json!({"managed_session":before,"cli_version":cli_version}))?;
    let Ok(start) = control.recv() else {
        return Ok(());
    };
    ensure!(start? == b"go", "unexpected OMP start command");
    authorized.store(true, Ordering::Release);
    send(
        input,
        json!({"id":"e1-real","type":"prompt","message":prompt}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(360);
    let mut starts = 0;
    while Instant::now() < deadline {
        match control.try_recv() {
            Err(TryRecvError::Disconnected) => return Ok(()),
            Ok(_) => bail!("unexpected OMP control message"),
            Err(TryRecvError::Empty) => {}
        }
        let Some(message) = event(worker, Duration::from_millis(50))? else {
            continue;
        };
        match message["type"].as_str() {
            Some("extension_ui_request") if !message["id"].is_null() => {
                send(
                    input,
                    json!({"type":"extension_ui_response","id":message["id"],"confirmed":false,"cancelled":true}),
                )?;
            }
            Some("agent_start") => starts += 1,
            Some("prompt_result") => break,
            Some("agent_end") if evidence.exists() => break,
            _ => {}
        }
    }
    authorized.store(false, Ordering::Release);
    let evidence = receipts(evidence)?;
    let mut summary = json!({"agent_starts": starts,"read":evidence});
    if !evidence.is_empty() {
        summary["session_before"] = json!(before);
        summary["session_after"] = json!(session(worker, input, "session-after", expected_model)?);
    }
    emit(summary)?;
    ensure!(control.recv().is_err(), "unexpected OMP control message");
    Ok(())
}

pub fn run(host_net: &Path) -> Result<()> {
    ensure!(
        std::process::id() == 1 && fs::read_link("/proc/self/ns/net")? != host_net,
        "OMP driver requires its managed PID and network namespaces"
    );
    let manifest: Manifest = serde_json::from_slice(&bounded_file(
        Path::new("/fixture/bridge.json"),
        REQUEST_LIMIT,
    )?)?;
    let plan: Plan = serde_json::from_slice(&bounded_file(
        Path::new("/fixture/plan.json"),
        REQUEST_LIMIT,
    )?)?;
    let cli_version = version_reply(bun().arg("--version"))
        .context("OMP executable did not report a valid version")?;

    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let local_api = format!("http://127.0.0.1:{}/v1", listener.local_addr()?.port());
    let authorized = Arc::new(AtomicBool::new(false));
    let relay_policy = authorized.clone();
    thread::spawn(move || serve_loopback(listener, &relay_policy));

    let home = Path::new("/home/worker/.omp/agent");
    fs::create_dir_all(home)?;
    let api = "openai-completions";
    let provider = "herdr-relay";
    let binding = plan.managed_model;
    let model = json!({"id":binding.id,"name":binding.id,"contextWindow":binding.context_window,
        "maxTokens":binding.max_tokens,"reasoning":false});
    fs::write(
        home.join("models.yml"),
        serde_json::to_vec(&json!({"providers":{(provider):{
            "baseUrl":local_api,"api":api,"apiKey":"public-local-fixture","models":[model],
        }}}))?,
    )?;
    let writes: serde_json::Map<String, Value> = manifest
        .tools
        .iter()
        .filter(|tool| {
            matches!(
                tool.op.as_str(),
                "task.create"
                    | "automation.plan"
                    | "supervisor.continuation_ack"
                    | "intervention.ask"
                    | "task.assign"
                    | "task.follow_up"
                    | "objective.propose_completion"
                    | "report.submit"
                    | "message.ack"
                    | "worktree.write"
                    | "git.candidate_commit"
            )
        })
        .map(|tool| (tool.name.clone(), json!("allow")))
        .collect();
    fs::write(
        home.join("config.yml"),
        serde_json::to_vec(&json!({
            "retry":{"enabled":false,"maxRetries":0,"fallbackChains":{}},"dev":{"autoqa":false},
            "tools":{"approvalMode":"always-ask","approval":writes},
        }))?,
    )?;

    let mut tools: Vec<_> = manifest.tools.into_iter().map(|tool| tool.name).collect();
    let mut worker = OutputProcess::spawn(
        bun()
            .args(manifest.launch_args)
            .arg("--model")
            .arg(format!("{provider}/{}", binding.id))
            .args(["-e", "/fixture/omp_offline_extension.ts", "--tools"])
            .arg(tools.join(","))
            .arg("--system-prompt")
            .arg(manifest.system_prompt)
            .env("E1_OMP_MODEL_DISPATCH", "1"),
        Stdio::piped(),
    )?;
    let mut input = worker.take_stdin().context("missing OMP RPC stdin")?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            match stdin.fill_buf() {
                Ok([]) => break,
                Ok(_) => {
                    let line = read_line(&mut stdin, 16);
                    let malformed = line.is_err();
                    if tx.send(line).is_err() || malformed {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                    break;
                }
            }
        }
    });
    let mut expected = model;
    expected
        .as_object_mut()
        .context("invalid OMP model binding")?
        .remove("name");
    expected["provider"] = json!(provider);
    expected["api"] = json!(api);
    expected["baseUrl"] = json!(local_api);
    let result = drive(
        &mut worker,
        &mut input,
        &rx,
        &authorized,
        &mut tools,
        &expected,
        (&cli_version, plan.prompt),
    );
    authorized.store(false, Ordering::Release);
    drop(input);
    if worker.try_wait()?.is_none() && worker.wait_bounded(Duration::from_millis(150)).is_err() {
        worker.kill()?;
        worker.wait_bounded(Duration::from_secs(1))?;
    }
    result
}
