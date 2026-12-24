//! Provider adapters (`omp`, `codex`, `antigravity`, `claude`), MCP server bridge,
//! worker broker, JSON-RPC session binding, and supervisor run execution.

use caor_engine::protocol::ProviderId;
pub use caor_engine::provider_catalog::{
    ANTIGRAVITY_REFERENCE_VERSION, CLAUDE_REFERENCE_VERSION, CODEX_REFERENCE_VERSION, LAUNCH_ARGS,
    SUPERVISOR_PROMPT, WORKER_PROMPT, supervisor_tools,
};

pub mod antigravity;
pub mod binding;
pub mod claude;
pub mod codex;
pub mod mcp;
pub mod omp;
pub mod omp_acp;
mod omp_driver;
pub mod provider_runs;
mod worker_broker;

pub use omp_driver::run as run_omp_driver;

/// Unified lifecycle observation produced by every provider adapter invocation.
pub enum Observation {
    Pending,
    Ready(String),
    ScopeVerified,
    Finished {
        state: &'static str,
        reason: &'static str,
        code: Option<i32>,
    },
}

/// Common lifecycle contract implemented by every active provider invocation.
pub trait ProviderInvocation {
    fn provider_id(&self) -> ProviderId;
    fn provider_name(&self) -> &'static str {
        self.provider_id().name()
    }
    fn grant_id(&self) -> i64;
    fn attempt_id(&self) -> Option<i64>;
    fn cli_version(&self) -> anyhow::Result<&str>;
    fn reported_model(&self) -> Option<&str> {
        None
    }
    fn bound_scope(&self, _db: &rusqlite::Connection) -> anyhow::Result<bool> {
        Ok(true)
    }
    fn observe(&mut self, stop_requested: bool) -> anyhow::Result<Observation>;
    fn start_turn(&mut self) -> anyhow::Result<()>;
    fn close_control(&mut self, reason: &'static str);
}
