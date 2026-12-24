//! OMP runtime configuration and validation.
//!
//! Native execution runs directly through [`crate::omp_acp`] (`omp --mode acp`
//! with `caor mcp-scoped` and `WorkerBroker`). The legacy Bun relay
//! (`omp_relay.ts`) and JS extension files (`providers/*.ts`) have been removed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};

use crate::Observation;
use crate::provider_runs::Run;
use caor_engine::engine::{Engine, FakeProvider};
use caor_engine::protocol::ProviderId;
use caor_runtime::process::resolve_executable;

pub use caor_engine::runtime_specs::RuntimeOmpSpec;

/// Placeholder for the removed legacy OMP Bun-relay invocation type.
/// Native OMP runs use [`crate::omp_acp::AcpInvocation`].
pub struct Invocation;

impl crate::ProviderInvocation for Invocation {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Omp
    }
    fn grant_id(&self) -> i64 {
        0
    }
    fn attempt_id(&self) -> Option<i64> {
        None
    }
    fn cli_version(&self) -> Result<&str> {
        Ok("unobserved")
    }
    fn observe(&mut self, _stop_requested: bool) -> Result<Observation> {
        Ok(Observation::Finished {
            state: "stopped",
            reason: "legacy_removed",
            code: None,
        })
    }
    fn start_turn(&mut self) -> Result<()> {
        Ok(())
    }
    fn close_control(&mut self, _reason: &'static str) {}
}

#[derive(Clone)]
pub struct Config {
    rehearsal: Option<(PathBuf, bool)>,
    runtime: Option<RuntimeOmpSpec>,
    pub auto_dispatch: bool,
    pub pinned_upstream: bool,
}

impl Config {
    pub fn new(omp: &Path, bun: &Path) -> Result<Self> {
        let omp = omp
            .canonicalize()
            .context("locate the installed OMP entry point")?;
        let packages = omp
            .ancestors()
            .nth(4)
            .context("expected OMP under its node_modules directory")?;
        ensure!(
            omp == packages.join("@oh-my-pi/pi-coding-agent/dist/cli.js") && omp.is_file(),
            "expected the installed OMP CLI package entry point"
        );
        let bun = bun
            .canonicalize()
            .context("locate the installed Bun binary")?;
        ensure!(bun.is_file(), "expected an installed Bun binary");
        Ok(Self {
            rehearsal: None,
            runtime: None,
            auto_dispatch: false,
            pinned_upstream: false,
        })
    }

    pub fn from_runtime(mut spec: RuntimeOmpSpec) -> Result<Self> {
        ensure!(
            matches!(
                spec.mode.as_str(),
                "managed_offline" | "authenticated" | "native"
            ),
            "omp.mode must be 'managed_offline', 'authenticated', or 'native'"
        );
        ensure!(
            (1..=64).contains(&spec.max_requests_per_run),
            "omp.max_requests_per_run must be 1..=64"
        );
        ensure!(
            (1..=256).contains(&spec.max_requests_total),
            "omp.max_requests_total must be 1..=256"
        );
        ensure!(
            (1..=120).contains(&spec.request_timeout_secs),
            "omp.request_timeout_secs must be 1..=120"
        );
        ensure!(
            (10..=1800).contains(&spec.session_timeout_secs),
            "omp.session_timeout_secs must be 10..=1800"
        );
        ensure!(
            (64..=8192).contains(&spec.max_output_tokens),
            "omp.max_output_tokens must be 64..=8192"
        );
        if spec.model.as_deref().is_some_and(|m| !m.is_empty()) {
            spec.upstream_model()?;
        }
        ensure!(
            spec.context_window > spec.max_output_tokens,
            "omp.context_window must exceed max_output_tokens"
        );
        if spec.mode == "authenticated" {
            ensure!(
                spec.mock_relay_socket.is_none(),
                "omp.mock_relay_socket requires managed_offline mode"
            );
            let models = spec
                .models_yml
                .as_ref()
                .context("omp.models_yml is required in authenticated mode")?;
            let canon = models
                .canonicalize()
                .context("canonicalize omp.models_yml")?;
            ensure!(canon.is_file(), "omp.models_yml must be a regular file");
            spec.models_yml = Some(canon);
        } else if spec.mode != "native" {
            ensure!(
                spec.expected_upstream_url.is_none(),
                "omp.expected_upstream_url requires authenticated mode"
            );
        }
        let omp = match &spec.omp_executable {
            Some(path) => {
                ensure!(
                    path.is_absolute(),
                    "omp.omp_executable must be an absolute path"
                );
                path.clone()
            }
            None => resolve_executable(None, "omp")?,
        };
        if spec.mode == "native" {
            let auto_dispatch = spec.auto_dispatch.unwrap_or(false);
            return Ok(Self {
                rehearsal: None,
                runtime: Some(spec),
                auto_dispatch,
                pinned_upstream: false,
            });
        }
        let bun = resolve_executable(spec.bun_executable.as_deref(), "bun")?;
        let mut cfg = Self::new(&omp, &bun)?;
        cfg.auto_dispatch = spec.auto_dispatch.unwrap_or(spec.mode == "managed_offline");
        cfg.runtime = Some(spec);
        Ok(cfg)
    }

    pub fn uses_read_only_rehearsal(&self) -> bool {
        self.rehearsal.is_some()
    }

    pub fn runtime_spec(&self) -> Option<&RuntimeOmpSpec> {
        self.runtime.as_ref()
    }

    pub fn with_rehearsal(mut self, root: PathBuf, authenticated: bool) -> Self {
        self.rehearsal = Some((root, authenticated));
        self
    }

    pub fn launch(
        &self,
        _state: &Path,
        _run: Run,
        _engine: Engine,
        _fake: Arc<FakeProvider>,
    ) -> Result<Invocation> {
        bail!(
            "legacy OMP Bun relay/JS extensions have been removed; use omp.mode = \"native\" (ACP + mcp-scoped)"
        )
    }
}
