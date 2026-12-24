use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use caor_protocol::judgment::{
    CriterionScore, EngineVerdict, JudgmentCandidate, JudgmentCriterion, JudgmentError,
    JudgmentMode, JudgmentProvider, JudgmentRequest, JudgmentResult, RuntimeTypeSafeSpec,
};
pub use caor_runtime::typesafe;

/// Curated TypeSafe / System One style decision endpoint presets exposed to the UI.
/// CAOR intentionally does not fall back to chat LLM models for structured judgment.
pub fn provider_presets() -> Value {
    serde_json::json!([
        {
            "id": "typesafe_cloud",
            "label": "TypeSafe Cloud (System One)",
            "endpoint_url": "https://api.typesafe.ai/v1/systemone",
            "model": "jev-latest",
            "note": "Official TypeSafe decision API (noul/choice/score)."
        },
        {
            "id": "cloudflare_systemone",
            "label": "Workers AI / SystemOne-compat",
            "endpoint_url": "",
            "model": "typesafe/jev-1.13",
            "note": "Enter your HTTPS SystemOne-compatible endpoint URL."
        },
        {
            "id": "local_compat",
            "label": "Local SystemOne-compat",
            "endpoint_url": "http://127.0.0.1:8080/v1/systemone",
            "model": "jev-latest",
            "note": "Loopback endpoint for offline testing or self-hosted decision server."
        },
        {
            "id": "custom",
            "label": "Custom endpoint",
            "endpoint_url": "",
            "model": "",
            "note": "Any HTTPS (or localhost HTTP) endpoint implementing the TypeSafe contract."
        }
    ])
}

/// Loads the configured TypeSafe-style judge spec from `<state>/runtime-config.json`.
pub fn load_spec_from_state(state_root: &std::path::Path) -> Option<RuntimeTypeSafeSpec> {
    let cfg_path = state_root.join("runtime-config.json");
    let raw: Value = std::fs::read(&cfg_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
    serde_json::from_value(raw.get("typesafe")?.clone()).ok()
}

/// Single shared factory used by `judge.evaluate` and `race.resolve`.
pub fn resolve_provider(
    engine: &crate::engine::Engine,
) -> Option<std::sync::Arc<dyn JudgmentProvider>> {
    engine.judgment_provider.clone().or_else(|| {
        let spec = load_spec_from_state(engine.state_root())?;
        let provider = typesafe::TypeSafeProvider::new(spec).ok()?;
        Some(std::sync::Arc::new(provider) as std::sync::Arc<dyn JudgmentProvider>)
    })
}

/// Returns the judgment provider for stalled-attempt classification ONLY when the
/// operator has explicitly enabled `classify_stalled_attempts` in config.
pub fn resolve_liveness_classifier(
    engine: &crate::engine::Engine,
) -> Option<std::sync::Arc<dyn JudgmentProvider>> {
    let spec = load_spec_from_state(engine.state_root())?;
    if !spec.classify_stalled_attempts {
        return None;
    }
    engine.judgment_provider.clone().or_else(|| {
        let provider = typesafe::TypeSafeProvider::new(spec).ok()?;
        Some(std::sync::Arc::new(provider) as std::sync::Arc<dyn JudgmentProvider>)
    })
}

/// Operator UI update payload for host-side TypeSafe Judge settings.
/// Credentials are stored strictly in `<state>/secrets/typesafe.key` (mode 0600)
/// and are never written to SQLite, logs, receipts, or returned in full.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TypeSafeConfigUpdate {
    #[serde(default)]
    pub provider_preset: Option<String>,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_key: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub abstain_confidence_threshold: Option<f64>,
    #[serde(default)]
    pub classify_stalled_attempts: Option<bool>,
}

pub fn secret_key_path(state_root: &std::path::Path) -> PathBuf {
    state_root.join("secrets").join("typesafe.key")
}

fn mask_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 6 {
        return "••••••".into();
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}•••{suffix}")
}

pub fn status_from_state(state_root: &std::path::Path, has_runtime_provider: bool) -> Value {
    let cfg_path = state_root.join("runtime-config.json");
    let cfg_json: Value = std::fs::read(&cfg_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let ts = cfg_json.get("typesafe");
    let defaults = RuntimeTypeSafeSpec::default();
    let provider_preset = ts
        .and_then(|v| v.get("provider_preset"))
        .and_then(Value::as_str)
        .unwrap_or(&defaults.provider_preset);
    let classify_stalled_attempts = ts
        .and_then(|v| v.get("classify_stalled_attempts"))
        .and_then(Value::as_bool)
        .unwrap_or(defaults.classify_stalled_attempts);
    let endpoint_url = ts
        .and_then(|v| v.get("endpoint_url"))
        .and_then(Value::as_str)
        .unwrap_or(&defaults.endpoint_url);
    let model = ts
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str)
        .unwrap_or(&defaults.model);
    let timeout_secs = ts
        .and_then(|v| v.get("timeout_secs"))
        .and_then(Value::as_u64)
        .unwrap_or(defaults.timeout_secs);
    let abstain_threshold = ts
        .and_then(|v| v.get("abstain_confidence_threshold"))
        .and_then(Value::as_f64)
        .unwrap_or(defaults.abstain_confidence_threshold);

    let key_file_cfg = ts
        .and_then(|v| v.get("api_key_file"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| secret_key_path(state_root));
    let file_key = std::fs::read_to_string(&key_file_cfg)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let env_name = ts
        .and_then(|v| v.get("api_key_env"))
        .and_then(Value::as_str)
        .unwrap_or("TYPESAFE_API_KEY");
    let env_key = if file_key.is_none() && !env_name.trim().is_empty() {
        std::env::var(env_name)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let (configured, key_source, key_preview) = if let Some(k) = file_key {
        (true, "file", Some(mask_key(&k)))
    } else if let Some(k) = env_key {
        (true, "env", Some(mask_key(&k)))
    } else if has_runtime_provider {
        (true, "runtime", None)
    } else {
        (false, "none", None)
    };

    serde_json::json!({
        "configured": configured,
        "provider_preset": provider_preset,
        "endpoint_url": endpoint_url,
        "model": model,
        "timeout_secs": timeout_secs,
        "abstain_confidence_threshold": abstain_threshold,
        "classify_stalled_attempts": classify_stalled_attempts,
        "key_source": key_source,
        "key_preview": key_preview,
        "presets": provider_presets(),
    })
}

pub fn save_from_ui(
    state_root: &std::path::Path,
    update: &TypeSafeConfigUpdate,
) -> Result<(RuntimeTypeSafeSpec, Value), JudgmentError> {
    use std::os::unix::fs::PermissionsExt;

    let cfg_path = state_root.join("runtime-config.json");
    let mut cfg_json: Value = match std::fs::read(&cfg_path) {
        Ok(bytes) => {
            let parsed: Value = serde_json::from_slice(&bytes).map_err(|e| {
                JudgmentError::new(
                    "INVALID_CONFIG",
                    format!("runtime-config.json is invalid JSON: {e}"),
                )
            })?;
            if !parsed.is_object() {
                return Err(JudgmentError::new(
                    "INVALID_CONFIG",
                    "runtime-config.json must be a JSON object",
                ));
            }
            parsed
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => {
            return Err(JudgmentError::new(
                "UNAVAILABLE",
                format!("failed to read runtime-config.json: {e}"),
            ));
        }
    };
    let existing: RuntimeTypeSafeSpec = match cfg_json.get("typesafe").cloned() {
        Some(v) => serde_json::from_value(v).map_err(|e| {
            JudgmentError::new(
                "INVALID_CONFIG",
                format!("runtime-config.json typesafe section is invalid: {e}"),
            )
        })?,
        None => RuntimeTypeSafeSpec::default(),
    };

    let key_path = secret_key_path(state_root);
    let new_key: Option<&str> = if update.clear_key {
        None
    } else {
        update
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if let Some(trimmed) = new_key
        && trimmed.chars().any(char::is_control)
    {
        return Err(JudgmentError::new(
            "INVALID_REQUEST",
            "API key contains forbidden control characters",
        ));
    }

    let will_have_key_file = if update.clear_key {
        false
    } else if new_key.is_some() {
        true
    } else {
        key_path.is_file()
    };

    let provider_preset = update
        .provider_preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.provider_preset)
        .to_owned();
    let endpoint_url = update
        .endpoint_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.endpoint_url)
        .to_owned();
    let model = update
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&existing.model)
        .to_owned();
    let timeout_secs = update.timeout_secs.unwrap_or(existing.timeout_secs);
    let abstain_confidence_threshold = update
        .abstain_confidence_threshold
        .unwrap_or(existing.abstain_confidence_threshold);
    let classify_stalled_attempts = update
        .classify_stalled_attempts
        .unwrap_or(existing.classify_stalled_attempts);

    let spec = RuntimeTypeSafeSpec {
        provider_preset,
        endpoint_url,
        model,
        api_key_file: if update.clear_key {
            None
        } else if will_have_key_file {
            Some(key_path.clone())
        } else {
            existing.api_key_file
        },
        api_key_env: if update.clear_key || will_have_key_file {
            None
        } else {
            existing
                .api_key_env
                .or_else(|| Some("TYPESAFE_API_KEY".into()))
        },
        timeout_secs,
        abstain_confidence_threshold,
        classify_stalled_attempts,
    };

    // Validate the full spec BEFORE mutating or deleting the stored API key.
    typesafe::TypeSafeProvider::new(spec.clone())?;

    if update.clear_key {
        match std::fs::remove_file(&key_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(JudgmentError::new(
                    "UNAVAILABLE",
                    format!("failed to remove stored TypeSafe API key: {e}"),
                ));
            }
        }
    } else if let Some(trimmed) = new_key {
        let secrets_dir = state_root.join("secrets");
        std::fs::create_dir_all(&secrets_dir)
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
        std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
        let mut tmp = tempfile::NamedTempFile::new_in(&secrets_dir)
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
        use std::io::Write;
        tmp.write_all(trimmed.as_bytes())
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
        tmp.persist(&key_path)
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
    }

    if let Some(obj) = cfg_json.as_object_mut() {
        obj.insert(
            "typesafe".into(),
            serde_json::to_value(&spec)
                .map_err(|e| JudgmentError::new("INVALID_REQUEST", e.to_string()))?,
        );
    }
    let bytes = serde_json::to_vec_pretty(&cfg_json)
        .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
    let mut tmp_cfg = tempfile::NamedTempFile::new_in(state_root)
        .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
    std::fs::set_permissions(tmp_cfg.path(), std::fs::Permissions::from_mode(0o600))
        .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
    {
        use std::io::Write;
        tmp_cfg
            .write_all(&bytes)
            .and_then(|_| tmp_cfg.as_file().sync_all())
            .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;
    }
    tmp_cfg
        .persist(&cfg_path)
        .map_err(|e| JudgmentError::new("UNAVAILABLE", e.to_string()))?;

    let has_runtime_provider = will_have_key_file
        || spec
            .api_key_env
            .as_deref()
            .is_some_and(|env| std::env::var_os(env).is_some_and(|v| !v.is_empty()));
    let status = status_from_state(state_root, has_runtime_provider);
    Ok((spec, status))
}

#[cfg(test)]
mod config_tests {
    use super::{TypeSafeConfigUpdate, save_from_ui};

    #[test]
    fn save_from_ui_fails_closed_on_corrupt_runtime_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("runtime-config.json");
        std::fs::write(&cfg_path, "{ not valid json").unwrap();

        let err = save_from_ui(dir.path(), &TypeSafeConfigUpdate::default()).unwrap_err();
        assert_eq!(err.code, "INVALID_CONFIG");
        // Corrupt file must not be overwritten.
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            "{ not valid json"
        );

        // Non-object JSON must fail closed.
        std::fs::write(&cfg_path, "[]").unwrap();
        let err = save_from_ui(dir.path(), &TypeSafeConfigUpdate::default()).unwrap_err();
        assert_eq!(err.code, "INVALID_CONFIG");
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "[]");

        // Invalid typesafe section must fail closed.
        std::fs::write(&cfg_path, r#"{"typesafe":"bad"}"#).unwrap();
        let err = save_from_ui(dir.path(), &TypeSafeConfigUpdate::default()).unwrap_err();
        assert_eq!(err.code, "INVALID_CONFIG");
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            r#"{"typesafe":"bad"}"#
        );
    }

    #[test]
    fn save_from_ui_persists_preset_and_liveness_toggle_without_leaking_key() {
        let dir = tempfile::tempdir().unwrap();
        let (spec, status) = save_from_ui(
            dir.path(),
            &TypeSafeConfigUpdate {
                provider_preset: Some("local_compat".into()),
                endpoint_url: Some("http://127.0.0.1:8080/v1/systemone".into()),
                model: Some("jev-test".into()),
                api_key: Some("ts_secret_value_1234".into()),
                classify_stalled_attempts: Some(true),
                abstain_confidence_threshold: Some(0.75),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(spec.provider_preset, "local_compat");
        assert!(spec.classify_stalled_attempts);
        assert_eq!(status["provider_preset"], "local_compat");
        assert_eq!(status["classify_stalled_attempts"], true);
        assert!(status["presets"].as_array().is_some_and(|a| a.len() >= 3));
        assert!(!status.to_string().contains("ts_secret_value_1234"));
        let loaded = super::load_spec_from_state(dir.path()).unwrap();
        assert_eq!(loaded.provider_preset, "local_compat");
        assert!(loaded.classify_stalled_attempts);
        let cfg_raw = std::fs::read_to_string(dir.path().join("runtime-config.json")).unwrap();
        assert!(!cfg_raw.contains("ts_secret_value_1234"));
    }
}
