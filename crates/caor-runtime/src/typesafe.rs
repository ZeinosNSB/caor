use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::time::Duration;

use serde_json::{Map, Value, json};

use caor_protocol::judgment::{
    CriterionScore, EngineVerdict, JudgmentError, JudgmentProvider, JudgmentRequest,
    JudgmentResult, RuntimeTypeSafeSpec,
};

const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const EVIDENCE_SUFFICIENT_MIN: f64 = 0.50;

pub struct TypeSafeProvider {
    spec: RuntimeTypeSafeSpec,
}

impl TypeSafeProvider {
    pub fn new(spec: RuntimeTypeSafeSpec) -> Result<Self, JudgmentError> {
        if !(1..=60).contains(&spec.timeout_secs) {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "typesafe.timeout_secs must be 1..=60",
            ));
        }
        if !spec.abstain_confidence_threshold.is_finite()
            || !(0.0..=1.0).contains(&spec.abstain_confidence_threshold)
        {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "typesafe.abstain_confidence_threshold must be 0.0..=1.0",
            ));
        }
        let endpoint = spec.endpoint_url.trim();
        if !endpoint.starts_with("https://") && !is_loopback_http(endpoint) {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "typesafe.endpoint_url must use https:// (or http://127.0.0.1 / http://localhost for local tests)",
            ));
        }
        if spec.model.trim().is_empty() {
            return Err(JudgmentError::new(
                "INVALID_REQUEST",
                "typesafe.model must not be empty",
            ));
        }
        Ok(Self { spec })
    }

    fn resolve_api_key(&self) -> Result<String, JudgmentError> {
        let key = if let Some(ref path) = self.spec.api_key_file {
            let raw = fs::read_to_string(path).map_err(|_| {
                JudgmentError::new(
                    "MISSING_CREDENTIALS",
                    "failed to read typesafe.api_key_file",
                )
            })?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(JudgmentError::new(
                    "MISSING_CREDENTIALS",
                    "typesafe.api_key_file is empty",
                ));
            }
            trimmed.to_owned()
        } else {
            let env_name = self
                .spec
                .api_key_env
                .as_deref()
                .unwrap_or("TYPESAFE_API_KEY");
            if env_name.trim().is_empty() {
                return Err(JudgmentError::new(
                    "MISSING_CREDENTIALS",
                    "no TypeSafe credential source configured",
                ));
            }
            let val = std::env::var(env_name).map_err(|_| {
                JudgmentError::new(
                    "MISSING_CREDENTIALS",
                    format!("environment variable '{env_name}' is not set"),
                )
            })?;
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err(JudgmentError::new(
                    "MISSING_CREDENTIALS",
                    format!("environment variable '{env_name}' is empty"),
                ));
            }
            trimmed.to_owned()
        };
        if key.chars().any(char::is_control) {
            return Err(JudgmentError::new(
                "MISSING_CREDENTIALS",
                "TypeSafe API key contains forbidden control characters",
            ));
        }
        Ok(key)
    }
}

impl JudgmentProvider for TypeSafeProvider {
    fn name(&self) -> &str {
        "typesafe"
    }

    fn evaluate(&self, request: &JudgmentRequest) -> Result<JudgmentResult, JudgmentError> {
        request.validate()?;
        let api_key = self.resolve_api_key()?;
        let payload = build_typesafe_payload(&self.spec.model, request);
        let body_bytes = serde_json::to_vec(&payload).map_err(|_| {
            JudgmentError::new("INVALID_REQUEST", "failed to serialize TypeSafe request")
        })?;
        let (status, resp_body) = post_typesafe(
            self.spec.endpoint_url.trim(),
            &api_key,
            &body_bytes,
            self.spec.timeout_secs,
        )?;
        map_http_status(status, &resp_body)?;
        let parsed: Value = serde_json::from_slice(&resp_body).map_err(|_| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response body is not valid JSON",
            )
        })?;
        let threshold = request
            .abstain_threshold
            .unwrap_or(self.spec.abstain_confidence_threshold);
        parse_typesafe_response(&parsed, request, threshold)
    }
}

pub fn build_typesafe_payload(model: &str, request: &JudgmentRequest) -> Value {
    let mut questions = Map::new();
    questions.insert(
        "evidence_sufficient".into(),
        json!({
            "type": "noul",
            "instructions": "Is the provided evidence concrete, verifiable, and sufficient to reach a reliable judgment without guessing?"
        }),
    );
    questions.insert(
        "engine_verdict".into(),
        json!({
            "type": "choice",
            "instructions": "Select the most appropriate engine-level verdict based strictly on the provided evidence and criteria.",
            "criteria": {
                "approve": "Evidence satisfies all required criteria with no blocking defects or unresolved conflicts.",
                "request_changes": "Fixable defects, missing tests, or actionable gaps exist that should be reworked before approval.",
                "reject": "Fundamental flaw, policy violation, or unrecoverable failure warrants rejection.",
                "abstain": "Evidence is insufficient, contradictory without resolution, or confidence is too low to decide."
            }
        }),
    );
    if request.candidates.len() >= 2 {
        let mut cand_map = Map::new();
        for c in &request.candidates {
            cand_map.insert(c.id.clone(), Value::String(c.description.clone()));
        }
        questions.insert(
            "best_candidate".into(),
            json!({
                "type": "choice",
                "instructions": "Which candidate best satisfies the evidence and criteria?",
                "criteria": cand_map,
            }),
        );
    }
    for criterion in &request.criteria {
        questions.insert(
            format!("criterion_{}", criterion.id),
            json!({
                "type": "score",
                "instructions": criterion.instructions,
                "criteria": criterion.rubric,
            }),
        );
    }
    json!({
        "model": model,
        "state": request.state,
        "questions": questions,
    })
}

pub fn parse_typesafe_response(
    raw: &Value,
    request: &JudgmentRequest,
    abstain_threshold: f64,
) -> Result<JudgmentResult, JudgmentError> {
    let model = raw
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response missing 'model'",
            )
        })?
        .to_owned();
    let answers = raw
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response missing 'answers' object",
            )
        })?;

    let ev_ans = answers.get("evidence_sufficient").ok_or_else(|| {
        JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            "TypeSafe response missing 'evidence_sufficient' answer",
        )
    })?;
    let evidence_sufficient_prob = finite_unit(ev_ans.get("noul"), "evidence_sufficient.noul")?;

    let verdict_ans = answers.get("engine_verdict").ok_or_else(|| {
        JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            "TypeSafe response missing 'engine_verdict' answer",
        )
    })?;
    let raw_choice = verdict_ans
        .get("choice")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response missing 'engine_verdict.choice'",
            )
        })?;
    let chosen_verdict = EngineVerdict::parse(raw_choice).ok_or_else(|| {
        JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            "TypeSafe returned an unrecognized engine_verdict choice",
        )
    })?;
    let verdict_confidence =
        finite_unit(verdict_ans.get("confidence"), "engine_verdict.confidence")?;
    let verdict_probabilities =
        parse_probabilities(verdict_ans.get("probabilities"), "engine_verdict")?;

    let winning_candidate = if request.candidates.len() >= 2 {
        let best = answers.get("best_candidate").ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response missing 'best_candidate' answer",
            )
        })?;
        let winner = best.get("choice").and_then(Value::as_str).ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe response missing 'best_candidate.choice'",
            )
        })?;
        if !request.candidates.iter().any(|c| c.id == winner) {
            return Err(JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                "TypeSafe returned unknown candidate id",
            ));
        }
        Some(winner.to_owned())
    } else {
        None
    };

    let mut criteria_scores = Vec::with_capacity(request.criteria.len());
    for criterion in &request.criteria {
        let key = format!("criterion_{}", criterion.id);
        let ans = answers.get(&key).ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                format!("TypeSafe response missing '{key}' answer"),
            )
        })?;
        let score = ans
            .get("score")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| {
                JudgmentError::new(
                    "JUDGMENT_MALFORMED_RESPONSE",
                    format!("TypeSafe response has invalid '{key}.score'"),
                )
            })?;
        let confidence = finite_unit(ans.get("confidence"), &format!("{key}.confidence"))?;
        let probabilities = parse_probabilities(ans.get("probabilities"), &key)?;
        let legend = ans
            .get("legend")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        criteria_scores.push(CriterionScore {
            id: criterion.id.clone(),
            score,
            confidence,
            probabilities,
            legend,
        });
    }

    let (verdict, abstained, abstention_reason) =
        if evidence_sufficient_prob < EVIDENCE_SUFFICIENT_MIN {
            (
                EngineVerdict::Abstain,
                true,
                Some("insufficient_evidence".into()),
            )
        } else if verdict_confidence < abstain_threshold {
            (EngineVerdict::Abstain, true, Some("low_confidence".into()))
        } else if chosen_verdict == EngineVerdict::Abstain {
            (EngineVerdict::Abstain, true, Some("model_abstained".into()))
        } else {
            (chosen_verdict, false, None)
        };

    let recommendation = match verdict {
        EngineVerdict::Approve => "Evidence supports approval; Supervisor may propose completion.",
        EngineVerdict::RequestChanges => {
            "Actionable defects or gaps remain; Supervisor should request targeted rework."
        }
        EngineVerdict::Reject => "Evidence warrants rejection; escalate or halt affected work.",
        EngineVerdict::Abstain => {
            "Judgment abstained due to uncertainty or insufficient evidence; gather more evidence or escalate to Operator."
        }
    }
    .to_owned();

    Ok(JudgmentResult {
        provider: "typesafe".into(),
        model,
        verdict,
        confidence: verdict_confidence,
        abstained,
        abstention_reason,
        winning_candidate,
        verdict_probabilities,
        criteria_scores,
        evidence_sufficient_prob,
        recommendation,
        usage: raw.get("usage").cloned(),
    })
}

fn finite_unit(value: Option<&Value>, field: &str) -> Result<f64, JudgmentError> {
    let v = value.and_then(Value::as_f64).ok_or_else(|| {
        JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            format!("missing numeric field '{field}'"),
        )
    })?;
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return Err(JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            format!("field '{field}' must be a finite number in 0.0..=1.0"),
        ));
    }
    Ok(v)
}

fn parse_probabilities(
    value: Option<&Value>,
    field: &str,
) -> Result<BTreeMap<String, f64>, JudgmentError> {
    let obj = value.and_then(Value::as_object).ok_or_else(|| {
        JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            format!("missing probabilities object for '{field}'"),
        )
    })?;
    let mut map = BTreeMap::new();
    let mut sum = 0.0;
    for (k, v) in obj {
        let p = v.as_f64().ok_or_else(|| {
            JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                format!("non-numeric probability for '{field}.{k}'"),
            )
        })?;
        if !p.is_finite() || !(0.0..=1.0).contains(&p) {
            return Err(JudgmentError::new(
                "JUDGMENT_MALFORMED_RESPONSE",
                format!("probability out of range for '{field}.{k}'"),
            ));
        }
        sum += p;
        map.insert(k.clone(), p);
    }
    if map.is_empty() || (sum - 1.0).abs() > 0.05 {
        return Err(JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            format!("probabilities for '{field}' must be non-empty and sum to ~1.0"),
        ));
    }
    Ok(map)
}

fn reject_control_chars(value: &str, label: &str) -> Result<(), JudgmentError> {
    if value.chars().any(char::is_control) {
        return Err(JudgmentError::new(
            "INVALID_REQUEST",
            format!("{label} contains forbidden control characters"),
        ));
    }
    Ok(())
}

fn map_http_status(status: u16, _body: &[u8]) -> Result<(), JudgmentError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let (code, prefix) = match status {
        401 | 403 => ("JUDGMENT_UNAUTHORIZED", "TypeSafe authentication failed"),
        429 => ("JUDGMENT_RATE_LIMITED", "TypeSafe rate limit exceeded"),
        500..=599 => ("JUDGMENT_OVERLOADED", "TypeSafe service unavailable"),
        400 | 413 | 415 | 422 => ("JUDGMENT_BAD_REQUEST", "TypeSafe rejected request"),
        _ => (
            "JUDGMENT_TRANSPORT_ERROR",
            "TypeSafe returned unexpected HTTP status",
        ),
    };
    Err(JudgmentError::new(
        code,
        format!("{prefix} (HTTP {status})"),
    ))
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

fn post_typesafe(
    url: &str,
    api_key: &str,
    body: &[u8],
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>), JudgmentError> {
    reject_control_chars(url, "typesafe.endpoint_url")?;
    reject_control_chars(api_key, "typesafe api_key")?;
    if !url.starts_with("https://") && !is_loopback_http(url) {
        return Err(JudgmentError::new(
            "INVALID_REQUEST",
            "typesafe.endpoint_url must use https:// or loopback http://",
        ));
    }
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    let agent: ureq::Agent = config.into();
    let mut response = agent
        .post(url)
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| JudgmentError::new("JUDGMENT_TRANSPORT_ERROR", e.to_string()))?;
    let status = response.status().as_u16();
    let mut resp_body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut resp_body)
        .map_err(|e| JudgmentError::new("JUDGMENT_TRANSPORT_ERROR", e.to_string()))?;
    if resp_body.len() > MAX_RESPONSE_BYTES {
        return Err(JudgmentError::new(
            "JUDGMENT_MALFORMED_RESPONSE",
            "TypeSafe response exceeded 512 KiB limit",
        ));
    }
    Ok((status, resp_body))
}
