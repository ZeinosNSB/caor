//! Low-level OS, subprocess, and Unix IPC primitives for CAOR.
//!
//! This crate intentionally has zero `rusqlite` dependency so process and
//! descriptor primitives cannot hold SQLite transactions across blocking I/O.
pub mod hc;
pub mod managed;
pub mod process;
pub mod sys;
pub mod typesafe;
pub mod verification;
