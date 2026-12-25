-- CAOR additive schema migration v2: Agent Activity Inspector & Structured Review Findings.
-- Preserves all v1 tables, triggers, and invariants.

CREATE TABLE IF NOT EXISTS attempt_activity (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id) ON DELETE CASCADE,
    provider_run_id INTEGER REFERENCES provider_run(id) ON DELETE SET NULL,
    session_id TEXT,
    source TEXT NOT NULL CHECK (source IN ('worker_broker', 'provider_native', 'session_log', 'git_verified')),
    tier TEXT NOT NULL CHECK (tier IN ('observed', 'inferred', 'verified')),
    op TEXT NOT NULL CHECK (op IN ('read', 'create', 'modify', 'delete', 'revert', 'test', 'commit')),
    file_path TEXT NOT NULL,
    tool_name TEXT,
    tool_status TEXT NOT NULL DEFAULT 'ok' CHECK (tool_status IN ('ok', 'error', 'denied')),
    ts_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_attempt_activity_attempt_ts
    ON attempt_activity(attempt_id, ts_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_attempt_activity_attempt_file
    ON attempt_activity(attempt_id, file_path);

CREATE TABLE IF NOT EXISTS review_finding (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL REFERENCES task(id) ON DELETE CASCADE,
    attempt_id INTEGER NOT NULL REFERENCES attempt(id) ON DELETE CASCADE,
    task_rev INTEGER NOT NULL,
    candidate_oid TEXT NOT NULL,
    file_path TEXT NOT NULL,
    line_start INTEGER,
    line_end INTEGER,
    anchor_context_sha256 TEXT,
    severity TEXT NOT NULL CHECK (severity IN ('blocking', 'should_fix', 'note')),
    description TEXT NOT NULL,
    recommendation TEXT,
    author_kind TEXT NOT NULL CHECK (author_kind IN ('operator', 'reviewer_agent')),
    author_id TEXT NOT NULL,
    source_report_id INTEGER REFERENCES report(id) ON DELETE SET NULL,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'acknowledged', 'resolved', 'wontfix', 'stale')),
    resolution_note TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_review_finding_task_oid
    ON review_finding(task_id, candidate_oid, status);
CREATE INDEX IF NOT EXISTS idx_review_finding_attempt
    ON review_finding(attempt_id, status);

CREATE TABLE IF NOT EXISTS review_finding_event (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    finding_id INTEGER NOT NULL REFERENCES review_finding(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('created', 'status_changed', 'dispatched')),
    actor TEXT NOT NULL,
    detail TEXT,
    ts_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_review_finding_event_finding
    ON review_finding_event(finding_id, ts_ms, id);
