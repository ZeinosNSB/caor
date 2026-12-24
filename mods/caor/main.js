import { View, div } from "gpui-kit";
import { appHome, checking, exec, nextCommand, panes, readTextFile, run, spaces, theme, writeTextFile } from "herdr";

const PENDING_KEY = "orchestration.operator.pending.v1";
const BRIDGE_KEY = "orchestration.operator.bridge.pending.v1";
const STATE_KEY = "orchestration.operator.bridge.state.v1";
const BRIDGE_LIMIT = 8;
const PROVIDER_NAMES = { omp: "OMP", codex: "Codex", antigravity: "Antigravity", claude: "Claude" };
const OBJECTIVE_TEXT_LIMIT = 2048;
const OBJECTIVE_TEMPLATES = {
  read_only: {
    goal: "Assess workspace repository and produce verified report",
    criterion: "All required checks pass with operator review",
  },
  worktree: {
    goal: "Implement scoped changes in isolated Git worktrees with verified tests",
    criterion: "Independent tests pass and reviewed candidates combine cleanly on private ref",
  },
};

function validObjectiveText(text) {
  return text.length <= OBJECTIVE_TEXT_LIMIT && !!text.trim()
    && !/[\u0000-\u0009\u000b-\u001f\u007f-\u009f]/.test(text)
    && encodeURIComponent(text).replace(/%[0-9A-F]{2}/g, "_").length <= OBJECTIVE_TEXT_LIMIT;
}

function sameState(a, b) {
  return !!a && !!b && a.state_id === b.state_id && a.lineage_id === b.lineage_id;
}

function sameHistory(a, b) {
  return sameState(a, b) && a.generation === b.generation;
}

function bridgePath(raw) {
  const path = raw?.trim();
  return /^\/[^\n\r\0]+\/caor$/.test(path || "") ? path : null;
}

function parseRemoteConfig(raw) {
  if (!raw) return null;
  try {
    const cfg = JSON.parse(raw);
    const machine = typeof cfg?.machine === "string" ? cfg.machine.trim() : "";
    const home = typeof cfg?.remote_app_home === "string" ? cfg.remote_app_home.trim().replace(/\/+$/, "") : "";
    if (!machine || /[\u0000-\u001f\u007f]/.test(machine)) return null;
    if (!home.startsWith("/") || /[\n\r\0]/.test(home) || home.split("/").includes("..")) return null;
    const binary = cfg?.binary === undefined || cfg?.binary === null ? null : bridgePath(cfg.binary);
    if (cfg?.binary !== undefined && cfg?.binary !== null && !binary) return null;
    return { machine, home, binary };
  } catch {
    return null;
  }
}

function isFresh(snapshot) {
  const remaining = snapshot?.expires_at_ms - Date.now();
  return snapshot?.schema === 1 && remaining > 0 && remaining <= 4000
    && Number.isSafeInteger(snapshot.event_seq) && snapshot.event_seq >= 0
    && Array.isArray(snapshot.runtime?.panes) && Array.isArray(snapshot.tasks);
}

function nativePane(row, machine = null) {
  if (!row || !/^t[0-9]+$/.test(row.address)) return null;
  const space = spaces().find((item) => item.machine === machine && item.id === row.space);
  const tab = space?.tabs.find((item) => item.id === row.tab);
  if (!tab) return null;
  const matching = panes().filter((pane) =>
    pane.terminal === row.address && pane.tab === tab.id && pane.cwd === row.cwd);
  return matching.length === 1 ? matching[0] : null;
}

function excerpt(text, limit = 120) {
  return typeof text !== "string" ? "" : text.length <= limit ? text : text.slice(0, limit) + "…";
}

function shortOid(oid) {
  return typeof oid === "string" && oid.length >= 8 ? oid.slice(0, 8) : (oid || "none");
}

function statusCue(state) {
  if (state === "accepted" || state === "applied" || state === "verified" || state === "exited") return "[OK]";
  if (state === "active" || state === "queued" || state === "previewed" || state === "ready") return "[RUN]";
  if (state === "cancelling" || state === "claimed") return "[WAIT]";
  if (state === "uncertain" || state === "failed" || state === "rejected") return "[WARN]";
  return "[INFO]";
}

export default class Orchestration extends View {
  // Keep the same storage scope when another layout block calls this owner.
  journal = localStorage;
  static isFresh = isFresh;
  static sameHistory = sameHistory;
  static validOperatorText = validObjectiveText;

  transportMachine() {
    return this.remoteMachine ?? null;
  }

  transportHome() {
    return this.remoteHome ?? appHome();
  }

  readTransportFile(path) {
    const on = this.transportMachine();
    return on ? readTextFile(path, { on }) : readTextFile(path);
  }

  async writeTransportFile(path, text) {
    const on = this.transportMachine();
    if (!on) return writeTextFile(path, text, null);
    const result = await exec(
      "/bin/sh",
      ["-c", 'umask 077; set -C; printf "%s" "$2" > "$1"', "caor-draft", path, text],
      { on, timeout: 5000 },
    );
    if (result.code !== 0) throw new Error("could not write remote draft");
    return null;
  }

  init(_props, cx) {
    this.snapshot = null;
    this.selectedTask = null;
    this.activeTab = "workspace";
    this.objectiveMode = "read_only";
    this.objectiveHistory = null;
    this.objectiveCommitted = false;
    this.objectiveError = null;
    this.objectiveDraft = { goal: "", criterion: "" };
    this.workerLaunchDraft = null;
    this.workerLaunchError = null;
    this.sharedTargetRef = true;
    this.lastReceipt = null;
    this.lastEventSeq = 0;
    this.publisherEpoch = null;
    this.refresh = null;
    this.bridgeBinary = null;
    this.bridgeConfigured = null;
    this.bridgeCursor = 0;
    this.retiredPublishers = [];
    this.bridgeStates = {};
    this.bridgeSubmitting = null;
    this.remoteMachine = null;
    this.remoteHome = null;
    if (checking()) return;
    const remoteReady = (async () => {
      try {
        const raw = await readTextFile(appHome() + "/caor-remote.json");
        const remote = parseRemoteConfig(raw);
        if (remote) {
          this.remoteMachine = remote.machine;
          this.remoteHome = remote.home;
          if (remote.binary) {
            this.bridgeConfigured = true;
            this.bridgeBinary = remote.binary;
          }
        }
      } catch {
        // Absent or invalid remote config keeps local mode.
      }
    })();
    this._refreshNow = () => {
      if (this.refresh) return this.refresh;
      this.refresh = (async () => {
        await remoteReady;
        const path = this.transportHome() + "/caor-projection.json";
        const receiptPath = this.transportHome() + "/operator-app-receipt.json";
        try {
          const raw = await this.readTransportFile(path);
          this.updateProjection(raw === null ? null : JSON.parse(raw));
        } catch {
          this.snapshot = null;
        }
        try {
          const raw = await this.readTransportFile(receiptPath);
          if (raw !== null) await this.observeReceipt(JSON.parse(raw));
        } catch {
          // Receipt read failure leaves the command pending.
        }
      })().finally(() => { this.refresh = null; });
      return this.refresh;
    };
    cx.spawn(async (task) => {
      for (;;) {
        await this._refreshNow();
        if (this.runWorkspaceAction) await this.runWorkspaceAction();
        task.notify();
        await task.sleep(500);
      }
    });
    cx.spawn(async (task) => {
      await remoteReady;
      if (this.bridgeBinary === null) {
        try {
          const config = await this.readTransportFile(this.transportHome() + "/operator-bridge-binary");
          this.bridgeConfigured = config !== null;
          this.bridgeBinary = bridgePath(config);
        } catch {
          this.bridgeConfigured = true;
        }
      }
      for (;;) {
        await this.refreshBridge();
        task.notify();
        await task.sleep(500);
      }
    });
    cx.spawn(async (task) => {
      for (;;) {
        const command = await nextCommand();
        if (this.onPalette?.(command)) {
          task.notify();
          continue;
        }
        if (command === "supervisor" || command === "worker") this.focusRole(command);
        else if (command === "tab_workspace") this.activeTab = "workspace";
        else if (command === "tab_profiles") this.activeTab = "profiles";
        else if (command === "tab_agents") this.activeTab = "agents";
        else if (command === "tab_delivery") this.activeTab = "delivery";
        else if (command === "next_task") this.stepTask(1);
        else if (command === "prev_task") this.stepTask(-1);
        else if (command === "toggle_mode") {
          this.loadObjectiveTemplate(this.objectiveMode === "read_only" ? "worktree" : "read_only");
        } else if (command === "paste_objective_goal") {
          this.pasteObjectiveField("goal", task);
        } else if (command === "paste_objective_criterion") {
          this.pasteObjectiveField("criterion", task);
        } else if (command === "submit_objective") {
          await this.submitObjective();
        } else if (command === "capacity_inc") {
          await this.adjustCapacity(1);
        } else if (command === "capacity_dec") {
          await this.adjustCapacity(-1);
        } else if (command === "cycle_sup_profile") {
          await this.cycleProfile("supervisor");
        } else if (command === "cycle_worker_profile") {
          await this.cycleProfile("worker");
        } else if (command === "review_worker_launch") {
          this.activeTab = "profiles";
          this.reviewWorkerLaunch(this.selectedTaskRow()?.attempt_id);
        } else if (command === "confirm_worker_launch" && this.activeTab === "profiles") {
          await this.confirmWorkerLaunch();
        } else if (command === "cancel_attempt") {
          await this.cancelSelectedAttempt();
        } else if (command === "accept_report") {
          await this.acceptSelectedReport();
        } else if (command === "toggle_target_ref") {
          this.sharedTargetRef = !this.sharedTargetRef;
        } else if (command === "preview_delivery") {
          await this.previewSelectedWorktree();
        } else if (command === "combine_delivery") {
          await this.combineSelectedDelivery();
        } else if (command === "apply_delivery") {
          await this.applySelectedDelivery();
        } else if (command === "reconcile_delivery") {
          await this.reconcileSelectedDelivery();
        } else if (command === "cleanup_worktree") {
          await this.cleanupSelectedWorktree();
        } else if (command === "toggle_pause" && isFresh(this.snapshot)) {
          const op = this.snapshot.scheduler?.paused ? "scheduler.resume" : "scheduler.pause";
          await this.sendOperator(op, op === "scheduler.pause" ? { reason: "mod_toggle" } : undefined);
        }
        task.notify();
      }
    });
  }

  stepTask(delta) {
    const tasks = this.snapshot?.tasks || [];
    if (tasks.length === 0) return;
    const idx = tasks.findIndex((t) => t.task_id === this.selectedTask);
    const nextIdx = idx < 0 ? 0 : (idx + delta + tasks.length) % tasks.length;
    this.selectedTask = tasks[nextIdx].task_id;
  }

  updateProjection(snapshot) {
    if (!isFresh(snapshot)) {
      this.snapshot = null;
      return;
    }
    const epoch = snapshot.publisher_epoch ?? null;
    if (epoch === this.publisherEpoch && snapshot.event_seq < this.lastEventSeq) {
      this.snapshot = null;
      return;
    }
    if (epoch !== this.publisherEpoch) {
      this.retiredPublishers ??= [];
      if (this.retiredPublishers.includes(epoch)) return;
      if (this.publisherEpoch) this.retiredPublishers.push(this.publisherEpoch);
      if (this.retiredPublishers.length > 8) this.retiredPublishers.shift();
      this.selectedTask = null;
    }
    this.publisherEpoch = epoch;
    this.lastEventSeq = snapshot.event_seq;
    if (this.objectiveHistory && !sameHistory(this.objectiveHistory, snapshot.history)) {
      this.objectiveDraft = { goal: "", criterion: "" };
      this.objectiveCommitted = false;
      this.objectiveError = null;
    }
    this.objectiveHistory = snapshot.history;
    this.snapshot = snapshot;
  }

  pendingOperator() {
    const raw = this.journal.getItem(PENDING_KEY);
    if (raw == null) return null;
    try {
      return JSON.parse(raw) || {};
    } catch {
      return {};
    }
  }

  async observeReceipt(receipt) {
    const pending = this.pendingOperator();
    if (!pending || !isFresh(this.snapshot) || this.snapshot.restore_quarantined
      || pending.request_id !== receipt.request_id
      || pending.publisher_epoch !== receipt.publisher_epoch
      || pending.publisher_epoch !== this.publisherEpoch) return;
    this.lastReceipt = receipt;
    if (receipt.error?.code === "OUTCOME_UNKNOWN") return;
    if (pending.op === "objective.open" && receipt.ok) this.objectiveCommitted = true;
    this.journal.removeItem(PENDING_KEY);
    await this.journal.flush();
  }

  bridgePending() {
    try {
      const parsed = JSON.parse(this.journal.getItem(BRIDGE_KEY) ?? "{}");
      return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : null;
    } catch {
      return null;
    }
  }

  bridgeStateMatches(snapshot) {
    const enrolled = this.journal.getItem(STATE_KEY);
    return !enrolled || enrolled === JSON.stringify([snapshot.history?.state_id, snapshot.history?.lineage_id]);
  }

  async bridgeCall(action, id, original) {
    const args = ["app-command", action, this.transportHome(), id];
    if (original) args.push(original.state_id, original.lineage_id, original.generation);
    const on = this.transportMachine();
    const execution = await exec(this.bridgeBinary, args, { on, timeout: on ? 5000 : 2000 });
    if (execution.code !== 0) throw new Error("bridge did not confirm request");
    const response = JSON.parse(execution.stdout);
    if (response.request_id !== id) throw new Error("bridge request ID mismatch");
    return response;
  }

  async observeBridge(id, original, response, operation, historical) {
    const pending = this.bridgePending();
    if (!pending?.[id] || !sameHistory(pending[id].history, original)) return;
    const phase = operation?.phase || response.result?.phase;
    if (historical || phase === "unresolved" || phase === "abandoned"
      || response.error?.code === "OUTCOME_UNKNOWN" || response.error?.code === "RECEIPT_EXPIRED") {
      this.bridgeStates[id] = historical ? "historical · reconcile before retry" : phase || "outcome unknown";
      return;
    }
    if (phase === "planned" || phase === "claimed") {
      this.bridgeStates[id] = operation?.cancel_requested ? "cancellation requested"
        : phase === "claimed" ? "running" : "durably accepted";
      return;
    }
    const outcome = response.result?.verification_outcome || response.result?.status;
    this.lastReceipt = response;
    if (pending[id].op === "objective.open" && response.ok && sameHistory(original, this.snapshot?.history)) {
      this.objectiveCommitted = true;
    }
    this.lastBridgeResult = `${id} · ${response.ok ? outcome || phase || "committed" : response.error?.code || "failed"}`;
    delete this.bridgeStates[id];
    delete pending[id];
    this.journal.setItem(BRIDGE_KEY, JSON.stringify(pending));
    await this.journal.flush();
  }

  async refreshBridge() {
    const snapshot = this.snapshot;
    if (!this.bridgeBinary || !isFresh(snapshot) || snapshot.operator_bridge !== 1) return;
    const pending = this.bridgePending();
    if (!pending) return;
    const ids = Object.keys(pending).filter((id) => id !== this.bridgeSubmitting);
    if (ids.length === 0) return;
    const id = ids[this.bridgeCursor++ % ids.length];
    const original = pending[id].history;
    if (!sameState(original, snapshot.history)) {
      this.bridgeStates[id] = "state root mismatch · inspect original engine";
      return;
    }
    try {
      const response = await this.bridgeCall("status", id, original);
      if (!this.bridgePending()?.[id] || !isFresh(this.snapshot) || !sameHistory(snapshot.history, this.snapshot.history)
        || snapshot.publisher_epoch !== this.publisherEpoch) return;
      if (response.ok === true && sameHistory(response.history, snapshot.history)) {
        if (response.lookup.ok) await this.observeBridge(id, original, response.lookup.result, response.operation, response.historical);
        else this.bridgeStates[id] = response.historical ? "historical · reconcile before retry"
          : response.lookup.error?.code === "NOT_FOUND" ? "no receipt · outcome unknown"
          : response.lookup.error?.code || "outcome unknown";
      } else {
        this.bridgeStates[id] = response.error?.code || "outcome unknown";
      }
    } catch {
      this.bridgeStates[id] = "bridge unavailable · checking receipt";
    }
  }

  async submitBridge(snapshot, request) {
    if (!this.bridgeBinary || snapshot.operator_bridge !== 1 || !snapshot.history || !this.bridgeStateMatches(snapshot)) {
      this.lastReceipt = { ok: false, error: { code: "BRIDGE_UNAVAILABLE", message: "Expected the configured local Operator bridge and enrolled state root" } };
      return;
    }
    const pending = this.bridgePending();
    if (!pending || Object.keys(pending).length >= BRIDGE_LIMIT - (request.op === "attempt.cancel" ? 0 : 1) || this.bridgeSubmitting) {
      this.lastReceipt = { ok: false, error: { code: "PENDING_LIMIT", message: "Resolve pending commands before submitting more" } };
      return;
    }
    const { publisher_epoch, expires_at_ms, ...packet } = request;
    const draft = JSON.stringify({ publisher_epoch, expires_at_ms, request: packet });
    if (draft.length > 65536 || encodeURIComponent(draft).replace(/%[0-9A-F]{2}/g, "_").length > 65536) {
      this.lastReceipt = { ok: false, error: { code: "INVALID_DRAFT", message: "Operator command exceeds the 64 KiB draft limit" } };
      return;
    }
    const id = request.request_id;
    this.bridgeSubmitting = id;
    this.bridgeStates[id] = "pending submission";
    pending[id] = { history: packet.history, publisher_epoch, op: packet.op };
    this.journal.setItem(BRIDGE_KEY, JSON.stringify(pending));
    this.journal.setItem(STATE_KEY, JSON.stringify([packet.history.state_id, packet.history.lineage_id]));
    try {
      await this.journal.flush();
      await this.writeTransportFile(this.transportHome() + "/operator-bridge-draft-" + id, draft);
      const response = await this.bridgeCall("submit", id);
      if (this.publisherEpoch !== publisher_epoch || !sameHistory(this.snapshot?.history, packet.history)) return;
      if (response.ok && !sameHistory(response.history, packet.history)) return;
      await this.observeBridge(id, packet.history, response, null, false);
    } catch {
      this.bridgeStates[id] = "submission unconfirmed · checking receipt";
    } finally {
      this.bridgeSubmitting = null;
    }
  }

  async sendOperator(op, body) {
    const snapshot = this.snapshot;
    if (!isFresh(snapshot) || !snapshot.publisher_epoch || snapshot.restore_quarantined
      || (snapshot.operator_ingress_held && !this.bridgeConfigured)) {
      this.lastReceipt = { ok: false, error: { code: "STALE_SNAPSHOT", message: "Mutations require a fresh, writable engine projection" } };
      return;
    }
    if (this.pendingOperator()) {
      if (this._refreshNow) await this._refreshNow();
      if (this.pendingOperator() || snapshot.publisher_epoch !== this.publisherEpoch) return;
    }
    const req = {
      v: 1,
      request_id: `mod-${snapshot.publisher_epoch}-${Date.now()}-${Math.random().toString(36).slice(2)}`,
      publisher_epoch: snapshot.publisher_epoch,
      history: snapshot.history,
      expires_at_ms: snapshot.expires_at_ms,
      op,
    };
    if (body !== undefined) req.body = body;
    if (this.bridgeConfigured === null) return;
    if (this.bridgeConfigured) return this.submitBridge(snapshot, req);
    const home = this.transportHome();
    const draft = home + "/operator-draft-" + req.request_id;
    this.lastReceipt = null;
    this.journal.setItem(PENDING_KEY, JSON.stringify({
      request_id: req.request_id, publisher_epoch: req.publisher_epoch, expires_at_ms: req.expires_at_ms, op,
    }));
    try {
      await this.journal.flush();
      await this.writeTransportFile(draft, JSON.stringify(req));
      const result = await exec("/usr/bin/ln", ["-T", "--", draft, home + "/operator-spool.json"], { on: this.transportMachine() });
      if (result.code !== 0) throw new Error("could not publish Operator command");
    } catch {
      this.lastReceipt = { ok: false, error: { code: "OUTCOME_UNKNOWN", message: "Submission could not be confirmed. Inspect state before submitting again." } };
    } finally {
      try {
        await exec("/usr/bin/rm", ["-f", "--", draft], { on: this.transportMachine() });
      } catch {
        // The engine only accepts the published path, never a draft.
      }
    }
  }

  focusRole(role) {
    if (!isFresh(this.snapshot)) return;
    const row = this.snapshot.runtime.panes.find((pin) => pin.role === role);
    const pane = nativePane(row, this.transportMachine());
    if (pane) run("pane.focus", { terminal: pane.terminal });
  }

  selectedTaskRow() {
    const tasks = this.snapshot?.tasks || [];
    if (tasks.length === 0) return null;
    return tasks.find((t) => t.task_id === this.selectedTask) ?? tasks[0];
  }

  targetRefFor(worktree) {
    if (this.sharedTargetRef) {
      const objId = this.snapshot?.objective?.objective_id || 1;
      return `refs/orchestration/candidates/obj-${objId}`;
    }
    return `refs/orchestration/candidates/a${worktree.attempt_id}`;
  }

  loadObjectiveTemplate(mode) {
    if (!isFresh(this.snapshot) || this.snapshot.objective || this.objectivePending()) return;
    this.objectiveMode = mode;
    this.objectiveDraft = { ...OBJECTIVE_TEMPLATES[mode] };
    this.objectiveError = null;
  }

  pasteObjectiveField(field, cx) {
    if (!isFresh(this.snapshot) || this.snapshot.objective || this.objectivePending()) return;
    const text = cx.read_from_clipboard();
    const label = field === "goal" ? "Goal" : "Acceptance criterion";
    if (typeof text !== "string" || !validObjectiveText(text)) {
      const existing = this.objectiveDraft[field] ? " Previous text kept." : "";
      this.objectiveError = `${label} needs 1–2,048 bytes of printable text or newlines on the clipboard.${existing}`;
      return;
    }
    this.objectiveDraft[field] = text;
    this.objectiveError = null;
  }

  objectivePending() {
    return this.objectiveCommitted || this.pendingOperator()?.op === "objective.open"
      || Object.values(this.bridgePending() || {}).some((entry) => entry?.op === "objective.open");
  }

  async submitObjective() {
    if (!isFresh(this.snapshot) || this.snapshot.objective || this.objectivePending()) return;
    const { goal, criterion } = this.objectiveDraft;
    if (!validObjectiveText(goal) || !validObjectiveText(criterion)) {
      this.objectiveError = "Enter a goal and acceptance criterion. Each must be at most 2,048 bytes, with printable text or newlines.";
      return;
    }
    await this.sendOperator("objective.open", { goal, criterion });
  }

  async adjustCapacity(delta) {
    if (!isFresh(this.snapshot) || !this.snapshot.scheduler) return;
    const sched = this.snapshot.scheduler;
    const nextCap = Math.max(1, Math.min(4, (sched.worker_capacity || 1) + delta));
    await this.sendOperator("scheduler.configure", {
      worker_capacity: nextCap,
      max_fan_out: sched.max_fan_out || 8,
    });
  }

  async cycleProfile(role) {
    if (!isFresh(this.snapshot)) return;
    const eligible = (this.snapshot.profiles || []).filter((p) => p.role === role && p.admitted && p.enabled);
    if (eligible.length === 0) return;
    const objProfiles = this.snapshot.objective_profiles || {};
    const field = role === "supervisor" ? "supervisor_profile_id" : "default_worker_profile_id";
    const cur = objProfiles[field];
    const idx = eligible.findIndex((p) => p.id === cur);
    const next = eligible[(idx + 1) % eligible.length];
    await this.sendOperator("objective.profiles", { [field]: next.id });
  }

  paletteTarget(rows, eligible) {
    return rows.find(eligible);
  }

  async cancelSelectedAttempt() {
    const task = this.selectedTaskRow();
    const att = this.paletteTarget(this.snapshot?.attempts || [], (a) =>
      a.task_id === task?.task_id && (a.state === "active" || a.state === "queued"));
    if (att) {
      await this.sendOperator("attempt.cancel", { attempt_id: att.attempt_id, reason: "operator_cancelled" });
    }
  }

  reviewPayload(task) {
    const worktree = (this.snapshot?.git_worktrees || []).find((w) =>
      w.attempt_id === task.attempt_id && w.candidate_oid &&
      (w.verification_outcome === "passed" || w.verification_outcome === "scope_only"));
    return {
      attempt_id: task.attempt_id,
      report_id: task.details.report.report_id,
      ...(worktree ? { candidate_oid: worktree.candidate_oid } : {}),
    };
  }

  async acceptSelectedReport() {
    const sel = this.snapshot?.tasks.find((task) => task.task_id === this.selectedTask);
    if (!sel?.attempt_id || !sel?.details?.report || sel.details.report.accepted) return;
    const canAccept = sel.details?.verification ? sel.details.verification.can_accept === true : true;
    if (!canAccept) return;
    await this.sendOperator("review.accept", this.reviewPayload(sel));
  }

  async previewWorktree(w, rep) {
    await this.sendOperator("git.delivery_preview", {
      attempt_id: w.attempt_id,
      report_id: rep.report_id,
      target_ref: this.targetRefFor(w),
      base_oid: w.base_oid,
      candidate_oid: w.candidate_oid,
    });
  }

  async previewSelectedWorktree() {
    const tasks = this.snapshot?.tasks || [];
    const worktrees = this.snapshot?.git_worktrees || [];
    const sel = this.selectedTaskRow();
    const ordered = sel ? [sel, ...tasks.filter((t) => t.task_id !== sel.task_id)] : tasks;
    for (const t of ordered) {
      const w = worktrees.find((wt) => wt.attempt_id === t.attempt_id && wt.candidate_oid);
      const rep = t.details?.report;
      if (w && rep?.accepted) {
        await this.previewWorktree(w, rep);
        return;
      }
    }
  }

  async combineDelivery(d) {
    const worktrees = this.snapshot?.git_worktrees || [];
    const wt = worktrees.find((item) => item.worktree_id === d.worktree_id);
    const parentDir = wt?.worktree_path ? wt.worktree_path.slice(0, wt.worktree_path.lastIndexOf("/")) : "/tmp";
    const combinePath = `${parentDir}/combine-d${d.delivery_id}-${Date.now()}`;
    await this.sendOperator("git.delivery_combine", {
      delivery_id: d.delivery_id,
      combine_worktree_path: combinePath,
    });
  }

  async combineSelectedDelivery() {
    const d = this.paletteTarget(this.snapshot?.git_deliveries || [], (item) =>
      item.effect_state === "previewed" && !item.conflict && item.requires_combined_candidate);
    if (d) await this.combineDelivery(d);
  }

  async applySelectedDelivery() {
    const d = this.paletteTarget(this.snapshot?.git_deliveries || [], (item) =>
      item.effect_state === "previewed" && !item.conflict && !item.requires_combined_candidate);
    if (d) await this.sendOperator("git.delivery_apply", { delivery_id: d.delivery_id });
  }

  async reconcileSelectedDelivery() {
    const d = this.paletteTarget(this.snapshot?.git_deliveries || [], (item) =>
      item.effect_state === "claimed" || item.effect_state === "uncertain");
    if (d) await this.sendOperator("git.delivery_reconcile", { delivery_id: d.delivery_id, action: "inspect" });
  }

  async cleanupSelectedWorktree() {
    const deliveries = this.snapshot?.git_deliveries || [];
    const w = this.paletteTarget(this.snapshot?.git_worktrees || [], (item) => {
      const hasUnresolved = deliveries.some((d) =>
        d.worktree_id === item.worktree_id && (d.effect_state === "claimed" || d.effect_state === "uncertain"));
      const applied = deliveries.some((d) => d.worktree_id === item.worktree_id && d.effect_state === "applied");
      return ["verified", "retained"].includes(item.state) && applied && !hasUnresolved && item.retention_policy !== "retain";
    });
    if (w) {
      await this.sendOperator("git.worktree_cleanup", {
        repo_path: w.canonical_root,
        worktree_path: w.worktree_path,
      });
    }
  }

  renderTabs() {
    const colors = theme();
    const tabs = [
      ["workspace", "Workspace"],
      ["profiles", "Profiles"],
      ["agents", "Agents"],
      ["delivery", "Delivery"],
    ];
    const bar = div().flex().flex_row().gap(4).py(4);
    for (const [id, label] of tabs) {
      const active = this.activeTab === id;
      bar.child(
        div().id(`tab-${id}`).cursor_pointer().rounded(5).px(8).py(5)
          .bg(active ? colors.selected : colors.chrome)
          .text_color(active ? colors.foreground : colors.muted)
          .on_click((_ev, cx) => { this.activeTab = id; cx.notify(); })
          .child(label)
      );
    }
    return bar;
  }

  renderWorkspace(snap) {
    const box = div().flex().flex_col().gap(6);
    const {
      objective, scheduler, unacknowledged,
      objective_profiles: objProfiles = {},
      git_repos: repos = [],
      completion_proposal: proposal,
      runtime,
    } = snap;

    const repoLabel = repos.length > 0 ? repos[0].canonical_root : "No registered Git repo (read-only workspace)";
    box.child(div().child(`Repo: ${excerpt(repoLabel, 64)}`));
    box.child(div().child(`Sup profile: ${objProfiles.supervisor_profile_id || "unset"} · Worker: ${objProfiles.default_worker_profile_id || "unset"}`));

    const objectiveText = (id, value) => div().id(id).max_h(80).overflow_y_scroll().whitespace_normal().child(value);
    if (objective) {
      box.child(div().font_semibold().child("Active Objective"));
      box.child(div().child("Goal")).child(objectiveText("active-objective-goal", objective.goal));
      box.child(div().child("Acceptance criterion")).child(objectiveText("active-objective-criterion", objective.criterion));
    } else {
      box.child(div().font_semibold().child("New objective"));
      if (this.objectivePending()) {
        box.child(div().child(this.objectiveCommitted ? "Objective saved. Waiting for workspace to refresh." : "Objective submission pending."));
      } else {
        const templates = div().flex().gap(12);
        for (const [mode, label] of [["read_only", "Use read-only template"], ["worktree", "Use worktree template"]]) {
          templates.child(div().id(`objective-template-${mode}`).cursor_pointer().py(2).on_click((_ev, cx) => {
            this.loadObjectiveTemplate(mode);
            cx.notify();
          }).child(label));
        }
        box.child(templates);
        for (const [field, label] of [["goal", "Goal"], ["criterion", "Acceptance criterion"]]) {
          box.child(div().id(`paste-objective-${field}`).cursor_pointer().py(2)
            .on_click((_ev, cx) => {
              this.pasteObjectiveField(field, cx);
              cx.notify();
            }).child(`Paste ${label.toLowerCase()}`));
          box.child(objectiveText(`preview-objective-${field}`, this.objectiveDraft[field] || `${label} is empty`));
        }
        if (this.objectiveError) box.child(div().child(this.objectiveError));
        box.child(div().id("submit-objective").cursor_pointer().py(4)
          .on_click(async (_ev, cx) => {
            await this.submitObjective();
            cx.notify();
          })
          .child("Submit objective"));
      }
    }

    if (scheduler) {
      const cap = `${scheduler.occupied_slots}/${scheduler.worker_capacity} slots (max fan-out ${scheduler.max_fan_out})`;
      const pauseLabel = scheduler.paused ? "PAUSED (Resume)" : "RUNNING (Pause)";
      box.child(
        div().id("toggle-pause").cursor_pointer().py(2)
          .on_click(async (_ev, cx) => {
            const op = scheduler.paused ? "scheduler.resume" : "scheduler.pause";
            await this.sendOperator(op, op === "scheduler.pause" ? { reason: "operator_ui" } : undefined);
            cx.notify();
          })
          .child(`Scheduler: ${cap} · ${pauseLabel}`)
      );
      box.child(
        div().id("cap-inc").cursor_pointer().py(2)
          .on_click(async (_ev, cx) => {
            await this.adjustCapacity(1);
            cx.notify();
          })
          .child(`+ Increase capacity (current ${scheduler.worker_capacity})`)
      );
    }

    box.child(div().child(`Attention: ${unacknowledged} unacknowledged inbox items`));
    if (runtime.state !== "observed") box.child(div().child("Diagnostic: Terminal pins unavailable or core disconnected."));
    if (snap.runtime_watch?.seq === null) box.child(div().child("Diagnostic: Event stream disconnected (polling fallback)."));

    if (proposal) {
      box.child(div().font_semibold().child(`Completion Proposal #${proposal.proposal_id}`));
      box.child(div().child(`Reports: ${proposal.report_ids.join(", ")}`));
      box.child(div().child(excerpt(proposal.summary, 200)));
    }
    return box;
  }

  renderProfiles(snap) {
    const box = div().id("orchestration-profiles").flex_1().min_h(0).overflow_y_scroll().flex().flex_col().gap(4);
    const { profiles = [], provider_runtime: runtime, objective_profiles: objProfiles = {} } = snap;
    box.child(div().font_semibold().child("Provider configuration"));
    if (runtime) {
      for (const [id, label] of Object.entries(PROVIDER_NAMES)) {
        const { reference_version: version, config } = runtime[id];
        box.child(div().font_semibold().child(label));
        const observed = snap.provider_runs?.find(run => run.provider === id && run.cli_version)?.cli_version;
        box.child(div().text_color(theme().dim).child(observed
          ? `Last observed CLI · ${observed}` : "CLI version not yet observed in a run"));
        if (version) box.child(div().text_color(theme().dim).child(`Qualification reference · ${version}`));
        if (!config) {
          box.child(div().child("No runtime configured. Set runtime-config.json and restart the engine."));
          continue;
        }
        const model = config.model || (config.provider_model_selection ? "provider default" : "unavailable");
        const detail = [config.mode, config.route && `route ${config.route}`, `model ${model}`,
          config.reasoning_effort && `reasoning ${config.reasoning_effort}`].filter(Boolean);
        box.child(div().child(detail.join(" · ")));
        if (id === "omp") {
          this.renderRelayBudget(box, config);
        } else {
          const time = config.invocation_timeout_secs ? ` · ${config.invocation_timeout_secs}s invocation limit` : "";
          box.child(div().child(`${config.turn_limit} turns · ${config.turn_timeout_secs}s per turn${time}`));
          if (config.mode !== "offline" && config.mode !== "offline_acp") {
            box.child(div().child("Native account and networking · turn limits do not cap requests or spend"));
          }
        }
      }
      box.child(div().child("Reference versions identify the qualification baseline. The engine checks session and scope at launch."));
    } else {
      box.child(div().child("Running engine does not publish provider settings. Inspect with caor doctor."));
    }

    this.renderLaunchChecklist(box, snap);
    box.child(div().font_semibold().mt(4).child("Objective profiles"));
    for (const p of profiles.slice(0, 10)) {
      const effort = p.reasoning_effort ? `/${p.reasoning_effort}` : "";
      const adm = p.admitted
        ? "selectable for objective routing"
        : p.external_scoped_admission
          ? "external_scoped=true, managed_admission=false"
          : `gated (${p.admission_reason || "unqualified"})`;
      const selectedSup = objProfiles.supervisor_profile_id === p.id ? " [SUP]" : "";
      const selectedW = objProfiles.default_worker_profile_id === p.id ? " [WRK]" : "";
      box.child(div().child(`${p.id}${selectedSup}${selectedW} · ${p.role} · ${p.provider}/${p.model}${effort} · ${p.work_scope} · ${adm}`));
      if (p.admitted && p.enabled) {
        const field = p.role === "supervisor" ? "supervisor_profile_id" : "default_worker_profile_id";
        box.child(
          div().id(`select-prof-${p.id}`).cursor_pointer().py(1)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("objective.profiles", { [field]: p.id });
              cx.notify();
            })
            .child(`-> Set as ${p.role} profile`)
        );
      } else if (p.external_scoped_admission && p.enabled && p.role === "supervisor") {
        box.child(
          div().id(`select-ext-prof-${p.id}`).cursor_pointer().py(1)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("objective.profiles", {
                supervisor_profile_id: p.id,
                allow_external_scoped: true,
              });
              cx.notify();
            })
            .child(`-> Select as attended external-scoped ${p.role} (managed_admission=false)`)
        );
      } else if (p.provider === "omp" && p.work_scope === "worktree" && p.enabled && p.role === "worker") {
        box.child(
          div().id(`auth-wt-prof-${p.id}`).cursor_pointer().py(1)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("objective.profiles", {
                default_worker_profile_id: p.id,
                authorize_writable_workers: true,
              });
              cx.notify();
            })
            .child("-> Authorize isolated writable worktree profile for this objective")
        );
      } else {
        box.child(div().child(`Disabled: ${p.admission_reason || "profile not admitted"}`));
      }
    }
    return box;
  }

  renderLaunchChecklist(box, snap) {
    const queued = (snap.attempts || []).filter((a) => a.state === "queued" && a.native_provider);
    if (!queued.length) return;
    box.child(div().font_semibold().mt(4).child("Queued native assignments"));
    if (this.workerLaunchError) box.child(div().child(this.workerLaunchError));
    for (const attempt of queued.slice(0, 6)) {
      const label = PROVIDER_NAMES[attempt.native_provider] || attempt.native_provider;
      const config = snap.provider_runtime?.[attempt.native_provider]?.config;
      box.child(div().child(`T${attempt.task_id} rev ${attempt.task_rev} · attempt ${attempt.attempt_id} · ${label} Worker`));
      if (attempt.scope_kind === "worktree") {
        const worktree = (snap.git_worktrees || []).find((w) => w.attempt_id === attempt.attempt_id
          && w.worktree_path === attempt.worktree_path && w.owner_generation === snap.history?.generation);
        if (worktree) {
          box.child(div().whitespace_normal().child(`Registered write scope: ${worktree.work_scope} · ${worktree.worktree_path}`));
        }
        if (!worktree?.writer_ownership_ready) {
          box.child(div().child("Wait for a settled worktree owned by this attempt."));
        }
      } else {
        box.child(div().child("Read-only assignment"));
      }
      if (snap.restore_quarantined) {
        box.child(div().child("Launch held by recovery quarantine."));
      } else if (!config) {
        box.child(div().child(`Confirm ${label} runtime configuration before launch.`));
      } else if (config.relay?.ledger?.state === "exhausted" || config.relay?.ledger?.state === "unavailable") {
        box.child(div().child("Resolve the relay allowance shown above before launch."));
      }
      const draft = this.workerLaunchDraft;
      const id = attempt.attempt_id;
      const target = this.workerLaunchTarget(id);
      if (!target) continue;
      if (draft?.body.attempt_id === id && JSON.stringify(target) === JSON.stringify(draft)) {
        box.child(div().whitespace_normal().child(draft.summary));
        box.child(div().id(`confirm-worker-${id}`).cursor_pointer()
          .on_click(async (_ev, cx) => { await this.confirmWorkerLaunch(); cx.notify(); })
          .child(`Confirm launch for attempt ${id}`));
        box.child(div().id(`dismiss-worker-${id}`).cursor_pointer()
          .on_click((_ev, cx) => { this.workerLaunchDraft = null; cx.notify(); })
          .child("Dismiss launch review"));
      } else {
        box.child(div().id(`review-worker-${id}`).cursor_pointer()
          .on_click((_ev, cx) => { this.reviewWorkerLaunch(id); cx.notify(); })
          .child(`Review launch for attempt ${id}`));
      }
    }
  }

  workerLaunchTarget(id) {
    const snap = this.snapshot;
    if (!isFresh(snap) || !snap.history || !snap.publisher_epoch || snap.restore_quarantined) return null;
    if (this.bridgeConfigured ? (!this.bridgeBinary || snap.operator_bridge !== 1 || !this.bridgeStateMatches(snap))
      : (this.bridgeConfigured !== false || snap.operator_ingress_held)) return null;
    const pending = this.bridgePending();
    if (!pending || this.pendingOperator() || Object.values(pending).some((p) => p.op === "provider.launch_worker")) return null;
    const attempt = snap.attempts?.find((a) => a.attempt_id === id && a.state === "queued");
    if (!attempt || snap.provider_runs?.some((r) => r.attempt_id === id)
      || (this.lastReceipt?.ok && this.lastReceipt.result?.run_id && this.lastReceipt.result.attempt_id === id)) return null;
    const provider = attempt.native_provider;
    const config = snap.provider_runtime?.[provider]?.config;
    if (!config?.operator_worker_launch || config.auto_dispatch) return null;
    const ledger = config.relay?.ledger;
    if (config.relay && (!Number.isSafeInteger(ledger?.next_run) || ledger.next_run <= 0)) return null;
    const worktree = snap.git_worktrees?.find((w) => w.attempt_id === id && w.worktree_path === attempt.worktree_path
      && w.owner_generation === snap.history.generation && w.writer_ownership_ready);
    if (attempt.scope_kind === "worktree" && !worktree?.resource_id) return null;
    const body = { provider, mode: config.mode, attempt_id: id, task_rev: attempt.task_rev, resource_id: worktree?.resource_id ?? null };
    const limits = ledger ? `up to ${ledger.next_run} relay accepts · ${config.session_timeout_secs}s session`
      : config.fixture_relay ? "Synthetic relay fixture"
      : `${config.turn_limit} turns · ${config.turn_timeout_secs}s per turn${config.invocation_timeout_secs ? ` · ${config.invocation_timeout_secs}s invocation` : ""}`;
    const summary = [
      `T${attempt.task_id} rev ${attempt.task_rev} · attempt ${id} · ${PROVIDER_NAMES[provider]} Worker`,
      [config.mode, config.route, config.model || (config.provider_model_selection ? "provider default" : null), config.reasoning_effort].filter(Boolean).join(" · "),
      worktree ? `${worktree.work_scope} in ${worktree.worktree_path}` : "Read-only assignment",
      limits,
    ].join(" · ");
    return { body, history: snap.history, publisher: snap.publisher_epoch, summary };
  }

  reviewWorkerLaunch(id) {
    this.workerLaunchDraft = this.workerLaunchTarget(id);
    this.workerLaunchError = this.workerLaunchDraft ? null : "Worker launch is unavailable for this assignment.";
  }

  async confirmWorkerLaunch() {
    const draft = this.workerLaunchDraft;
    if (!draft) return;
    this.workerLaunchDraft = null;
    const current = this.workerLaunchTarget(draft.body.attempt_id);
    if (JSON.stringify(current) !== JSON.stringify(draft)) {
      this.workerLaunchError = "Launch details changed. Review the current assignment again.";
      return;
    }
    await this.sendOperator("provider.launch_worker", draft.body);
  }

  renderRelayBudget(box, config) {
    if (!config.relay) {
      box.child(div().child(config.fixture_relay ? "Fixture relay · engine relay ledger is unused" : "Offline RPC probe"));
      return;
    }
    const { per_run, total, ledger, max_output_tokens, request_timeout_secs } = config.relay;
    box.child(div().child(`Relay caps: ${per_run} per run · ${total} for this state root`));
    if (!ledger || ledger.state === "unavailable") {
      box.child(div().child("Relay allowance unavailable. Inspect the ledger before starting OMP."));
    } else if (ledger.state === "exhausted") {
      box.child(div().child(`Relay budget exhausted · ${ledger.used} accepts recorded · 0 remaining`));
    } else if (ledger.state === "not_created") {
      box.child(div().child(`No relay ledger yet · up to ${ledger.next_run} accepts for the next run`));
    } else {
      box.child(div().child(`${ledger.used} used · ${ledger.remaining} remaining · up to ${ledger.next_run} for the next run`));
    }
    box.child(div().child(`${max_output_tokens} requested output tokens per completion · ${request_timeout_secs}s relay timeout · ${config.session_timeout_secs}s session`));
    box.child(div().child(config.auto_dispatch ? "Auto-dispatch enabled" : "Explicit Operator dispatch"));
  }

  renderAgentsAndTasks(snap) {
    const box = div().flex().flex_col().gap(6);
    const {
      runtime, sessions = [], provider_runs: providerRuns = [],
      tasks = [], groups = [], dependencies = [], attempts = [], inbox = [],
    } = snap;

    const processes = div().flex().flex_col().gap(6);
    processes.child(div().font_semibold().child("Terminals & Engine Processes"));
    const extSup = snap.external_supervisor;
    if (extSup?.attached) {
      processes.child(div().child(
        `External Supervisor: ${extSup.provider} (${extSup.profile_id}) · session=${extSup.session_id} · grant=${extSup.grant_id} · managed_admission=false (attended)`
      ));
      processes.child(
        div().id("detach-ext-sup").cursor_pointer().py(1)
          .on_click(async (_ev, cx) => {
            await this.sendOperator("supervisor.detach_external", {});
            cx.notify();
          })
          .child("Detach external Supervisor session")
      );
    } else {
      processes.child(div().child("External Supervisor: none attached"));
    }
    for (const role of ["supervisor", "worker"]) {
      const row = runtime.panes.find((pin) => pin.role === role);
      const label = role === "worker" ? "Worker" : "Supervisor";
      if (nativePane(row)) {
        processes.child(div().id("focus-" + role).cursor_pointer().py(2)
          .on_click(() => this.focusRole(role)).child(`Focus verified ${label} pane (${row.address})`));
      } else {
        processes.child(div().child(`${label} native pane: unavailable (engine-managed or unattached)`));
      }
      const runs = providerRuns.filter((item) => item.role === role);
      const sess = sessions.find((item) => item.role === role);
      for (const pr of runs) {
        const st = pr.state === "uncertain" ? "needs reconciliation · retain reservation" : pr.state;
        const profile = pr.profile_revision === "codex-app-server-trusted-native-v1"
          ? "Trusted Native · provider policy trusted"
          : pr.profile_revision;
        processes.child(div().child(`Engine ${label} · ${pr.provider} · ${statusCue(st)} ${st}`));
        const detail = [profile, pr.reported_model, pr.session_id && `session=${pr.session_id}`,
          pr.attempt_id && `attempt=${pr.attempt_id}`, pr.worktree_path, pr.reason].filter(Boolean);
        if (detail.length) processes.child(div().child(detail.join(" · ")));
        if (pr.run_id && ["requested", "starting", "ready"].includes(pr.state)) {
          processes.child(div().id(`provider-stop-${pr.run_id}`).cursor_pointer().py(1)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("provider.stop_offline", {run_id: pr.run_id});
              cx.notify();
            }).child("Stop owned invocation"));
        }
      }
      if (!runs.length && sess) {
        processes.child(div().child(`Session ${label} · ${sess.provider} · ${sess.grant_revoked ? "grant revoked" : "active grant"}`));
      }
    }

    if (groups.length > 0 || dependencies.length > 0) {
      processes.child(div().font_semibold().child("Groups & Dependencies"));
      for (const g of groups.slice(0, 4)) {
        const mem = g.members.map((m) => `T${m.task_id}${m.required ? "*" : ""}`).join(", ");
        processes.child(div().child(`Group #${g.group_id} (${g.name}): [${mem}]`));
      }
      for (const d of dependencies.slice(0, 6)) {
        processes.child(div().child(`T${d.task_id} depends on T${d.depends_on_task_id} (${d.kind}@rev${d.required_rev})`));
      }
    }

    const recent = tasks.slice(0, 8);
    const selected = tasks.find((t) => t.task_id === this.selectedTask);
    if (selected && !recent.includes(selected)) recent.push(selected);
    if (recent.length > 0) box.child(div().font_semibold().child("Tasks"));
    for (const task of recent) {
      const state = task.effect === "uncertain" ? "uncertain" : task.state;
      const vState = task.details?.verification?.state;
      const badge = vState && vState !== state ? `${state} · ${vState.replaceAll("_", " ")}` : state;
      const mark = selected?.task_id === task.task_id ? "> " : "  ";
      const scope = task.details?.worktree_path ? ` [${excerpt(task.details.worktree_path, 24)}]` : "";
      box.child(
        div().id(`task-${task.task_id}`).cursor_pointer()
          .on_click((_ev, cx) => { this.selectedTask = task.task_id; cx.notify(); })
          .child(`${mark}T${task.task_id} ${statusCue(state)} ${excerpt(task.details?.brief, 42)}${scope} · ${badge}`)
      );
    }

    if (selected?.details) {
      const taskAttempts = attempts.filter((a) => a.task_id === selected.task_id);
      box.child(div().font_semibold().child(`Task #${selected.task_id} · ${excerpt(selected.details.brief)}`));
      box.child(div().child(`Criterion: ${excerpt(selected.details.criterion, 120)}`));
      if (selected.details.report) {
        box.child(div().id("open-selected-report").cursor_pointer().py(2)
          .on_click((_ev, cx) => { this.activeTab = "delivery"; cx.notify(); })
          .child(`Review Report #${selected.details.report.report_id}`));
      }
      if (selected.details.source_report_id) {
        box.child(div().child(`Follow-up to report #${selected.details.source_report_id}`));
      }
      for (const a of taskAttempts.slice(0, 3)) {
        const route = a.native_provider ? ` · routed to ${a.native_provider}` : "";
        box.child(div().child(`Attempt #${a.attempt_id} (rev ${a.task_rev}) · ${a.state} · ${a.scope_kind}${route}`));
        if (a.state === "active" || a.state === "queued") {
          box.child(
            div().id(`cancel-att-${a.attempt_id}`).cursor_pointer().py(1)
              .on_click(async (_ev, cx) => {
                await this.sendOperator("attempt.cancel", { attempt_id: a.attempt_id, reason: "operator_cancelled" });
                cx.notify();
              })
              .child(`Cancel Attempt #${a.attempt_id} (retains slot until exit)`)
          );
        }
      }
      for (const item of inbox.filter((m) => m.attempt_id === selected.attempt_id).slice(0, 3)) {
        const content = item.body?.text ? ` · ${excerpt(item.body.text, 80)}` : "";
        box.child(div().child(`${item.recipient} · ${item.kind} · ${item.acknowledged ? "ACK" : "Unread"}${content}`));
      }
    }
    return box.child(processes);
  }

  renderDelivery(snap) {
    const box = div().flex().flex_col().gap(4);
    const { tasks = [], git_worktrees: worktrees = [], git_deliveries: deliveries = [] } = snap;

    box.child(div().font_semibold().child("Report Review & Provenance"));
    const selected = tasks.find((t) => t.task_id === this.selectedTask);
    const recentReports = tasks.filter((t) => t !== selected && t.details?.report);
    if (selected?.details?.report) recentReports.unshift(selected);
    for (const task of recentReports.slice(0, 6)) {
      const rep = task.details?.report;
      if (!rep) continue;
      const verif = task.details?.verification;
      const label = rep.accepted ? "Accepted"
        : verif?.status === "pending" ? "Reported · verification pending"
        : verif?.status === "missing" ? "Reported · verification missing"
        : verif?.status === "verified" ? "Verified · awaiting acceptance"
        : verif?.status === "failed" ? `Verification failed${verif.verification_outcome ? ` (${verif.verification_outcome})` : ""}`
        : verif?.status === "inconclusive" ? `Verification inconclusive${verif.verification_outcome ? ` (${verif.verification_outcome})` : verif.verification_phase ? ` (${verif.verification_phase})` : ""}`
        : "Reported · awaiting review";
      const canAccept = verif ? verif.can_accept === true : true;
      box.child(div().child(`${task === selected ? "Selected · " : ""}T${task.task_id}/A${task.attempt_id} Report #${rep.report_id} · ${label}`));
      box.child(div().child(excerpt(rep.summary, 180)));
      if (!rep.accepted && task.attempt_id && canAccept) {
        box.child(
          div().id(`accept-${rep.report_id}`).cursor_pointer().py(2)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("review.accept", this.reviewPayload(task));
              cx.notify();
            })
            .child(`Accept Report #${rep.report_id}`)
        );
      } else if (!rep.accepted && task.attempt_id) {
        const reason = verif?.status === "pending" ? "verification pending"
          : verif?.status === "missing" ? "verification missing"
          : verif?.status === "failed" ? "verification failed"
          : verif?.status === "inconclusive" ? "verification inconclusive"
          : "verified evidence required";
        box.child(div().child(`Accept disabled: ${reason}.`));
      }
    }

    box.child(div().font_semibold().child("Worktrees & Verified Evidence"));
    box.child(
      div().id("target-ref-toggle").cursor_pointer().py(1)
        .on_click((_ev, cx) => {
          this.sharedTargetRef = !this.sharedTargetRef;
          cx.notify();
        })
        .child(`Target ref mode: ${this.sharedTargetRef ? `Shared (obj-${snap.objective?.objective_id || 1})` : "Per-attempt (a<id>)"} (click to switch)`)
    );
    for (const w of worktrees.slice(0, 6)) {
      const testStr = w.verification_outcome === "scope_only" ? "scope only · tests not run"
        : w.verification_status === "verified" ? `verified (${w.verification_outcome || "passed"})`
        : w.verification_status === "pending" || w.verification_pending ? `verification pending (${w.verification_phase || "planned"})`
        : w.verification_status === "failed" ? `verification failed (${w.verification_outcome})`
        : w.verification_status === "inconclusive" ? `verification inconclusive (${w.verification_outcome || w.verification_phase || "unresolved"})`
        : w.verification_status === "missing" ? "verification missing"
        : w.verification_outcome || (w.verified_test_exit === null ? "untested" : `test=${w.verified_test_exit}`);
      box.child(div().child(`WT#${w.worktree_id} A${w.attempt_id || "-"} [${w.work_scope}] ${w.state} · base=${shortOid(w.base_oid)} cand=${shortOid(w.candidate_oid)} · ${testStr}`));
      if (w.verified_diff_stat) box.child(div().child(excerpt(w.verified_diff_stat, 120)));

      const taskForWt = tasks.find((t) => t.attempt_id === w.attempt_id);
      const rep = taskForWt?.details?.report;
      if (w.candidate_oid && rep?.accepted) {
        const targetRef = this.targetRefFor(w);
        box.child(
          div().id(`preview-wt-${w.worktree_id}`).cursor_pointer().py(2)
            .on_click(async (_ev, cx) => {
              await this.previewWorktree(w, rep);
              cx.notify();
            })
            .child(`Preview -> ${targetRef} (${shortOid(w.candidate_oid)})`)
        );
      } else if (w.candidate_oid) {
        box.child(div().child("Preview disabled: Operator report acceptance required first."));
      }

      const hasUnresolved = deliveries.some((d) => d.worktree_id === w.worktree_id && (d.effect_state === "claimed" || d.effect_state === "uncertain"));
      if (w.state !== "cleaned" && !hasUnresolved && w.retention_policy !== "retain") {
        box.child(
          div().id(`cleanup-wt-${w.worktree_id}`).cursor_pointer().py(1)
            .on_click(async (_ev, cx) => {
              await this.sendOperator("git.worktree_cleanup", { repo_path: w.canonical_root, worktree_path: w.worktree_path });
              cx.notify();
            })
            .child(`Cleanup WT#${w.worktree_id}`)
        );
      } else if (w.state !== "cleaned") {
        box.child(div().child(`Cleanup disabled: ${hasUnresolved ? "unresolved delivery" : "retention policy"}`));
      }
    }

    if (deliveries.length > 0) {
      box.child(div().font_semibold().child("Private-Ref Deliveries (CAS)"));
      for (const d of deliveries.slice(0, 6)) {
        const wt = worktrees.find((item) => item.worktree_id === d.worktree_id);
        const combined = wt?.candidate_oid && d.candidate_oid !== wt.candidate_oid;
        const combTag = combined ? " [combined]" : "";
        box.child(div().child(`D#${d.delivery_id} ${statusCue(d.effect_state)} ${d.effect_state}${combTag} · ${d.target_ref} (${shortOid(d.expected_old_oid)} -> ${shortOid(d.candidate_oid)})`));
        if (d.conflict) {
          box.child(div().child(`Conflict: ${excerpt(d.conflict_detail, 120)}`));
        } else if (d.effect_state === "previewed") {
          if (d.requires_combined_candidate) {
            box.child(
              div().id(`combine-del-${d.delivery_id}`).cursor_pointer().py(1)
                .on_click(async (_ev, cx) => {
                  await this.combineDelivery(d);
                  cx.notify();
                })
                .child(`Combine & Verify D#${d.delivery_id} (non-FF merge onto target_ref)`)
            );
            box.child(div().child("Apply disabled: Combine & Verify required for non-fast-forward target."));
          } else {
            box.child(
              div().id(`apply-del-${d.delivery_id}`).cursor_pointer().py(2)
                .on_click(async (_ev, cx) => {
                  await this.sendOperator("git.delivery_apply", { delivery_id: d.delivery_id });
                  cx.notify();
                })
                .child(`Approve & Apply D#${d.delivery_id} to private ref`)
            );
          }
        } else if (d.effect_state === "claimed" || d.effect_state === "uncertain") {
          box.child(
            div().id(`rec-ins-${d.delivery_id}`).cursor_pointer().py(1)
              .on_click(async (_ev, cx) => {
                await this.sendOperator("git.delivery_reconcile", { delivery_id: d.delivery_id, action: "inspect" });
                cx.notify();
              })
              .child(`Reconcile D#${d.delivery_id} (Inspect ref)`)
          );
        }
      }
    }
    return box;
  }

  render(embedded = false) {
    const colors = theme();
    const fresh = isFresh(this.snapshot);
    const held = this.snapshot?.restore_quarantined
      || (this.snapshot?.operator_ingress_held && !this.bridgeConfigured);
    const header = div().flex().flex_col().flex_none().gap(4).px(12).py(8)
      .bg(colors.chrome).border_b_1().border_color(colors.border)
      .child(div().flex().flex_row().items_center().justify_between().gap(6)
        .child(div().font_semibold().child("Orchestration"))
        .child(div().text_color(held ? colors.blocked : fresh ? colors.muted : colors.blocked)
          .child(held ? "Recovery hold" : fresh ? "Engine connected" : "Waiting for engine")))
      .child(this.renderTabs());
    const scroll = div().id(`caor-content-${this.activeTab}`).flex_1().min_h(0).overflow_y_scroll();
    const panel = div().p(12).flex().flex_col().gap(8);
    const shell = div().size_full().flex().flex_col().text_size(12)
      .bg(colors.surface).text_color(colors.foreground);
    if (!embedded) shell.child(header);
    const pending = this.pendingOperator();
    if (pending) {
      const unknown = !pending.request_id || pending.publisher_epoch !== this.publisherEpoch
        || Date.now() >= pending.expires_at_ms || this.lastReceipt?.error?.code === "OUTCOME_UNKNOWN";
      panel.child(div().child(unknown
        ? `Operator outcome unknown (${pending.request_id || "journal unreadable"}). Inspect the engine and external state before continuing.`
        : `Waiting for Operator receipt (${pending.request_id}).`));
    }
    for (const id of Object.keys(this.bridgePending() || {})) {
      panel.child(div().child(`Operator ${id} · ${this.bridgeStates?.[id] || "checking receipt"}`));
    }
    const retained = (this.snapshot?.git_operations || []).filter((op) =>
      op.fenced && (op.phase === "unresolved" || op.phase === "abandoned"));
    for (const op of retained.slice(0, 3)) {
      panel.child(div().child(`Resource fence retained · worktree ${op.worktree_id} · ${op.kind} ${op.phase}`));
    }
    if (this.lastBridgeResult) panel.child(div().child(`Operator result · ${this.lastBridgeResult}`));
    if (held) {
      panel.child(div().child("Operator mutations are held. Inspect engine recovery state."));
    }
    if (!fresh) {
      panel.child(div().child("Waiting for a fresh engine snapshot (mutations disabled while stale/disconnected)."))
        .child(div().child("If the engine did not start, check runtime-config.json with caor doctor <state>."));
      return shell.child(scroll.child(panel));
    }
    if (this.activeTab === "workspace") panel.child(this.renderWorkspace(this.snapshot));
    else if (this.activeTab === "profiles") panel.child(this.renderProfiles(this.snapshot));
    else if (this.activeTab === "agents") panel.child(this.renderAgentsAndTasks(this.snapshot));
    else panel.child(this.renderDelivery(this.snapshot));

    if (this.lastReceipt && !this.lastReceipt.ok) {
      panel.child(div().child(`Operator error: ${this.lastReceipt.error?.code || "FAILED"} · ${excerpt(this.lastReceipt.error?.message, 120)}`));
    }
    return shell.child(scroll.child(panel));
  }
}
