use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Value, json};

pub fn relay_ledger(state: &Path, total: u64, per_run: u64) -> Value {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("omp-budget.json"));
    let unavailable = json!({"state":"unavailable"});
    let (used, initialized) = match file {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (0, false),
        Err(_) => return unavailable,
        Ok(file) => {
            if !file.metadata().is_ok_and(|meta| meta.is_file()) {
                return unavailable;
            }
            // The relay publishes the ledger by atomic replacement. Its
            // descriptor is a snapshot and this view never takes the lock.
            let mut bytes = Vec::new();
            if file.take(257).read_to_end(&mut bytes).is_err() || bytes.len() > 256 {
                return unavailable;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                return unavailable;
            };
            let Some(used) = value["total_posts"]
                .as_u64()
                .filter(|used| *used < (1 << 53))
            else {
                return unavailable;
            };
            (used, true)
        }
    };
    let remaining = total.saturating_sub(used);
    let status = if !initialized {
        "not_created"
    } else if remaining == 0 {
        "exhausted"
    } else {
        "available"
    };
    json!({"state":status, "used":used, "remaining":remaining, "next_run":remaining.min(per_run)})
}

#[derive(Clone, Copy)]
pub enum RelayBudgetStatus {
    Exhausted,
    Unobserved,
}

pub fn relay_budget_status(state: &Path, total: u64, per_run: u64) -> Option<RelayBudgetStatus> {
    match relay_ledger(state, total, per_run)["state"].as_str() {
        Some("exhausted") => Some(RelayBudgetStatus::Exhausted),
        Some("unavailable") => Some(RelayBudgetStatus::Unobserved),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::fs;

    #[test]
    fn relay_projection_uses_the_persisted_counter_without_opening_unsafe_targets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path();
        let file = state.join("omp-budget.json");
        assert_eq!(relay_ledger(state, 12, 5)["state"], "not_created");
        assert!(!file.exists());

        fs::write(&file, b"{\"total_posts\":9}")?;
        assert_eq!(
            relay_ledger(state, 12, 5),
            json!({
                "state":"available", "used":9, "remaining":3, "next_run":3,
            })
        );
        assert_eq!(relay_ledger(state, 8, 5)["state"], "exhausted");
        assert_eq!(fs::read(&file)?, b"{\"total_posts\":9}");

        fs::write(&file, b"{\"total_posts\":-1}")?;
        assert_eq!(relay_ledger(state, 12, 5)["state"], "unavailable");
        fs::write(&file, [b' '; 257])?;
        assert_eq!(relay_ledger(state, 12, 5)["state"], "unavailable");
        let other = state.join("canary");
        fs::write(&other, b"{\"total_posts\":9}")?;
        fs::remove_file(&file)?;
        std::os::unix::fs::symlink(&other, &file)?;
        assert_eq!(relay_ledger(state, 12, 5)["state"], "unavailable");
        Ok(())
    }
}
