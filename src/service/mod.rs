use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::engine::{Engine, FakeProvider};
use crate::protocol::{Actor, MAX_COMMAND, MAX_FRAME, ProviderId, Request, failure};
use crate::provider_catalog::{
    ANTIGRAVITY_REFERENCE_VERSION, CODEX_REFERENCE_VERSION, OMP_REFERENCE_VERSION,
};
use crate::providers::{antigravity, claude, codex, omp};
use caor_runtime::hc::{Observation, ObserverConfig, TerminalObserver, WatchStatus};

mod admin;

pub use admin::{
    app_command, app_inspect_operation, app_review_queue, backup, backup_bundle, doctor,
    recovery_inspect, recovery_release, restore, restore_bundle, storage_app_drafts,
    storage_budget, storage_checkpoint, storage_disk_floor, storage_prune, storage_prune_history,
    storage_retire_driver, storage_status, verify_bundle,
};
use admin::{loaded_provider_view, publish};

pub fn call(socket: &Path, line: &[u8]) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    crate::operator_ipc::check_peer(&stream)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(line)?;
    stream.write_all(b"\n")?;
    Ok(serde_json::from_slice(&crate::operator_ipc::read_frame(
        &stream,
        MAX_FRAME,
        Duration::from_secs(5),
    )?)?)
}

fn ensure_state_dir(path: &Path) -> Result<PathBuf> {
    let uid = caor_runtime::sys::effective_uid();
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            private_dir(path)
        }
        Err(e) => Err(e.into()),
        Ok(info) => {
            ensure!(
                info.file_type().is_dir() && info.uid() == uid,
                "state directory {} must be a real directory owned by the current user",
                path.display()
            );
            if info.permissions().mode() & 0o777 != 0o700 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(path.canonicalize()?)
        }
    }
}

fn private_dir(path: &Path) -> Result<PathBuf> {
    let info = fs::symlink_metadata(path)?;
    let uid = caor_runtime::sys::effective_uid();
    ensure!(
        info.is_dir() && info.uid() == uid && info.permissions().mode() & 0o777 == 0o700,
        "use a real, current-user directory with mode 0700"
    );
    Ok(path.canonicalize()?)
}

fn owned_app_dir(path: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("missing App home {}", path.display()))?;
    ensure!(
        meta.file_type().is_dir()
            && meta.uid() == caor_runtime::sys::effective_uid()
            && meta.mode() & 0o022 == 0,
        "App home {} must be an owned non-symlink directory not writable by group/other",
        path.display()
    );
    Ok(path.canonicalize()?)
}

pub fn serve(state: &Path, projection: Option<(&Path, Option<ObserverConfig>)>) -> Result<()> {
    serve_mode(state, projection, false, None)
}

pub fn serve_scoped(
    state: &Path,
    projection: Option<(&Path, Option<ObserverConfig>)>,
) -> Result<()> {
    serve_mode(state, projection, true, None)
}

pub fn serve_omp_offline(
    state: &Path,
    omp: &Path,
    bun: &Path,
    projection: Option<(&Path, ObserverConfig)>,
) -> Result<()> {
    serve_mode(
        state,
        projection.map(|(p, o)| (p, Some(o))),
        true,
        Some(omp::Config::new(omp, bun)?),
    )
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub omp: Option<omp::RuntimeOmpSpec>,
    #[serde(default)]
    pub codex: Option<codex::RuntimeCodexSpec>,
    #[serde(default)]
    pub antigravity: Option<antigravity::RuntimeAntigravitySpec>,
    #[serde(default)]
    pub claude: Option<claude::RuntimeClaudeSpec>,
    #[serde(default)]
    pub(crate) automatic_verification: Option<crate::verification::automatic::Config>,
    #[serde(default)]
    pub typesafe: Option<crate::judgment::RuntimeTypeSafeSpec>,
    #[serde(default)]
    pub roles_dir: Option<PathBuf>,
}

fn load_runtime_config(state: Option<&Path>, omp: Option<(&Path, &Path)>) -> Result<RuntimeConfig> {
    if let Ok(path) = std::env::var("CAOR_RUNTIME_CONFIG") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            let cfg: RuntimeConfig = serde_json::from_slice(&fs::read(trimmed)?)
                .with_context(|| format!("parse CAOR_RUNTIME_CONFIG at {trimmed}"))?;
            return Ok(cfg);
        }
    }
    if let Some(state_cfg) = state.map(|dir| dir.join("runtime-config.json"))
        && state_cfg.is_file()
    {
        let cfg: RuntimeConfig = serde_json::from_slice(&fs::read(&state_cfg)?)
            .with_context(|| format!("parse {}", state_cfg.display()))?;
        return Ok(cfg);
    }
    if let Some((omp_exe, bun_exe)) = omp {
        return Ok(RuntimeConfig {
            omp: Some(omp::RuntimeOmpSpec {
                omp_executable: Some(omp_exe.to_path_buf()),
                bun_executable: Some(bun_exe.to_path_buf()),
                route: String::new(),
                model: None,
                mode: "managed_offline".into(),
                max_requests_per_run: 12,
                max_requests_total: 24,
                request_timeout_secs: 50,
                session_timeout_secs: 360,
                max_output_tokens: 768,
                context_window: 8192,
                models_yml: None,
                expected_upstream_url: None,
                mock_relay_socket: None,
                auto_dispatch: None,
            }),
            codex: None,
            antigravity: None,
            claude: None,
            automatic_verification: None,
            typesafe: None,
            roles_dir: None,
        });
    }
    Ok(RuntimeConfig::default())
}

type AppProjection<'a> = (&'a Path, Option<ObserverConfig>);

pub fn serve_ade(
    state: &Path,
    omp: Option<(&Path, &Path)>,
    projection: Option<(&Path, ObserverConfig)>,
) -> Result<()> {
    serve_ade_projected(
        state,
        omp,
        projection.map(|(path, observer)| (path, Some(observer))),
        None,
    )
}

pub fn serve_ade_local(state: &Path, transport: &Path) -> Result<()> {
    serve_ade_projected(state, None, Some((transport, None)), None)
}

pub fn serve_ade_local_pinned_omp(state: &Path, transport: &Path, upstream: &str) -> Result<()> {
    serve_ade_projected(state, None, Some((transport, None)), Some(upstream))
}

fn serve_ade_projected(
    state: &Path,
    omp: Option<(&Path, &Path)>,
    projection: Option<AppProjection<'_>>,
    required_omp_upstream: Option<&str>,
) -> Result<()> {
    let raw = load_runtime_config(Some(state), omp)?;
    if let Some(upstream) = required_omp_upstream {
        ensure!(
            raw.omp
                .as_ref()
                .is_some_and(|spec| spec.mode == "authenticated"
                    && spec.expected_upstream_url.as_deref() == Some(upstream)),
            "--omp-upstream-url requires authenticated OMP with a matching omp.expected_upstream_url"
        );
    }
    let mut omp_cfg = raw.omp.map(omp::Config::from_runtime).transpose()?;
    if let Some(config) = &mut omp_cfg {
        config.pinned_upstream = required_omp_upstream.is_some_and(|url| {
            url.starts_with("https://")
                && url.ends_with("/v1/chat/completions")
                && !url.contains(['@', '?', '#'])
        });
    }
    let codex_cfg = raw.codex.map(codex::Config::from_runtime).transpose()?;
    let agy_cfg = raw
        .antigravity
        .map(antigravity::Config::from_runtime)
        .transpose()?;
    let claude_cfg = raw.claude.map(claude::Config::from_runtime).transpose()?;
    let typesafe_provider: Option<Arc<dyn crate::judgment::JudgmentProvider>> = raw
        .typesafe
        .map(|spec| {
            crate::judgment::typesafe::TypeSafeProvider::new(spec)
                .map(|p| Arc::new(p) as Arc<dyn crate::judgment::JudgmentProvider>)
        })
        .transpose()?;
    serve_mode_multi(
        state,
        projection,
        true,
        omp_cfg,
        codex_cfg,
        agy_cfg,
        claude_cfg,
        raw.automatic_verification,
        typesafe_provider,
        raw.roles_dir,
    )
}

pub fn serve_omp_handoff(
    state: &Path,
    omp: &Path,
    bun: &Path,
    fixture: &Path,
    authenticated: bool,
) -> Result<()> {
    let fixture = private_dir(fixture)?;
    serve_mode(
        state,
        None,
        true,
        Some(omp::Config::new(omp, bun)?.with_rehearsal(fixture, authenticated)),
    )
}

pub fn provider_preflight(name: &str, state: Option<&Path>) -> Result<Value> {
    let raw = load_runtime_config(state, None)?;
    let (provider, configured) = match name {
        "codex" => (
            ProviderId::Codex,
            raw.codex.and_then(|spec| spec.executable),
        ),
        "antigravity" => (
            ProviderId::Antigravity,
            raw.antigravity.and_then(|spec| spec.executable),
        ),
        "claude" => (
            ProviderId::Claude,
            raw.claude.and_then(|spec| spec.executable),
        ),
        "omp" => (
            ProviderId::Omp,
            raw.omp.and_then(|spec| spec.omp_executable),
        ),
        _ => anyhow::bail!("expected codex, antigravity, claude, or omp"),
    };
    crate::providers::mcp::preflight(provider, configured.as_deref())
}

pub fn mcp_canary(scoped: bool) -> Result<()> {
    crate::providers::mcp::canary(scoped)
}

pub fn mcp_scoped(ops_csv: &str) -> Result<()> {
    crate::providers::mcp::scoped(ops_csv)
}

#[derive(Clone, Copy)]
enum Endpoint {
    Trusted(Actor),
    ScopedAgent,
}

fn serve_mode(
    state: &Path,
    projection: Option<(&Path, Option<ObserverConfig>)>,
    scoped: bool,
    offline_omp: Option<omp::Config>,
) -> Result<()> {
    serve_mode_multi(
        state,
        projection,
        scoped,
        offline_omp,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn serve_mode_multi(
    state: &Path,
    projection: Option<AppProjection<'_>>,
    scoped: bool,
    offline_omp: Option<omp::Config>,
    codex_cfg: Option<codex::Config>,
    agy_cfg: Option<antigravity::Config>,
    claude_cfg: Option<claude::Config>,
    automatic_verification: Option<crate::verification::automatic::Config>,
    judgment_provider: Option<Arc<dyn crate::judgment::JudgmentProvider>>,
    roles_dir: Option<PathBuf>,
) -> Result<()> {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    let state = ensure_state_dir(state)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("service.lock"))?;
    lock.try_lock()
        .context("state directory already has a service instance")?;
    let mut engine = crate::recovery::open_service(&state).context("open enrolled state")?;
    engine.automatic_verification = automatic_verification;
    engine.judgment_provider = judgment_provider;
    engine.roles_dir = roles_dir;
    engine.set_read_only_omp_rehearsal(
        offline_omp
            .as_ref()
            .is_some_and(omp::Config::uses_read_only_rehearsal),
    );
    if codex_cfg
        .as_ref()
        .is_some_and(|c| c.spec.mode == codex::Mode::TrustedNative)
    {
        engine.enable_trusted_codex();
    }
    let provider = Arc::new(FakeProvider::enrolled(&state, &engine)?);
    if !engine.restore_quarantined() {
        crate::git_operations::recover_claims(&engine).context("fence interrupted Git claims")?;
        engine
            .recover(provider.as_ref())
            .context("reconcile claimed activation effects before serving")?;
        crate::provider_runs::recover(&engine).context("reconcile provider runs before serving")?;
        engine
            .revoke_interrupted_grants()
            .context("revoke grants from earlier daemon instances")?;
    }
    if offline_omp.is_some() || codex_cfg.is_some() || agy_cfg.is_some() {
        engine.enable_offline_provider();
    }
    if let Some(spec) = offline_omp.as_ref().and_then(omp::Config::runtime_spec) {
        engine.enable_worker_launch(crate::protocol::ProviderId::Omp, &spec.mode);
        if spec.mode == "managed_offline"
            || offline_omp.as_ref().is_some_and(|cfg| cfg.pinned_upstream)
        {
            engine.automation_runtime = Some(crate::automation::Runtime::from(spec));
        }
        if spec.mock_relay_socket.is_none() {
            engine.omp_relay_budget = Some((
                spec.max_requests_total.into(),
                spec.max_requests_per_run.into(),
            ));
        }
    }
    if let Some(config) = &codex_cfg {
        engine.enable_worker_launch(
            crate::protocol::ProviderId::Codex,
            config.spec.mode.as_str(),
        );
        if config.spec.mode == codex::Mode::Offline {
            engine.automation_codex_runtime =
                Some(crate::automation::CodexRuntime::from(&config.spec));
        }
    }
    if let Some(config) = &agy_cfg {
        engine.enable_worker_launch(crate::protocol::ProviderId::Antigravity, &config.spec.mode);
        if config.spec.mode == "offline_acp" {
            engine.automation_antigravity_runtime =
                Some(crate::automation::AntigravityRuntime::from(&config.spec));
        }
    }
    if let Some(config) = &claude_cfg {
        engine.enable_worker_launch(
            crate::protocol::ProviderId::Claude,
            config.spec.mode.as_str(),
        );
        if config.spec.mode == claude::Mode::Offline {
            engine.automation_claude_runtime =
                Some(crate::automation::ClaudeRuntime::from(&config.spec));
        }
    }

    let projection = projection
        .map(|(app_home, observer)| Ok::<_, anyhow::Error>((owned_app_dir(app_home)?, observer)))
        .transpose()?;

    // A single publisher/consumer owns an App directory. Old raw v1 spool
    // producers only have compatibility on the first binding of a fresh home.
    let app_binding = projection
        .as_ref()
        .map(|(path, _)| -> Result<_> {
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path.join("operator-app.lock"))?;
            lock.try_lock()
                .context("App home already has an engine publisher")?;
            let unbound = lock.metadata()?.len() == 0;
            let first_binding = unbound && !path.join("operator-spool.json").try_exists()?;
            if unbound {
                (&lock).write_all(b"bound\n")?;
                lock.sync_all()?;
                fs::File::open(path)?.sync_all()?;
            }
            let mut nonce = [0; 16];
            fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
            let epoch = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
            Ok((lock, epoch, first_binding))
        })
        .transpose()?;

    let channels = tempfile::Builder::new()
        .prefix("channels-")
        .tempdir_in(&state)?;
    fs::set_permissions(channels.path(), fs::Permissions::from_mode(0o700))?;
    let mut ready = json!({});
    let mut endpoints = Vec::new();
    let mut bindings = vec![("operator", Endpoint::Trusted(Actor::Operator))];
    if scoped {
        bindings.push(("agent", Endpoint::ScopedAgent));
    } else {
        bindings.extend([
            ("supervisor", Endpoint::Trusted(Actor::Supervisor)),
            ("worker", Endpoint::Trusted(Actor::Worker)),
        ]);
    }
    for (name, endpoint) in bindings {
        let dir = channels.path().join(name);
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let path = dir.join("tool.sock");
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        endpoints.push((endpoint, listener));
        ready[name] = json!(path);
    }
    if let (Some((app_home, _)), Some((_, epoch, _))) = (&projection, &app_binding) {
        crate::app_bridge::publish(
            app_home,
            &crate::app_bridge::Binding {
                socket: PathBuf::from(
                    ready["operator"]
                        .as_str()
                        .context("missing Operator socket")?,
                ),
                history: engine.history_id()?,
                engine_instance: engine.instance_id().into(),
                publisher_epoch: epoch.clone(),
            },
        )?;
    }
    let mut shutdown_handles: Vec<thread::JoinHandle<()>> = Vec::new();
    for (endpoint, listener) in endpoints {
        let engine = engine.clone();
        let provider = Arc::clone(&provider);
        let is_operator = matches!(endpoint, Endpoint::Trusted(Actor::Operator));
        let handle = thread::spawn(move || listen(listener, endpoint, &engine, &provider));
        if !is_operator {
            shutdown_handles.push(handle);
        }
    }
    let provider_runtime = projection.as_ref().map(|_| {
        loaded_provider_view(
            offline_omp.as_ref(),
            codex_cfg.as_ref(),
            agy_cfg.as_ref(),
            claude_cfg.as_ref(),
        )
    });
    if !engine.restore_quarantined()
        && (offline_omp.is_some()
            || codex_cfg.is_some()
            || agy_cfg.is_some()
            || claude_cfg.is_some()
            || engine.connect()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_run)",
                [],
                |r| r.get::<_, bool>(0),
            )?)
    {
        let managed_engine = engine.clone();
        let managed_fake = Arc::clone(&provider);
        let managed_state = state.clone();
        let agent_socket = ready["agent"].as_str().map(PathBuf::from);
        thread::spawn(move || {
            if let Err(error) = crate::provider_runs::supervise_multi(
                managed_engine,
                managed_fake,
                crate::provider_runs::SupervisorRuntime {
                    omp: offline_omp,
                    codex: codex_cfg,
                    antigravity: agy_cfg,
                    claude: claude_cfg,
                    agent_socket,
                },
                &managed_state,
            ) {
                tracing::error!(error = %format!("{error:#}"), "provider supervision stopped; unresolved runs remain fenced");
            }
        });
    }
    if !engine.restore_quarantined() {
        let operations_engine = engine.clone();
        shutdown_handles.push(thread::spawn(move || {
            run_scheduled(operations_engine, &SHUTDOWN_REQUESTED)
        }));
    }
    if let (Some((app_home, _)), Some((_, epoch, legacy))) = (&projection, &app_binding) {
        let (app_home, epoch, legacy) = (app_home.clone(), epoch.clone(), *legacy);
        let engine = engine.clone();
        let provider = Arc::clone(&provider);
        shutdown_handles.push(thread::spawn(move || {
            while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                process_app_spool(&app_home, &engine, &provider, &epoch, legacy);
                thread::sleep(Duration::from_millis(50));
            }
        }));
    }
    if let (Some((path, observer)), Some((_, epoch, _)), Some(provider_runtime)) =
        (projection, &app_binding, provider_runtime)
    {
        let epoch = epoch.clone();
        let engine = engine.clone();
        let state = state.clone();
        let (refresh, refreshes) = mpsc::sync_channel(1);
        let observer = observer.map(|config| Arc::new(config) as Arc<dyn TerminalObserver>);
        let status = Arc::new(Mutex::new(WatchStatus::default()));
        if let Some(watch) = observer.clone() {
            let watch_status = Arc::clone(&status);
            thread::spawn(move || watch.watch_invalidations(refresh, &watch_status));
        }
        thread::spawn(move || {
            while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                let observation = observer.as_ref().map_or_else(
                    || Observation {
                        state: "not_configured",
                        panes: Vec::new(),
                    },
                    |watch| watch.snapshot(),
                );
                let status = *status.lock().expect("watch status lock");
                if let Err(error) = publish(
                    &path,
                    &engine,
                    observation,
                    status,
                    &epoch,
                    &provider_runtime,
                    &state,
                ) {
                    tracing::warn!(error = %format!("{error:#}"), "projection update failed");
                }
                if observer.is_none() {
                    thread::sleep(Duration::from_secs(1));
                } else if refreshes.recv_timeout(Duration::from_secs(1)).is_ok() {
                    thread::sleep(Duration::from_millis(150));
                }
            }
        });
    }
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
    println!("{ready}");
    std::io::stdout().flush()?;
    while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        if !engine.restore_quarantined() {
            engine.drive_one(provider.as_ref())?;
        }
        thread::sleep(Duration::from_millis(50));
    }
    for handle in shutdown_handles {
        let _ = handle.join();
    }
    Ok(())
}

struct ActiveGuard<'a> {
    active: &'a Mutex<std::collections::HashSet<String>>,
    id: String,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

// SQLite is the queue. The in-process set only avoids selecting the same
// planned row in both workers before T2 makes the durable claim.
fn run_scheduled(engine: Engine, shutdown: &'static AtomicBool) {
    let active = Mutex::new(std::collections::HashSet::new());
    thread::scope(|scope| {
        for _ in 0..crate::git_operations::ASYNC_EXECUTORS {
            scope.spawn(|| {
                while !shutdown.load(Ordering::SeqCst) {
                    let job = (|| -> Result<_> {
                        crate::git_operations::failpoint("async_dispatch_paused")?;
                        if let Err(error) = crate::verification::automatic::admit_next(&engine) {
                            tracing::error!(error = %format!("{error:#}"), "could not plan automatic verification");
                        }
                        crate::git_operations::failpoint("automatic_claim_paused")?;
                        let candidates = crate::git_operations::scheduled(&engine)?;
                        let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
                        Ok(candidates
                            .into_iter()
                            .find(|(id, _)| active.insert(id.clone())))
                    })();
                    match job {
                        Ok(Some((id, accepted))) => {
                            let _guard = ActiveGuard {
                                active: &active,
                                id: id.clone(),
                            };
                            if let Err(error) =
                                crate::git_operations::drive_scheduled(&engine, &id, accepted)
                            {
                                tracing::error!(
                                    operation_id = %id,
                                    error = %format!("{error:#}"),
                                    "could not record scheduled operation disposition"
                                );
                            }
                        }
                        _ => thread::sleep(Duration::from_millis(100)),
                    }
                }
            });
        }
    });
}

fn process_app_spool(
    app_home: &Path,
    engine: &Engine,
    provider: &FakeProvider,
    epoch: &str,
    legacy: bool,
) {
    let claimed = app_home.join("operator-spool.processing");
    if !matches!(claimed.try_exists(), Ok(false)) {
        return;
    }
    let spool = app_home.join("operator-spool.json");
    if fs::rename(&spool, &claimed).is_err() {
        return;
    }
    let result = (|| {
        fs::File::open(app_home)?.sync_all()?;
        let reply = consume_app_spool(&claimed, engine, provider, epoch, legacy)?;
        if let Some(reply) = reply {
            if reply["publisher_epoch"] == epoch {
                let mut file = tempfile::NamedTempFile::new_in(app_home)?;
                serde_json::to_writer(file.as_file_mut(), &reply)?;
                file.as_file().sync_all()?;
                file.persist(app_home.join("operator-app-receipt.json"))?;
            }
            let mut file = tempfile::NamedTempFile::new_in(app_home)?;
            serde_json::to_writer(file.as_file_mut(), &reply)?;
            file.as_file().sync_all()?;
            file.persist(app_home.join("operator-receipt.json"))?;
            fs::File::open(app_home)?.sync_all()?;
            if reply["error"]["code"] == "OUTCOME_UNKNOWN" {
                return Ok(());
            }
        }
        fs::remove_file(&claimed)?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(error) = result {
        tracing::error!(error = %format!("{error:#}"), "operator spool outcome unresolved; ingress held");
    }
}

pub(crate) fn now_ms() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}

fn consume_app_spool(
    claimed: &Path,
    engine: &Engine,
    provider: &FakeProvider,
    epoch: &str,
    legacy: bool,
) -> Result<Option<Value>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(claimed)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != caor_runtime::sys::effective_uid()
        || meta.permissions().mode() & 0o022 != 0
        || meta.len() > MAX_COMMAND as u64
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_COMMAND as u64 + 1).read_to_end(&mut bytes)?;
    let Some(mut packet) = (bytes.len() <= MAX_COMMAND)
        .then(|| serde_json::from_slice::<Value>(&bytes).ok())
        .flatten()
    else {
        return Ok(Some(failure(
            None,
            "INVALID_REQUEST",
            "invalid operator spool JSON",
        )));
    };
    let packet_epoch = packet
        .as_object_mut()
        .and_then(|p| p.remove("publisher_epoch"));
    let expires_at = packet
        .as_object_mut()
        .and_then(|p| p.remove("expires_at_ms"));
    let request_id = packet["request_id"].as_str().map(str::to_owned);
    let bound = packet_epoch.is_some() || expires_at.is_some();
    let mut reply = if engine.restore_quarantined() {
        failure(
            request_id.as_deref(),
            "RESTORE_QUARANTINED",
            "restored state is read-only",
        )
    } else if bound {
        let now = now_ms()?;
        let valid = expires_at
            .as_ref()
            .and_then(Value::as_u64)
            .is_some_and(|expires| u128::from(expires) > now && u128::from(expires) <= now + 4000);
        if packet_epoch.as_ref().and_then(Value::as_str) != Some(epoch) || !valid {
            failure(
                request_id.as_deref(),
                "STALE_PUBLISHER",
                "request was not dispatched by this publisher",
            )
        } else {
            dispatch_app_request(engine, provider, packet)
        }
    } else if legacy {
        dispatch_app_request(engine, provider, packet)
    } else {
        failure(
            request_id.as_deref(),
            "STALE_PUBLISHER",
            "unbound legacy spool request was not dispatched",
        )
    };
    if bound {
        reply["publisher_epoch"] = packet_epoch.unwrap_or(Value::Null);
    }
    Ok(Some(reply))
}

fn dispatch_app_request(engine: &Engine, provider: &FakeProvider, packet: Value) -> Value {
    let request_id = packet["request_id"].as_str().map(str::to_owned);
    let Ok(request) = serde_json::from_value::<Request>(packet) else {
        return failure(
            request_id.as_deref(),
            "INVALID_REQUEST",
            "invalid operator command",
        );
    };
    dispatch_trusted_operator(engine, provider, request)
}

fn dispatch_trusted_operator(engine: &Engine, provider: &FakeProvider, request: Request) -> Value {
    crate::operator_ipc::dispatch(
        engine,
        provider,
        request,
        crate::protocol::CompletionMode::Wait,
    )
}

fn listen(listener: UnixListener, endpoint: Endpoint, engine: &Engine, provider: &FakeProvider) {
    if matches!(endpoint, Endpoint::Trusted(Actor::Operator)) {
        crate::operator_ipc::listen(listener, engine, provider);
        return;
    }
    const TOOL_WORKERS: usize = 4;
    const TOOL_BACKLOG: usize = 8;
    let (tx, rx) = std::sync::mpsc::sync_channel::<UnixStream>(TOOL_BACKLOG);
    let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
    std::thread::scope(|scope| {
        for _ in 0..TOOL_WORKERS {
            let rx = std::sync::Arc::clone(&rx);
            scope.spawn(move || {
                while let Ok(stream) = rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
                    if let Err(error) = serve_one(stream, endpoint, engine, provider) {
                        tracing::debug!(error = %error, "tool connection closed");
                    }
                }
            });
        }
        drop(rx);
        let _ = listener.set_nonblocking(true);
        while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    if let Err(error) = crate::operator_ipc::check_peer(&stream) {
                        tracing::warn!(error = %error, "rejected tool IPC peer");
                        continue;
                    }
                    if let Err(std::sync::mpsc::TrySendError::Full(stream)) = tx.try_send(stream) {
                        crate::operator_ipc::reject_busy(&stream);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::error!(error = %error, "tool listener closed");
                    break;
                }
            }
        }
        drop(tx);
    });
}

fn serve_one(
    stream: UnixStream,
    endpoint: Endpoint,
    engine: &Engine,
    provider: &FakeProvider,
) -> Result<()> {
    let reply = match crate::operator_ipc::read_frame(
        &stream,
        MAX_COMMAND,
        crate::operator_ipc::FRAME_TIME,
    ) {
        Ok(line) => serve_agent_command(&line, endpoint, engine, provider),
        Err(_) => failure(None, "INVALID_REQUEST", "expected one bounded JSON line"),
    };
    crate::operator_ipc::reply(&stream, &reply)
}

fn serve_agent_command(
    line: &[u8],
    endpoint: Endpoint,
    engine: &Engine,
    provider: &FakeProvider,
) -> Value {
    let result = match endpoint {
        Endpoint::Trusted(actor) => {
            serde_json::from_slice(line).map(|request| engine.handle(actor, request, provider))
        }
        Endpoint::ScopedAgent => {
            serde_json::from_slice(line).map(|request| engine.handle_scoped(request, provider))
        }
    };
    match result {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => {
            tracing::error!(error = %format!("{error:#}"), "dispatch failed");
            failure(
                None,
                "UNAVAILABLE",
                "engine could not commit or inspect this request",
            )
        }
        Err(_) => failure(None, "INVALID_REQUEST", "invalid command JSON or fields"),
    }
}
