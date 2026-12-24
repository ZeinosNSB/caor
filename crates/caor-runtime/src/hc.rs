use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use caor_protocol::{MAX_FRAME, read_line};

pub trait TerminalObserver: Send + Sync {
    fn snapshot(&self) -> Observation;
    fn watch_invalidations(&self, refresh: SyncSender<()>, status: &Mutex<WatchStatus>);
}

impl TerminalObserver for ObserverConfig {
    fn snapshot(&self) -> Observation {
        self.observe()
    }
    fn watch_invalidations(&self, refresh: SyncSender<()>, status: &Mutex<WatchStatus>) {
        self.watch(refresh, status);
    }
}

const VERSION: &str = "0.1.23";
const SCOPE_LABEL: &str = "orchestration.p1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserverConfig {
    pub socket: PathBuf,
    pub core_id: String,
    pub scope: String,
    pub terminals: Vec<TerminalPin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalPin {
    role: String,
    address: String,
    pid: u32,
    start_ticks: u64,
    cwd: PathBuf,
    space: String,
    tab: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Pane {
    pub role: String,
    pub address: String,
    pub cwd: PathBuf,
    pub space: String,
    pub tab: String,
    pub keep: bool,
}

#[derive(Serialize)]
pub struct Observation {
    pub state: &'static str,
    pub panes: Vec<Pane>,
}

#[derive(Deserialize)]
struct Hello {
    generation: u32,
    version: String,
    core: Core,
    methods: Vec<String>,
}

#[derive(Deserialize)]
struct Core {
    id: String,
}

#[derive(Deserialize)]
struct Listing {
    terminals: Vec<Terminal>,
}

#[derive(Deserialize)]
struct WatchCursor {
    seq: u64,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct WatchStatus {
    pub epoch: u64,
    pub seq: Option<u64>,
}

impl WatchCursor {
    fn advance(&mut self, notice: &Value) -> bool {
        if notice["jsonrpc"] != "2.0"
            || !matches!(notice["method"].as_str(), Some("event" | "missed"))
        {
            return false;
        }
        let Some(seq) = notice["params"]["seq"].as_u64() else {
            return false;
        };
        if seq < self.seq || (seq == self.seq && notice["method"] != "missed") {
            return false;
        }
        self.seq = seq;
        true
    }
}

#[derive(Deserialize)]
struct Terminal {
    address: String,
    pid: Option<u32>,
    cwd: PathBuf,
    state: String,
    #[serde(default)]
    keep: bool,
    labels: BTreeMap<String, String>,
}

impl ObserverConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = serde_json::from_slice(&fs::read(path)?)?;
        let valid = |id: &str| {
            !id.is_empty()
                && id.len() <= 80
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        };
        ensure!(
            config.socket.is_absolute()
                && config.socket.file_name().is_some()
                && valid(&config.core_id)
                && config.scope.starts_with("p1-")
                && valid(&config.scope),
            "expected explicit P1 fixture socket, core ID and scope"
        );
        let mut roles = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        ensure!(
            (1..=2).contains(&config.terminals.len()),
            "expected one or two fixture terminal pins"
        );
        for pin in &config.terminals {
            let address = pin.address.strip_prefix('t').unwrap_or_default();
            ensure!(
                matches!(pin.role.as_str(), "supervisor" | "worker")
                    && roles.insert(&pin.role)
                    && addresses.insert(&pin.address)
                    && !address.is_empty()
                    && address.bytes().all(|b| b.is_ascii_digit())
                    && pin.pid > 0
                    && pin.start_ticks > 0
                    && pin.cwd.is_absolute()
                    && valid(&pin.space)
                    && valid(&pin.tab),
                "invalid or duplicate terminal pin"
            );
        }
        Ok(config)
    }

    pub fn observe(&self) -> Observation {
        match self.query() {
            Ok(panes) => Observation {
                state: if panes.len() == self.terminals.len() {
                    "observed"
                } else {
                    "pin_missing_or_changed"
                },
                panes,
            },
            Err(_) => Observation {
                state: "unavailable_or_mismatched",
                panes: Vec::new(),
            },
        }
    }

    fn query(&self) -> Result<Vec<Pane>> {
        let stream = self.connect(Duration::from_millis(900))?;
        self.discover(
            &mut &stream,
            &mut BufReader::new(&stream),
            process_start_ticks,
        )
    }

    fn connect(&self, timeout: Duration) -> Result<UnixStream> {
        // The operator supplies the socket that the isolated core was explicitly
        // started with. Direct connect neither searches for a core nor starts one.
        let info = fs::symlink_metadata(&self.socket)?;
        let parent = fs::metadata(self.socket.parent().expect("absolute socket has parent"))?;
        let uid = crate::sys::effective_uid();
        ensure!(
            info.file_type().is_socket()
                && info.uid() == uid
                && parent.uid() == uid
                && parent.mode() & 0o077 == 0,
            "expected owner-private hc socket"
        );
        let stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(Duration::from_millis(900)))?;
        Ok(stream)
    }

    // Subscriptions only invalidate the projection. A separate pinned snapshot
    // verifies every pane again; event payloads never create pane or task state.
    pub fn watch(&self, refresh: SyncSender<()>, status: &Mutex<WatchStatus>) {
        loop {
            let _ = self.watch_once(&refresh, status);
            status.lock().expect("watch status lock").seq = None;
            let _ = refresh.try_send(());
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn watch_once(&self, refresh: &SyncSender<()>, status: &Mutex<WatchStatus>) -> Result<()> {
        let stream = self.connect(Duration::from_millis(900))?;
        let mut input = &stream;
        let mut output = BufReader::new(&stream);
        self.hello(&mut input, &mut output, "events.subscribe")?;
        let mut cursor: WatchCursor = rpc(
            &mut input,
            &mut output,
            2,
            "events.subscribe",
            json!({"labels":{SCOPE_LABEL:self.scope}}),
        )?;
        {
            let mut status = status.lock().expect("watch status lock");
            status.epoch += 1;
            status.seq = Some(cursor.seq);
        }
        let _ = refresh.try_send(());
        stream.set_read_timeout(Some(Duration::from_secs(35)))?;
        loop {
            let notice = serde_json::from_slice(&read_line(&mut output, MAX_FRAME)?)?;
            if cursor.advance(&notice) {
                status.lock().expect("watch status lock").seq = Some(cursor.seq);
                let _ = refresh.try_send(());
            }
        }
    }

    fn hello(
        &self,
        input: &mut impl Write,
        output: &mut impl std::io::BufRead,
        capability: &str,
    ) -> Result<()> {
        let hello: Hello = rpc(input, output, 1, "hello", json!({"generation":1}))?;
        ensure!(
            hello.generation == 1
                && hello.version == VERSION
                && hello.core.id == self.core_id
                && hello.methods.iter().any(|method| method == capability),
            "unexpected hc identity or capabilities"
        );
        Ok(())
    }

    fn discover(
        &self,
        input: &mut impl Write,
        output: &mut impl std::io::BufRead,
        process_start: impl Fn(u32) -> Option<u64>,
    ) -> Result<Vec<Pane>> {
        self.hello(input, output, "terminal.list")?;
        let result: Listing = rpc(
            input,
            output,
            2,
            "terminal.list",
            json!({"all":true,"labels":{SCOPE_LABEL:self.scope}}),
        )?;
        let mut panes = Vec::new();
        for pin in &self.terminals {
            let mut candidates = result.terminals.iter().filter(|term| {
                term.labels.get(SCOPE_LABEL) == Some(&self.scope)
                    && term.labels.get("orchestration.role") == Some(&pin.role)
            });
            let Some(terminal) = candidates.next() else {
                continue;
            };
            if candidates.next().is_none()
                && terminal.address == pin.address
                && terminal.state == "live"
                && terminal.pid == Some(pin.pid)
                && terminal.cwd == pin.cwd
                && process_start(pin.pid) == Some(pin.start_ticks)
                && terminal.labels.get("herdr.space") == Some(&pin.space)
                && terminal.labels.get("herdr.tab") == Some(&pin.tab)
            {
                panes.push(Pane {
                    role: pin.role.clone(),
                    address: pin.address.clone(),
                    cwd: pin.cwd.clone(),
                    space: pin.space.clone(),
                    tab: pin.tab.clone(),
                    keep: terminal.keep,
                });
            }
        }
        Ok(panes)
    }
}

#[cfg(target_os = "linux")]
fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 2 is parenthesized and may contain spaces or parentheses.
    stat.rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(target_os = "macos")]
fn process_start_ticks(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let expected = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            expected,
        )
    };
    if rc != expected {
        return None;
    }
    Some(
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
    )
}

fn rpc<R: DeserializeOwned>(
    input: &mut impl Write,
    output: &mut impl std::io::BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Result<R> {
    serde_json::to_writer(
        &mut *input,
        &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )?;
    input.write_all(b"\n")?;
    input.flush()?;
    let reply: Value = serde_json::from_slice(&read_line(output, MAX_FRAME)?)?;
    if reply["jsonrpc"] != "2.0" || reply["id"] != id || reply.get("error").is_some() {
        bail!("unexpected hc response to {method}");
    }
    Ok(serde_json::from_value(reply["result"].clone())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn watcher_refreshes_for_new_events_and_missed_snapshots() {
        let notification =
            |method, seq| json!({"jsonrpc":"2.0","method":method,"params":{"seq":seq}});
        let mut cursor = WatchCursor { seq: 4 };
        assert!(!cursor.advance(&notification("event", 3)));
        assert!(!cursor.advance(&notification("event", 4)));
        assert!(!cursor.advance(&notification("heartbeat", 8)));
        assert!(cursor.advance(&notification("event", 5)));
        assert!(cursor.advance(&notification("missed", 10)));
        assert!(!cursor.advance(&notification("event", 9)));
        // A reconnect begins from its own fresh subscription snapshot.
        assert!(WatchCursor { seq: 1 }.advance(&notification("event", 2)));
    }

    fn config() -> ObserverConfig {
        serde_json::from_value(json!({"socket":"/test/core.sock","core_id":"pin","scope":"p1-nonce","terminals":[
            {"role":"worker","address":"t1","pid":42,"start_ticks":20,"cwd":"/sample","space":"space","tab":"tab"}
        ]})).unwrap()
    }

    fn terminal() -> Value {
        json!({"address":"t1","pid":42,"cwd":"/sample","state":"live","labels":{
            "orchestration.p1":"p1-nonce","orchestration.role":"worker","herdr.space":"space","herdr.tab":"tab"
        }})
    }

    fn peer(core: &str, terminals: Vec<Value>) -> Cursor<String> {
        let hello = json!({"jsonrpc":"2.0","id":1,"result":{
            "generation":1,"version":VERSION,"core":{"id":core},"methods":["terminal.list"]
        }});
        let list = json!({"jsonrpc":"2.0","id":2,"result":{"terminals":terminals}});
        Cursor::new(format!("{hello}\n{list}\n"))
    }

    #[test]
    fn pins_core_terminal_and_process_for_observation_and_never_mutates() {
        let config = config();
        let mut requests = Vec::new();
        let panes = config
            .discover(&mut requests, &mut peer("pin", vec![terminal()]), |_| {
                Some(20)
            })
            .unwrap();
        assert_eq!(panes[0].address, "t1");
        let requests = String::from_utf8(requests).unwrap();
        let messages: Vec<Value> = requests
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages[0]["method"], "hello");
        assert_eq!(messages[1]["method"], "terminal.list");
        assert_eq!(messages[1]["params"]["labels"][SCOPE_LABEL], "p1-nonce");
        assert_eq!(messages.len(), 2);

        let mut wrong_core = Vec::new();
        assert!(
            config
                .discover(
                    &mut wrong_core,
                    &mut peer("wrong", vec![terminal()]),
                    |_| Some(20)
                )
                .is_err()
        );
        assert_eq!(String::from_utf8(wrong_core).unwrap().lines().count(), 1);

        let mut ended = terminal();
        ended["state"] = json!("finished");
        let mut remote = terminal();
        remote["address"] = json!("other/t1");
        let mut replacement = terminal();
        replacement["pid"] = json!(43);
        for terms in [
            vec![ended],
            vec![remote],
            vec![replacement],
            vec![terminal(), terminal()],
            vec![],
        ] {
            assert!(
                config
                    .discover(&mut Vec::new(), &mut peer("pin", terms), |_| Some(20))
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(
            config
                .discover(&mut Vec::new(), &mut peer("pin", vec![terminal()]), |_| {
                    Some(21)
                })
                .unwrap()
                .is_empty()
        );
    }
}
