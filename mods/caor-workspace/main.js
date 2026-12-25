import { div } from "gpui-kit";
import { TextareaState } from "gpui-base";
import { appHome, checking, closeOverlay, exec, openOverlay, panes, props, run, spaces } from "herdr";
import Orchestration from "./controller.js";
import { EditorBridge, resolveAttemptFilePath } from "./editor-bridge.js";
import { canSubmitAutomationRun, matchAgentPane, projectWorkspace, supportsAutomation } from "./model.js";
import { renderPage, statusBar, pages } from "./workspace.js";

const operatorSelectionCommands = new Set([
  "next_task", "prev_task", "review_worker_launch", "confirm_worker_launch",
  "cancel_attempt", "accept_report", "toggle_target_ref", "preview_delivery",
  "combine_delivery", "apply_delivery", "reconcile_delivery", "cleanup_worktree",
]);

let owner;

export default class Workspace extends Orchestration {
  transportHome() {
    return this.localConnection ? super.transportHome() + "/caor-app-local" : super.transportHome();
  }

  init(_props, cx) {
    const settings = props();
    this.portalId = settings?.overlay;
    this.localConnection = settings?.connection === "local";
    this.route = "objectives";
    this.railCollapsed = false;
    this.inspectorOpen = false;
    this.inspectorTab = "summary";
    this.canvasMode = "flow";
    this.roleFilter = "all";
    this.taskFilter = "all";
    this.taskPage = 0;
    this.activityFilter = "all";
    this.taskContext = null;
    if (checking()) return;
    if (!this.portalId && settings?.part === "owner") {
      if (owner) return;
      owner = this;
      super.init(_props, cx);
    } else if (this.portalId) {
      // The dialog redraws independently. The launcher still owns engine I/O.
      if (owner) owner.openPortalId = this.portalId;
      cx.spawn(async task => {
        for (;;) {
          await task.sleep(500);
          task.notify();
        }
      });
    }
  }

  close() {
    if (owner === this) {
      this.closePortal();
      owner = null;
    } else if (this.portalId && owner?.openPortalId === this.portalId) {
      owner.clearLifecycleDraft();
      owner.openPortalId = null;
    }
  }

  dispatchUi(action) {
    // Keep commands and receipt removal in the owner’s storage scope.
    if (this.uiAction || !Workspace.isFresh(this.snapshot)) return;
    this.selectionWarning = null;
    this.uiAction = { action, snapshot: this.snapshot };
  }

  async runWorkspaceAction() {
    const pending = this.uiAction;
    if (!pending) return;
    try {
      const current = this.snapshot;
      if (!Workspace.isFresh(current) || current.publisher_epoch !== pending.snapshot.publisher_epoch ||
          current.engine_instance !== pending.snapshot.engine_instance ||
          !Workspace.sameHistory(current.history, pending.snapshot.history)) {
        this.selectionWarning = "Engine history changed. Review current state before submitting.";
        return;
      }
      await pending.action();
    } catch {
      this.selectionWarning = "Action outcome unavailable. Check the Operator receipt before retrying.";
    } finally {
      this.uiAction = null;
    }
  }

  onPalette(command) {
    this.selectionWarning = null;
    if (command?.startsWith("go_")) {
      if (command === "go_activity") this.showActivity(null);
      else this.navigate(command.slice(3));
      return true;
    }
    if (command === "open_detail") {
      if (this.selection) {
        this.selectionWarning = "Return to Operator before opening a different task.";
        return true;
      }
      const task = this.snapshot?.tasks.find(t => t.task_id === this.selectedTask);
      if (task) this.showTask(task);
      return true;
    }
    if (command === "detail_accept" || command === "detail_cancel") {
      this.act(this.selection, this.openedTarget, command === "detail_accept" ? "review.accept" : "attempt.cancel");
      return true;
    }
    if (["tab_workspace", "tab_profiles", "tab_agents", "tab_delivery"].includes(command)) {
      this.openSurface(command.slice(4));
      return true;
    }
    if (this.selection && operatorSelectionCommands.has(command)) {
      this.selectionWarning = "Close the opened selection before using a task palette action.";
      return true;
    }
    if (operatorSelectionCommands.has(command) && !["next_task", "prev_task", "toggle_target_ref"].includes(command)) {
      const task = this.selectedTaskRow();
      if (!task || (command === "confirm_worker_launch" && this.workerLaunchDraft?.body.attempt_id !== task.attempt_id)) {
        this.open(null);
        this.selectionWarning = "Select the assignment in Tasks, then open its details.";
        return true;
      }
    }
  }

  selectedTaskRow() {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap)) return;
    const task = snap.tasks.find(t => t.task_id === this.selectedTask);
    if (task?.attempt_id && snap.attempts?.some(a => a.attempt_id === task.attempt_id &&
        a.task_id === task.task_id && a.task_rev === task.revision)) return task;
  }

  paletteTarget(rows, eligible) {
    const task = this.selectedTaskRow();
    if (!task) return;
    const matches = rows.filter(row => row.attempt_id === task.attempt_id && eligible(row));
    if (matches.length === 1) {
      const target = matches[0];
      if (!target.delivery_id || (target.report_id === task.details?.report?.report_id &&
          this.snapshot.git_worktrees?.some(w => w.worktree_id === target.worktree_id &&
            w.attempt_id === task.attempt_id))) return target;
    }
    this.open(null);
    this.selectionWarning = "No unique target for this assignment. Use the explicit action on the intended row.";
  }

  async previewSelectedWorktree() {
    const report = this.selectedTaskRow()?.details?.report;
    const worktree = this.paletteTarget(this.snapshot?.git_worktrees || [], w => w.candidate_oid && report?.accepted);
    if (worktree) await this.previewWorktree(worktree, report);
  }

  async acceptSelectedReport() {
    const task = this.selectedTaskRow();
    if (!task) return;
    const target = this.detailTarget({ taskId: task.task_id, revision: task.revision });
    if (target?.accept) await this.acceptTarget(target);
  }

  async acceptTarget(target) {
    await this.sendOperator("review.accept", { attempt_id: target.id, report_id: target.report,
      ...(target.candidate ? { candidate_oid: target.candidate } : {}) });
  }

  openSurface(tab) {
    this.navigate({ workspace: "objectives", profiles: "settings", agents: "tasks", delivery: "delivery" }[tab]);
    this.activeTab = tab;
    if (this.selection) this.open(null);
  }

  navigate(route) {
    if (route === "terminals") return this.closePortal();
    if (!pages.some(([key]) => key === route)) return;
    if (this.route !== route) {
      this.open(null);
      this.closeTaskComposer();
      this.route = route;
    }
    if (!this.openPortalId) this.openPortalId = openOverlay({
      mod: "caor-workspace", kind: "dialog", modal: true, frame: "none", width: 0.88, height: 0.88,
    });
  }

  closePortal() {
    if (!this.openPortalId) return;
    const id = this.openPortalId;
    this.clearLifecycleDraft();
    this.openPortalId = null;
    closeOverlay(id);
  }

  showTask(task) {
    this.selectedTask = task.task_id;
    this.inspectorOpen = true;
    this.inspectorTab = "summary";
    this.open({ taskId: task.task_id, revision: task.revision, attemptId: task.attempt_id });
  }

  inspectTaskInPlace(task) {
    this.selectedTask = task.task_id;
    this.inspectorOpen = true;
    this.inspectorTab = "summary";
    this.open({ taskId: task.task_id, revision: task.revision, attemptId: task.attempt_id });
  }

  inspectAgentInPlace(role, runId) {
    this.inspectorOpen = true;
    this.inspectorTab = "summary";
    this.open({ role, runId });
  }

  inspectDecisionInPlace(key) {
    this.inspectorOpen = true;
    this.inspectorTab = "evidence";
    this.open({ key });
  }

  inspectProposalInPlace(proposalId) {
    this.inspectorOpen = true;
    this.inspectorTab = "summary";
    this.open({ proposalId });
  }

  closeInspector() {
    this.inspectorOpen = false;
    this.open(null);
  }

  showActivity(scope) {
    this.navigate("activity");
    this.activityScope = scope;
    this.activityFilter = "all";
  }

  showDecision(key) {
    this.navigate("inbox");
    this.inspectorOpen = true;
    this.inspectorTab = "evidence";
    this.open({ key });
  }

  showAgent(role, runId) {
    this.navigate("agents");
    this.inspectorOpen = true;
    this.inspectorTab = "summary";
    this.open({ role, runId });
  }

  openTaskComposer() {
    this.closeTaskComposer();
    this.taskDraft = {
      brief: TextareaState.new({ value: "", rows: 2 }),
      criterion: TextareaState.new({ value: "", rows: 2 }),
    };
    this.taskError = null;
  }

  closeTaskComposer() {
    for (const input of Object.values(this.taskDraft || {})) input.release();
    this.taskDraft = null;
    this.taskError = null;
  }

  async createTask(draft, payload) {
    if (draft !== this.taskDraft || !this.snapshot?.objective) return;
    if (Object.entries(payload).some(([field, value]) => draft[field].value().trim() !== value)) {
      this.taskError = "The draft changed. Review it and submit again.";
      return;
    }
    if (Object.values(payload).some(value => !Workspace.validOperatorText(value))) {
      this.taskError = "Enter a task brief and acceptance criterion of up to 2048 bytes each.";
      return;
    }
    const op = "operator.task.create";
    if (this.pendingOperator() || Object.values(this.bridgePending() || {}).some(entry => entry.op === op)) return;
    await this.sendOperator(op, payload);
    if (draft === this.taskDraft && (this.lastReceipt?.ok || this.pendingOperator()?.op === op ||
        Object.values(this.bridgePending() || {}).some(entry => entry.op === op))) this.closeTaskComposer();
  }

  objectiveFields() {
    if (this.composer) return this.composer;
    this.composer = {};
    for (const field of ["goal", "criterion"]) {
      const input = TextareaState.new({ value: this.objectiveDraft[field], rows: field === "goal" ? 3 : 2 });
      input.on("change", () => { this.objectiveDraft[field] = input.value(); });
      this.composer[field] = input;
    }
    return this.composer;
  }

  runGoalField() {
    return this.runComposer || null;
  }

  runPending() {
    return this.pendingOperator()?.op === "automation.run"
      || Object.values(this.bridgePending?.() || {}).some(entry => entry?.op === "automation.run");
  }

  async submitAutomationRun(expectedPolicyRevision, goalOverride) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap) || this.runSubmitting || this.runPending()) return;
    if (!supportsAutomation(snap, "automation.run")) {
      this.runError = "Backend does not support automatic orchestration.";
      return;
    }
    if (!canSubmitAutomationRun(snap, expectedPolicyRevision)) {
      this.runError = snap.automation?.blocker?.message ||
        "Policy changed or Run is blocked. Review the current policy before submitting.";
      return;
    }
    const goal = (goalOverride ?? this.runComposer?.value?.() ?? this.runGoal ?? "").trim();
    if (!Workspace.validOperatorText(goal)) {
      this.runError = "Enter a goal of 1–2048 bytes.";
      return;
    }
    this.runError = null;
    this.runSubmitting = true;
    try {
      await this.sendOperator("automation.run", {
        goal,
        expected_policy_revision: expectedPolicyRevision,
      });
    } finally {
      this.runSubmitting = false;
    }
  }

  async saveAutomationPolicy(policy) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap) || !supportsAutomation(snap, "automation.policy.set")) return false;
    if (this.pendingOperator()?.op === "automation.policy.set" ||
        Object.values(this.bridgePending?.() || {}).some(entry => entry?.op === "automation.policy.set")) return false;
    this.policyError = null;
    const provisionRoot = typeof policy.provision_root === "string" ? policy.provision_root.trim() : "";
    const rawLimits = policy.limits || {};
    const limits = {};
    for (const key of ["max_tasks", "max_attempts", "max_supervisor_turns", "worker_capacity", "max_provider_requests"]) {
      const value = rawLimits[key];
      const parsed = typeof value === "number" ? value : (typeof value === "string" && /^\d+$/.test(value.trim()) ? Number(value.trim()) : NaN);
      if (!Number.isSafeInteger(parsed) || parsed <= 0) {
        this.policyError = `${key} must be a positive integer.`;
        return false;
      }
      limits[key] = parsed;
    }
    for (const key of ["max_reworks_per_task", "max_runtime_retries"]) {
      const value = rawLimits[key];
      if (value == null || value === "") {
        limits[key] = 1;
        continue;
      }
      const parsed = typeof value === "number" ? value : (typeof value === "string" && /^\d+$/.test(value.trim()) ? Number(value.trim()) : NaN);
      if (!Number.isSafeInteger(parsed) || parsed < 0 || parsed > 5) {
        this.policyError = `${key} must be an integer between 0 and 5.`;
        return false;
      }
      limits[key] = parsed;
    }
    const retentionRaw = policy.worktree_retention_policy;
    const retention = (retentionRaw == null || String(retentionRaw).trim() === "")
      ? "retain_on_issue"
      : String(retentionRaw).trim();
    if (!["retain", "retain_on_issue", "cleanup_after_delivery"].includes(retention)) {
      this.policyError = "worktree_retention_policy must be retain, retain_on_issue, or cleanup_after_delivery.";
      return false;
    }
    const normalized = {
      ...policy,
      provision_root: provisionRoot || null,
      worktree_retention_policy: retention,
      limits,
    };
    const prevReceipt = this.lastReceipt;
    try {
      await this.sendOperator("automation.policy.set", { policy: normalized });
      if (this.lastReceipt !== prevReceipt && this.lastReceipt?.ok === false) {
        this.policyError = this.lastReceipt.error?.message || this.lastReceipt.error?.code || "Failed to save automation policy.";
        return false;
      }
      return true;
    } catch (err) {
      this.policyError = err?.message || "Failed to save automation policy.";
      return false;
    }
  }

  async saveWorkerRole(spec) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap) || !supportsAutomation(snap, "worker_role.upsert")) return false;
    if (this.pendingOperator()?.op === "worker_role.upsert" ||
        Object.values(this.bridgePending?.() || {}).some(entry => entry?.op === "worker_role.upsert")) return false;
    this.roleError = null;
    const id = typeof spec.id === "string" ? spec.id.trim() : "";
    if (!id) {
      this.roleError = "Enter a preset ID.";
      return false;
    }
    const prevReceipt = this.lastReceipt;
    try {
      await this.sendOperator("worker_role.upsert", { ...spec, id });
      if (this.lastReceipt !== prevReceipt && this.lastReceipt?.ok === false) {
        this.roleError = this.lastReceipt.error?.message || this.lastReceipt.error?.code || "Failed to save worker role.";
        return false;
      }
      return true;
    } catch (err) {
      this.roleError = err?.message || "Failed to save worker role.";
      return false;
    }
  }

  openRoleEditor(role) {
    this.closeRoleEditor();
    const scope = role?.scope || { kind: "read_only" };
    this.roleDraft = {
      id: role?.id || "",
      isNew: !role,
      idInput: !role ? TextareaState.new({ value: "", rows: 1 }) : null,
      expected_revision: role ? role.revision : 0,
      name: TextareaState.new({ value: role?.name || "", rows: 1 }),
      description: TextareaState.new({ value: role?.description || "", rows: 2 }),
      instructions: TextareaState.new({ value: role?.instructions || "", rows: 4 }),
      scopeKind: ["worktree", "read_only_validation"].includes(scope.kind) ? scope.kind : "read_only",
      scopePaths: TextareaState.new({ value: (scope.paths || ["."]).join(", "), rows: 1 }),
      worker_profile_ids: Array.isArray(role?.worker_profile_ids) ? [...role.worker_profile_ids] : [],
      output_contract: role?.output_contract || null,
      capabilities: Array.isArray(role?.capabilities) ? [...role.capabilities] : null,
      enabled: role ? Boolean(role.enabled) : true,
    };
    this.roleError = null;
  }

  closeRoleEditor() {
    if (!this.roleDraft) return;
    for (const key of ["idInput", "name", "description", "instructions", "scopePaths"]) this.roleDraft[key]?.release?.();
    this.roleDraft = null;
    this.roleError = null;
  }

  openTypeSafeEditor(status) {
    this.closeTypeSafeEditor();
    const s = status || {};
    this.typesafeDraft = {
      provider_preset: s.provider_preset || "typesafe_cloud",
      classify_stalled_attempts: Boolean(s.classify_stalled_attempts),
      api_key: TextareaState.new({ value: "", rows: 1 }),
      endpoint_url: TextareaState.new({ value: s.endpoint_url || "https://api.typesafe.ai/v1/systemone", rows: 1 }),
      model: TextareaState.new({ value: s.model || "jev-latest", rows: 1 }),
      abstain_confidence_threshold: TextareaState.new({ value: String(s.abstain_confidence_threshold ?? 0.6), rows: 1 }),
    };
    this.typesafeError = null;
  }

  selectTypeSafePreset(preset) {
    if (!this.typesafeDraft || !preset) return;
    this.typesafeDraft.provider_preset = preset.id;
    if (preset.endpoint_url !== undefined && preset.endpoint_url !== "") {
      this.typesafeDraft.endpoint_url.set_value?.(preset.endpoint_url);
      if (!this.typesafeDraft.endpoint_url.set_value) {
        this.typesafeDraft.endpoint_url.release?.();
        this.typesafeDraft.endpoint_url = TextareaState.new({ value: preset.endpoint_url, rows: 1 });
      }
    }
    if (preset.model !== undefined && preset.model !== "") {
      this.typesafeDraft.model.set_value?.(preset.model);
      if (!this.typesafeDraft.model.set_value) {
        this.typesafeDraft.model.release?.();
        this.typesafeDraft.model = TextareaState.new({ value: preset.model, rows: 1 });
      }
    }
    this.typesafeError = null;
  }

  closeTypeSafeEditor() {
    if (!this.typesafeDraft) return;
    for (const key of ["api_key", "endpoint_url", "model", "abstain_confidence_threshold"]) this.typesafeDraft[key]?.release?.();
    this.typesafeDraft = null;
    this.typesafeError = null;
  }

  openRaceComposer() {
    this.closeRaceComposer();
    const policy = this.snapshot?.automation?.policy || {};
    const defaultScope = (policy.write_scopes || []).join(", ") || "src";
    const defaultProfile = (policy.worker_profile_ids || [])[0] || "";
    this.raceDraft = {
      name: TextareaState.new({ value: "", rows: 1 }),
      scopePaths: TextareaState.new({ value: defaultScope, rows: 1 }),
      labelA: TextareaState.new({ value: "cand-a", rows: 1 }),
      briefA: TextareaState.new({ value: "", rows: 2 }),
      criterionA: TextareaState.new({ value: "Tests pass", rows: 1 }),
      profileA: TextareaState.new({ value: defaultProfile, rows: 1 }),
      labelB: TextareaState.new({ value: "cand-b", rows: 1 }),
      briefB: TextareaState.new({ value: "", rows: 2 }),
      criterionB: TextareaState.new({ value: "Tests pass", rows: 1 }),
      profileB: TextareaState.new({ value: defaultProfile, rows: 1 }),
    };
    this.raceError = null;
  }

  closeRaceComposer() {
    if (!this.raceDraft) return;
    for (const key of Object.keys(this.raceDraft)) this.raceDraft[key]?.release?.();
    this.raceDraft = null;
    this.raceError = null;
  }

  async submitRaceCreate(spec) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap)) return false;
    this.raceError = null;
    const name = String(spec?.name || "").trim();
    const paths = Array.isArray(spec?.paths)
      ? spec.paths.map(p => String(p).trim()).filter(Boolean)
      : String(spec?.paths || "").split(",").map(p => p.trim()).filter(Boolean);
    const candidates = Array.isArray(spec?.candidates) ? spec.candidates : [];
    if (!name) {
      this.raceError = "Enter a race name.";
      return false;
    }
    if (!paths.length) {
      this.raceError = "Specify at least one worktree scope path.";
      return false;
    }
    if (candidates.length < 2 || candidates.length > 4) {
      this.raceError = "Provide 2 to 4 competing candidates.";
      return false;
    }
    for (const c of candidates) {
      if (!String(c.label || "").trim() || !String(c.brief || "").trim() || !String(c.criterion || "").trim() || !String(c.worker_profile_id || "").trim()) {
        this.raceError = "Each candidate requires label, brief, criterion, and worker profile ID.";
        return false;
      }
    }
    const prevReceipt = this.lastReceipt;
    try {
      await this.sendOperator("race.create", {
        name,
        scope: { kind: "worktree", paths },
        criteria: Array.isArray(spec?.criteria) ? spec.criteria : [],
        candidates: candidates.map(c => ({
          label: String(c.label).trim(),
          brief: String(c.brief).trim(),
          criterion: String(c.criterion).trim(),
          worker_role: c.worker_role || "coder",
          worker_profile_id: String(c.worker_profile_id).trim(),
        })),
      });
      if (this.lastReceipt && this.lastReceipt !== prevReceipt && this.lastReceipt.ok === false) {
        this.raceError = this.lastReceipt.error?.message || this.lastReceipt.error?.code || "Failed to create race.";
        return false;
      }
      return true;
    } catch (err) {
      this.raceError = err?.message || String(err) || "Failed to create race.";
      return false;
    }
  }

  async resolveRace(spec) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap)) return false;
    this.raceError = null;
    const retry = Boolean(spec?.retry_judge);
    const hasWinner = spec?.winning_task_id != null;
    if (retry === hasWinner) {
      this.raceError = "Choose either a winning candidate or Retry judge.";
      return false;
    }
    const prevReceipt = this.lastReceipt;
    try {
      const payload = { group_id: spec.group_id, retry_judge: retry };
      if (hasWinner) payload.winning_task_id = spec.winning_task_id;
      if (spec?.reason) payload.reason = String(spec.reason).trim();
      await this.sendOperator("race.resolve", payload);
      if (this.lastReceipt && this.lastReceipt !== prevReceipt && this.lastReceipt.ok === false) {
        this.raceError = this.lastReceipt.error?.message || this.lastReceipt.error?.code || "Failed to resolve race.";
        return false;
      }
      return true;
    } catch (err) {
      this.raceError = err?.message || String(err) || "Failed to resolve race.";
      return false;
    }
  }

  async saveTypeSafeConfig(spec) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap)) return false;
    this.typesafeError = null;
    const prevReceipt = this.lastReceipt;
    try {
      const payload = {};
      if (typeof spec.provider_preset === "string" && spec.provider_preset.trim()) payload.provider_preset = spec.provider_preset.trim();
      if (typeof spec.classify_stalled_attempts === "boolean") payload.classify_stalled_attempts = spec.classify_stalled_attempts;
      if (typeof spec.endpoint_url === "string" && spec.endpoint_url.trim()) payload.endpoint_url = spec.endpoint_url.trim();
      if (typeof spec.model === "string" && spec.model.trim()) payload.model = spec.model.trim();
      if (spec.clear_key) payload.clear_key = true;
      else if (typeof spec.api_key === "string" && spec.api_key.trim()) payload.api_key = spec.api_key.trim();
      if (spec.abstain_confidence_threshold !== undefined && spec.abstain_confidence_threshold !== "") {
        const threshold = Number(spec.abstain_confidence_threshold);
        if (!Number.isFinite(threshold) || threshold < 0 || threshold > 1) {
          this.typesafeError = "Threshold must be between 0.0 and 1.0.";
          return false;
        }
        payload.abstain_confidence_threshold = threshold;
      }
      await this.sendOperator("typesafe.config.set", payload);
      if (this.lastReceipt && this.lastReceipt !== prevReceipt && this.lastReceipt.ok === false) {
        this.typesafeError = this.lastReceipt.error?.message || this.lastReceipt.error?.code || "Failed to save TypeSafe settings.";
        return false;
      }
      return true;
    } catch (err) {
      this.typesafeError = err?.message || String(err) || "Failed to save TypeSafe settings.";
      return false;
    }
  }

  openPolicyEditor(existing) {
    this.closePolicyEditor();
    const p = existing || {};
    const limits = p.limits || {};
    this.policyDraft = {
      repo_path: TextareaState.new({ value: p.repo_path || this.snapshot?.git_repos?.[0]?.canonical_root || "", rows: 1 }),
      supervisor_profile_id: TextareaState.new({ value: p.supervisor_profile_id || "", rows: 1 }),
      worker_profile_ids: TextareaState.new({ value: (p.worker_profile_ids || []).join(", "), rows: 1 }),
      write_scopes: TextareaState.new({ value: (p.write_scopes || []).join(", "), rows: 1 }),
      provision_root: TextareaState.new({ value: p.provision_root || "", rows: 1 }),
      verifier_ref: TextareaState.new({ value: p.verifier_ref || "", rows: 1 }),
      worktree_retention_policy: TextareaState.new({ value: p.worktree_retention_policy || "retain_on_issue", rows: 1 }),
      max_tasks: TextareaState.new({ value: String(limits.max_tasks ?? 4), rows: 1 }),
      max_attempts: TextareaState.new({ value: String(limits.max_attempts ?? 4), rows: 1 }),
      max_supervisor_turns: TextareaState.new({ value: String(limits.max_supervisor_turns ?? 6), rows: 1 }),
      worker_capacity: TextareaState.new({ value: String(limits.worker_capacity ?? 2), rows: 1 }),
      max_provider_requests: TextareaState.new({ value: String(limits.max_provider_requests ?? 24), rows: 1 }),
      max_reworks_per_task: TextareaState.new({ value: String(limits.max_reworks_per_task ?? 1), rows: 1 }),
      max_runtime_retries: TextareaState.new({ value: String(limits.max_runtime_retries ?? 1), rows: 1 }),
    };
    this.policyError = null;
  }

  closePolicyEditor() {
    if (!this.policyDraft) return;
    for (const key of [
      "repo_path", "supervisor_profile_id", "worker_profile_ids", "write_scopes", "provision_root", "verifier_ref",
      "worktree_retention_policy",
      "max_tasks", "max_attempts", "max_supervisor_turns", "worker_capacity", "max_provider_requests",
      "max_reworks_per_task", "max_runtime_retries",
    ])
      this.policyDraft[key]?.release?.();
    this.policyDraft = null;
    this.policyError = null;
  }

  loadObjectiveTemplate(mode) {
    super.loadObjectiveTemplate(mode);
    for (const [field, input] of Object.entries(this.composer || {})) input.set_value(this.objectiveDraft[field]);
  }

  pasteObjectiveField(field, cx) {
    super.pasteObjectiveField(field, cx);
    this.composer?.[field].set_value(this.objectiveDraft[field]);
  }

  clearLifecycleDraft() {
    this.reasonInput?.release();
    this.reasonInput = null;
    this.deliveryChoices = {};
  }

  lifecycleReady() {
    const s = this.snapshot;
    const pending = this.bridgePending();
    return Workspace.isFresh(s) && s.operator_lifecycle === 1 && s.operator_bridge === 1 &&
      s.objective?.state !== "completed" && !s.restore_quarantined && this.bridgeConfigured === true &&
      this.bridgeBinary && this.bridgeStateMatches(s) && !this.bridgeSubmitting && !this.pendingOperator() &&
      pending && !Object.keys(pending).length;
  }

  completionTarget(snapshot = this.snapshot) {
    const p = snapshot?.completion_proposal;
    if (!Workspace.isFresh(snapshot) || !snapshot.history?.state_id || !snapshot.history.lineage_id ||
        !snapshot.history.generation || !snapshot.publisher_epoch || !snapshot.engine_instance ||
        !p?.proposal_id || p.disposition !== "pending") return null;
    return { history: snapshot.history, publisher: snapshot.publisher_epoch, engine: snapshot.engine_instance,
      proposalId: p.proposal_id, reports: p.report_ids, writable: p.writable_report_ids,
      options: p.delivery_options, blockers: p.approval_blockers, current: p.current };
  }

  async submitLifecycleDecision(op, target, draft) {
    const input = this.reasonInput;
    if (op === "review.reject" && this.selection?.key && this.page && !(await this.nextPage(true))) {
      this.selectionWarning = "Could not refresh this page. Reopen the queue.";
      return;
    }
    if (!target || target !== this.openedTarget || !this.lifecycleReady() ||
        JSON.stringify(target) !== JSON.stringify(this.detailTarget())) {
      this.selectionWarning = "Check the bridge and receipts, then select current evidence again.";
      return;
    }
    let body;
    if (op === "objective.approve_completion") {
      if (!target.proposalId || !target.current || target.blockers?.length !== 0 ||
          !Array.isArray(target.writable) || !Array.isArray(target.options)) return;
      const deliveries = [];
      for (const report_id of target.writable) {
        const delivery_id = draft.deliveries?.[report_id];
        if (!target.options.some(d => d.report_id === report_id && d.delivery_id === delivery_id)) {
          this.selectionWarning = "Select one applied delivery for each writable report.";
          return;
        }
        deliveries.push({ report_id, delivery_id });
      }
      body = { proposal_id: target.proposalId, deliveries };
    } else {
      const reason = draft.reason?.trim();
      if (input !== this.reasonInput || (input && input.value() !== draft.reason)) {
        this.selectionWarning = "The reason changed. Review it and submit again.";
        return;
      }
      if (!reason || !Workspace.validOperatorText(reason)) {
        this.selectionWarning = "Enter a reason of up to 2048 bytes.";
        return;
      }
      if (op === "review.reject" && target.reject) body = { task_id: target.taskId, task_rev: target.rev,
        attempt_id: target.id, report_id: target.report, reason };
      else if (op === "objective.request_changes" && target.proposalId) body = { proposal_id: target.proposalId, reason };
      else return;
    }
    await this.sendOperator(op, body);
    if (target === this.openedTarget) {
      this.open(null);
      if (op === "review.reject" && this.page) this.firstPage();
    }
  }

  open(selection) {
    this.clearLifecycleDraft();
    this.selectionWarning = null;
    this.inspection = null;
    this.workerLaunchDraft = null;
    if (selection?.taskId != null && !Object.hasOwn(selection, "attemptId")) {
      const task = this.snapshot?.tasks.find(t => t.task_id === selection.taskId && t.revision === selection.revision);
      selection = { ...selection, attemptId: task?.attempt_id };
    }
    this.selection = selection;
    this.taskContext = null;
    this.openedTarget = this.detailTarget();
  }

  detailTarget(s = this.selection) {
    const snap = this.snapshot;
    if (!s || !Workspace.isFresh(snap) || !snap.history?.state_id || !snap.history.lineage_id ||
        !snap.history.generation || !snap.publisher_epoch || !snap.engine_instance) return null;
    if (s.proposalId != null) {
      const proposal = this.completionTarget();
      return proposal?.proposalId === s.proposalId ? proposal : null;
    }
    const queue = this.page || snap.review_queue;
    const model = projectWorkspace(snap, s.key, queue);
    const task = s.runId != null
      ? model.roles.find(g => g.role === s.role)?.runs.find(r => r.run.run_id === s.runId)?.task
      : model.tasks.find(t => t.task_id === s.taskId && t.revision === s.revision &&
        (!Object.hasOwn(s, "attemptId") || t.attempt_id === s.attemptId));
    const item = model.selected;
    if (item && queue && !Workspace.sameHistory(queue.history, snap.history)) return null;
    if (!task && !item) return null;
    const target = { history: snap.history, publisher: snap.publisher_epoch, engine: snap.engine_instance };
    if (item?.category === "operation") return { ...target, operation: item.operation_id };
    if (item && (item.category !== "report" || item.id !== String(item.report_id))) return null;
    const id = item?.attempt_id ?? task?.attempt_id;
    const taskId = item?.task_id ?? task?.task_id;
    const rev = item?.task_rev ?? task?.revision;
    if (!id || !taskId || !rev) return null;
    const currentTask = item && snap.tasks.find(t => t.task_id === taskId);
    if (item?.disposition === "pending" && currentTask && (currentTask.revision !== rev ||
        currentTask.attempt_id !== id || currentTask.details?.report?.report_id !== item.report_id ||
        currentTask.details.report.disposition === "rejected" || currentTask.details.report.accepted)) return null;
    const attempt = snap.attempts?.find(a => a.attempt_id === id && a.task_id === taskId && a.task_rev === rev);
    const report = item || task?.details?.report;
    const v = item?.verification || task?.details?.verification;
    const accept = !!report?.report_id && !report.accepted && report.disposition !== "rejected" && v?.can_accept === true &&
      v.attempt_id === id && v.report_id === report.report_id && v.task_id === taskId &&
      v.task_rev === rev && v.generation === snap.history.generation &&
      (v.required === false ? v.candidate_oid === null :
        v.required === true && !!v.candidate_oid && v.matched_generation === v.generation);
    return { ...target, id, taskId, rev, report: report?.report_id, candidate: v?.candidate_oid,
      operation: v?.verification_operation_id, accept,
      reject: !!report?.report_id && report.disposition === "pending" && !report.accepted,
      delivery: this.deliveryTarget(s),
      cancel: !!task && ["active", "queued"].includes(attempt?.state) };
  }

  deliveryTarget(selection) {
    const snap = this.snapshot;
    if (!Workspace.isFresh(snap) || selection?.taskId == null) return;
    const task = snap.tasks.find(t => t.task_id === selection.taskId && t.revision === selection.revision &&
      t.attempt_id === selection.attemptId);
    const report = task?.details?.report;
    if (!report?.accepted || !task.attempt_id) return;
    const worktrees = (snap.git_worktrees || []).filter(w => w.attempt_id === task.attempt_id && w.candidate_oid &&
      w.owner_generation === snap.history?.generation && w.state !== "cleaned");
    if (worktrees.length !== 1) return;
    const worktree = worktrees[0];
    const rows = (snap.git_deliveries || []).filter(d => d.worktree_id === worktree.worktree_id &&
      d.attempt_id === task.attempt_id && d.report_id === report.report_id);
    if (!rows.length) return { worktree, report, action: "delivery-preview", label: "Preview private-ref delivery" };
    if (rows.length !== 1) return;
    const row = rows[0];
    if (row.effect_state === "uncertain" || row.effect_state === "claimed")
      return { row, action: "delivery-inspect", label: "Reconcile private ref" };
    if (row.effect_state !== "previewed" || row.conflict) return { row };
    return row.requires_combined_candidate
      ? { row, action: "delivery-combine", label: "Combine and verify" }
      : { row, action: "delivery-apply", label: "Approve and apply private ref" };
  }

  async act(selection, target, op) {
    if (!selection || !target || this.selection !== selection || this.acting || this.pendingOperator()) return;
    const inspecting = op === "git.operation_get";
    if (!inspecting && (this.snapshot?.restore_quarantined || (this.snapshot?.operator_ingress_held && !this.bridgeConfigured))) return;
    this.acting = true;
    try {
      if (selection.key && this.page && !(await this.nextPage(true))) {
        if (selection === this.selection) this.selectionWarning = "Could not refresh this page. Reopen the queue.";
        return;
      }
      if (this.selection !== selection || this.pendingOperator() ||
          JSON.stringify(this.detailTarget()) !== JSON.stringify(target)) {
        this.selectionWarning = "Selection changed. Review the current details again.";
        return;
      }
      this.selectionWarning = null;
      if (this.bridgeConfigured && !inspecting &&
          Object.values(this.bridgePending() || {}).some(entry => entry.op === op)) {
        this.selectionWarning = "Check the pending Operator receipt before retrying.";
        return;
      }
      if (op === "review.accept" && target.accept) {
        await this.acceptTarget(target);
      } else if (op === "attempt.cancel" && target.cancel) {
        await this.sendOperator(op, { attempt_id: target.id, reason: "operator_cancelled" });
      } else if (op === "git.operation_get" && target.operation) {
        await this.inspectOperation(selection, target);
      } else if (op === "launch" && this.workerLaunchTarget(target.id)) {
        this.reviewWorkerLaunch(target.id);
      } else if (op === "confirm-launch" && this.workerLaunchDraft?.body.attempt_id === target.id) {
        await this.confirmWorkerLaunch();
      } else if (op === target.delivery?.action) {
        const { row, worktree, report } = target.delivery;
        if (op === "delivery-preview") await this.previewWorktree(worktree, report);
        if (op === "delivery-combine") await this.combineDelivery(row);
        if (op === "delivery-apply") await this.sendOperator("git.delivery_apply", { delivery_id: row.delivery_id });
        if (op === "delivery-inspect") await this.sendOperator("git.delivery_reconcile", { delivery_id: row.delivery_id, action: "inspect" });
      } else this.selectionWarning = "Action unavailable for this selection.";
    } finally {
      this.acting = false;
    }
  }

  async inspectOperation(selection, target) {
    const h = target.history;
    if (!this.bridgeBinary || this.snapshot.operator_bridge !== 1 || !this.bridgeStateMatches(this.snapshot)) {
      this.selectionWarning = "Full inspection requires the enrolled bridge.";
      return;
    }
    this.inspection = null;
    const id = "inspect-" + Date.now() + "-" + Math.random().toString(36).slice(2);
    try {
      const result = await exec(this.bridgeBinary, ["app-command", "inspect", this.transportHome(), id,
        h.state_id, h.lineage_id, h.generation, target.operation], { on: this.transportMachine(), timeout: 2000 });
      const reply = JSON.parse(result.stdout);
      if (this.selection !== selection || JSON.stringify(this.detailTarget()) !== JSON.stringify(target)) return;
      if (result.code === 0 && reply.v === 1 && reply.ok === true && reply.request_id === id &&
          Workspace.sameHistory(h, reply.history) && reply.result?.operation_id === target.operation) {
        this.inspection = reply.result;
        return;
      }
    } catch {
      // A failed read has no mutation receipt to recover.
    }
    if (this.selection === selection) this.selectionWarning = "Operation inspection unavailable.";
  }

  focusRole(role) {
    const pins = this.snapshot?.runtime.panes.filter(pin => pin.role === role) || [];
    const pane = Workspace.isFresh(this.snapshot) && pins.length === 1 && matchAgentPane(pins[0], spaces(), panes());
    if (pane) return this.showTerminal(pane);
    this.showAgent(role);
  }

  agentPane(role, runId) {
    if (!Workspace.isFresh(this.snapshot)) return null;
    // The projection binds terminals by role. Never assign an ambiguous role pin
    // to an individual run or infer a terminal address from a session identifier.
    const runs = (this.snapshot.provider_runs || []).filter(candidate => candidate.role === role);
    const pins = this.snapshot.runtime.panes.filter(pin => pin.role === role);
    if (runs.length !== 1 || runs[0].run_id !== runId || pins.length !== 1) return null;
    return matchAgentPane(pins[0], spaces(), panes());
  }

  selectAgent(role, runId) {
    const pane = this.agentPane(role, runId);
    this.showAgent(role, runId);
    if (pane) return this.showTerminal(pane);
  }

  showTerminal(pane) {
    this.closePortal();
    return run("pane.focus", { terminal: pane.terminal });
  }

  editorBridge() {
    if (!this._editorBridge) {
      this._editorBridge = new EditorBridge({
        appHome: this.appHome || (typeof appHome === "function" ? appHome() : null),
        execFn: exec,
        runFn: run,
      });
    }
    return this._editorBridge;
  }

  async openFileInEditor({ attemptId, filePath, line, col }) {
    const abs = resolveAttemptFilePath(this.snapshot, { attemptId, filePath });
    if (!abs) {
      this.selectionWarning = "Cannot resolve worktree path for " + filePath;
      return;
    }
    this.closePortal();
    const res = await this.editorBridge().open({ filePath: abs, line, col });
    if (!res.ok) {
      this.selectionWarning = "Editor unavailable (" + res.location + ")";
    }
  }

  async checkConnection() {
    if (this.checkingConnection) return;
    this.checkingConnection = true;
    this.connectionFeedback = null;
    try {
      await this._refreshNow?.();
      if (!Workspace.isFresh(this.snapshot)) {
        const home = this.transportHome();
        const ts = new Date().toTimeString().slice(0, 8);
        this.connectionFeedback = `No live snapshot at ${home}/caor-projection.json (checked ${ts}). Start daemon: caor serve ~/.local/share/caor ${home}`;
      }
    } finally {
      this.checkingConnection = false;
    }
  }

  async resolveFinding(findingId, status, resolutionNote = null) {
    const body = { finding_id: findingId, status };
    if (resolutionNote) body.resolution_note = resolutionNote;
    await this.sendOperator("finding.resolve", body);
  }

  async sendFindingsToAgent(attemptId, findingIds) {
    if (!findingIds?.length) return;
    await this.sendOperator("finding.send_to_agent", {
      attempt_id: attemptId,
      finding_ids: findingIds,
    });
  }

  async toggleDispatch(paused) {
    if (this.snapshot?.scheduler?.paused !== paused) return;
    await this.sendOperator(paused ? "scheduler.resume" : "scheduler.pause", paused ? undefined : { reason: "operator_ui" });
  }

  updateProjection(snapshot) {
    const previous = this.snapshot;
    if (snapshot?.schema === 1) this.sawSnapshot = true;
    const draftHistory = this.objectiveHistory;
    super.updateProjection(snapshot);
    const next = this.snapshot;
    if (next && !next.objective && !this.composer) this.objectiveFields();
    if (next && !next.objective && !this.runComposer && supportsAutomation(next, "automation.run")) {
      this.runGoal = this.runGoal || "";
      const input = TextareaState.new({ value: this.runGoal, rows: 3 });
      input.on("change", () => { this.runGoal = input.value(); });
      this.runComposer = input;
    }
    if (next && draftHistory && !Workspace.sameHistory(next.history, draftHistory)) {
      for (const [field, input] of Object.entries(this.composer || {})) input.set_value(this.objectiveDraft[field]);
      this.runGoal = "";
      this.runComposer?.set_value?.("");
    }
    if (!next || !previous || next.publisher_epoch !== previous?.publisher_epoch ||
        next.engine_instance !== previous?.engine_instance || !Workspace.sameHistory(next.history, previous?.history)) {
      this.firstPage();
      this.activityScope = null;
      this.activityFilter = "all";
      this.closeTaskComposer();
      this.closeRoleEditor?.();
      this.closePolicyEditor?.();
      this.runError = null;
      this.clearLifecycleDraft();
      this.selection = this.inspection = this.openedTarget = null;
      this.workerLaunchDraft = null;
      this.selectedTask = null;
    } else if (this.selectedTask != null) {
      const old = previous.tasks.find(t => t.task_id === this.selectedTask);
      const current = next.tasks.find(t => t.task_id === this.selectedTask);
      if (!current || current.revision !== old?.revision || current.attempt_id !== old?.attempt_id) {
        this.selectedTask = null;
        this.workerLaunchDraft = null;
      }
    }
  }

  firstPage() {
    this.page = this.pageCursor = this.readId = this.readError = null;
  }

  async nextPage(refresh = false) {
    const snap = this.snapshot;
    const cursor = refresh ? this.pageCursor : (this.page || snap?.review_queue)?.next_cursor;
    if (this.readId || !cursor || !Workspace.isFresh(snap)) return;
    const h = cursor.history;
    if (!this.bridgeBinary || snap.operator_bridge !== 1 || !this.bridgeStateMatches(snap)) {
      this.readError = "Next page requires the enrolled bridge";
      return;
    }
    if (!h?.state_id || !h.lineage_id || !h.generation || !Workspace.sameHistory(h, snap.history) ||
        !Workspace.sameHistory(h, (this.page || snap.review_queue).history)) {
      this.firstPage();
      this.readError = "History changed · refresh queue";
      return;
    }
    const id = this.readId = "queue-" + Date.now() + "-" + Math.random().toString(36).slice(2);
    this.readError = null;
    try {
      const result = await exec(this.bridgeBinary, ["app-command", "queue", this.transportHome(), id,
        h.state_id, h.lineage_id, h.generation, "20", cursor.category, cursor.id], { on: this.transportMachine(), timeout: 2000 });
      const current = this.snapshot;
      const expected = refresh ? this.pageCursor : (this.page || current?.review_queue)?.next_cursor;
      if (this.readId !== id || !Workspace.isFresh(current) || current.publisher_epoch !== snap.publisher_epoch ||
          current.engine_instance !== snap.engine_instance || !Workspace.sameHistory(h, current.history) ||
          !Workspace.sameHistory(h, expected?.history) || expected.category !== cursor.category || expected.id !== cursor.id) return;
      const reply = JSON.parse(result.stdout);
      if (reply.request_id !== id) return;
      if (reply.error?.code === "HISTORY_MISMATCH") {
        this.firstPage();
        this.readError = "History changed · refresh queue";
      } else if (result.code === 0 && reply.v === 1 && reply.ok === true &&
          Workspace.sameHistory(h, reply.history) && Workspace.sameHistory(h, reply.result?.history) &&
          Array.isArray(reply.result.items) && reply.result.counts) {
        this.pageCursor = cursor;
        this.page = reply.result;
        return true;
      } else this.readError = "Queue unavailable";
    } catch {
      if (this.readId === id) this.readError = "Queue unavailable";
    } finally {
      if (this.readId === id) this.readId = null;
    }
  }

  render() {
    if (this === owner) return statusBar(owner);
    if (!this.portalId) return div();
    if (!owner) return div().child("Open the CAOR Workspace layout first.");
    return renderPage(owner, this.portalWidth).id("caor-portal-content")
      .on_size_change((size, cx) => {
        if (this.portalWidth === size.width) return;
        this.portalWidth = size.width;
        cx.notify();
      });
  }
}
