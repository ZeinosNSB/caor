//! Core durable state machine, SQLite storage, Git operations, verification,
//! scheduling, and command dispatch for CAOR.
//!
//! This crate intentionally has zero dependency on provider adapters, daemon
//! service loops, or Unix IPC transport.

pub mod activity;
pub mod automation;
#[path = "storage/backup_bundle.rs"]
pub mod backup_bundle;
pub mod engine;
pub mod findings;
#[path = "git/delivery/mod.rs"]
pub mod git_delivery;
#[path = "git/integration.rs"]
pub mod git_integration;
#[path = "git/operations/mod.rs"]
pub mod git_operations;
pub mod history;
pub mod intervention;
pub mod judgment;
pub mod liveness;
#[path = "storage/maintenance.rs"]
pub mod maintenance;
pub mod operator_lifecycle;
pub mod profiles;
pub mod prompt_composer;
pub mod protocol;
pub mod provider_catalog;
pub mod provider_run_store;
pub mod race;
pub mod recovery;
#[path = "storage/relay_budget.rs"]
pub mod relay_budget;
pub mod role_registry;
pub mod runtime_specs;
pub mod scheduler;
pub mod supervisor_continuation;
pub mod verification;
pub mod worker_roles;
