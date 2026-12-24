export function matchAgentPane(binding, spaces, panes) {
  if (!binding || !/^t[0-9]+$/.test(binding.address) || !binding.cwd || !binding.space || !binding.tab) return null;
  const tabs = spaces.flatMap(space => space.tabs.filter(tab => tab.id === binding.tab).map(() => space));
  if (tabs.length !== 1 || tabs[0].machine !== null || tabs[0].id !== binding.space) return null;
  const matches = panes.filter(pane => pane.terminal === binding.address);
  const pane = matches[0];
  return matches.length === 1 && pane.tab === binding.tab && pane.cwd === binding.cwd ? pane : null;
}

export function supportsAutomation(snapshot, capability = "automation.run") {
  const caps = snapshot?.automation?.capabilities;
  return Array.isArray(caps) && caps.includes(capability);
}

export function canSubmitAutomationRun(snapshot, expectedPolicyRevision) {
  const auto = snapshot?.automation;
  if (!supportsAutomation(snapshot, "automation.run")) return false;
  if (snapshot?.objective || snapshot?.restore_quarantined) return false;
  if (auto?.run_id != null || auto?.blocker) return false;
  if (expectedPolicyRevision == null || auto?.policy_revision !== expectedPolicyRevision) return false;
  return true;
}

export function formatWorkerRole(role) {
  if (!role || typeof role !== "object") return null;
  const isPreset = role.source?.kind === "preset";
  const sourceLabel = isPreset
    ? "Preset · " + role.source.id + " r" + role.source.revision
    : "Task-defined role";
  return {
    name: role.name || (isPreset ? role.source.id : "Worker"),
    isPreset,
    sourceLabel,
    instructions: role.instructions || "",
  };
}

export function taskRoleSummary(task) {
  const role = formatWorkerRole(task?.details?.worker_role);
  if (!role) return null;
  return role.name + " (" + (role.isPreset ? "preset" : "task") + ")";
}

export function short(value) {
  return typeof value === "string" ? value.slice(0, 12) : "—";
}

export function formatScope(scope) {
  if (!scope || typeof scope !== "object") return null;
  if (scope.kind === "read_only") return "Read-only";
  if (scope.kind === "read_only_validation") return "Read-only + validation";
  if (scope.kind === "worktree") {
    const paths = Array.isArray(scope.paths) && scope.paths.length ? scope.paths.join(", ") : ".";
    return "Worktree · " + paths;
  }
  return scope.kind || null;
}

/** Pure topological layer computation exported for unit tests and ADE Flow Canvas. */
export function computeDependencyLayers(tasks, dependencies = []) {
  const ids = new Set(tasks.map(t => t.task_id));
  const incoming = new Map();
  for (const t of tasks) incoming.set(t.task_id, []);
  for (const d of dependencies) {
    if (ids.has(d.task_id) && ids.has(d.depends_on_task_id)) {
      incoming.get(d.task_id).push(d);
    }
  }
  const memo = new Map();
  const visiting = new Set();
  function depthOf(id) {
    if (memo.has(id)) return memo.get(id);
    if (visiting.has(id)) return 0;
    visiting.add(id);
    const deps = incoming.get(id) || [];
    const depth = deps.length
      ? 1 + Math.max(...deps.map(d => depthOf(d.depends_on_task_id)))
      : 0;
    visiting.delete(id);
    memo.set(id, depth);
    return depth;
  }
  const layers = new Map();
  for (const t of tasks) {
    const d = depthOf(t.task_id);
    if (!layers.has(d)) layers.set(d, []);
    layers.get(d).push(t);
  }
  return {
    layers: [...layers.entries()].sort((a, b) => a[0] - b[0]).map(([depth, items]) => ({ depth, tasks: items })),
    incoming,
  };
}

export function projectWorkspace(snapshot, selection, page = snapshot.review_queue) {
  const { objective, objective_progress: progress, tasks, provider_runs: runs = [], attempts = [] } = snapshot;
  const autoBlockers = Array.isArray(snapshot.automation?.blockers) ? snapshot.automation.blockers : [];
  const races = Array.isArray(snapshot.automation?.races) ? snapshot.automation.races : [];
  const roles = ["supervisor", "worker"].map(role => ({
    role, runs: runs.filter(run => run.role === role).map(run => {
      const attempt = attempts.find(a => a.attempt_id === run.attempt_id);
      const task = attempt && tasks.find(t => t.task_id === attempt.task_id &&
        t.revision === attempt.task_rev && t.attempt_id === attempt.attempt_id);
      return { run, attempt, task };
    }),
  }));
  const recent = page ? [] : tasks.filter(t => t.details?.report && !t.details.report.accepted && t.details.report.disposition !== "rejected").map(t => ({
    category: "report", id: String(t.details.report.report_id), task_id: t.task_id,
    task_rev: t.revision, attempt_id: t.attempt_id, ...t.details.report, verification: t.details.verification,
  }));
  const items = page?.items ?? recent;
  const decisions = items.map(item => ({
    item, key: item.category + ":" + item.id,
    label: item.category === "report"
      ? "T" + item.task_id + " · " + (item.verification?.can_accept ? "Review" :
        item.verification?.verification_outcome || (item.verification?.pending ?
          (item.verification.verification_phase === "claimed" ? "Verifying" : "Verification pending") :
          item.verification?.status || "Reported"))
      : item.category + " · " + (item.phase || item.state || item.effect_state || item.id),
  }));
  return {
    objective, status: !objective ? "New objective" : objective.state === "completed" ? "Completed" : snapshot.scheduler?.paused ? "Dispatch paused" : "Objective",
    progress: progress ? progress.accepted + "/" + progress.total + " accepted" : "Recent tasks only",
    completion: progress?.total > 0 ? Math.min(100, 100 * progress.accepted / progress.total) : null,
    states: progress?.by_state || {}, roles, tasks, decisions, recentOnly: !page,
    total: page ? Object.values(page.counts).reduce((a, b) => a + b, 0) : recent.length,
    selected: decisions.find(row => row.key === selection)?.item,
    automationSupported: supportsAutomation(snapshot, "automation.run"),
    automationBlockers: autoBlockers,
    races,
  };
}


export function activityContext(snapshot, event) {
  const { kind, entity_id: id } = event;
  const attempt = value => (snapshot.attempts || []).find(row => row.attempt_id === value);
  if (kind.startsWith("task.")) return { taskId: id };
  if (kind.startsWith("assignment.") || kind.startsWith("attempt.")) {
    return { taskId: attempt(id)?.task_id };
  }
  if (kind.startsWith("provider.")) {
    const run = (snapshot.provider_runs || []).find(row => row.run_id === id);
    return { runId: run?.run_id, taskId: attempt(run?.attempt_id)?.task_id };
  }
  const isMessage = kind === "message.sent" || kind === "message.acknowledged";
  const isReport = kind === "report.submitted" || kind === "review.accepted" || kind === "review.rejected";
  if (isMessage || isReport) {
    const message = (snapshot.inbox || []).find(row => isMessage
      ? row.message_id === id : row.kind === "report" && row.body?.report_id === id);
    const reportedTask = isReport && snapshot.tasks.find(row => row.details?.report?.report_id === id);
    return { taskId: attempt(message?.attempt_id)?.task_id ?? reportedTask?.task_id };
  }
  return {};
}
