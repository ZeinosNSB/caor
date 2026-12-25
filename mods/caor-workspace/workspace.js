import { div } from "gpui-kit";
import { Textarea } from "gpui-base";
import { theme } from "herdr";
import { control, labelState, column, row, wrap, text, muted, field, pageHeader,
  action, panel, split, sectionTitle, state, stateColor, provider, taskTitle, selectable, sheet, well, kicker, sectionRule, icon, iconBox, chip, metricTile, workflowStepper, providerIcon, roleIcon, pressable, codeText } from "./ui.js";
import { agents, tasks, activity } from "./execution.js";
import { inbox, delivery } from "./review.js";
import { canSubmitAutomationRun, formatWorkerRole, projectWorkspace, supportsAutomation, formatScope } from "./model.js";
import { renderProfilesSurface, renderProviderSurface } from "./surfaces.js";
import { activeFleetStrip, commandHeader, contextualInspector, navigationRail, statusFooter, workflowFlowCanvas } from "./shell.js";

export const pages = [
  ["objectives", "Objective"], ["agents", "Agents"], ["tasks", "Tasks"], ["inbox", "Inbox"],
  ["activity", "Activity"], ["delivery", "Delivery"], ["settings", "Settings"],
];

function pendingCount(s) {
  const reviews = Object.values(s.review_queue?.counts || {}).reduce((sum, count) => sum + count, 0);
  return reviews + Number(s.completion_proposal?.disposition === "pending");
}

function portalHeader(host, width, attention) {
  const t = theme();
  const inline = width >= 1030;
  const showLabels = width >= 650;
  const tabs = wrap().gap(3).p(4).rounded(16).bg(t.chrome).border_1().border_color(t.border);
  for (const [id, label] of pages) {
    const active = host.route === id;
    const name = id === "inbox" && attention ? `Inbox, ${attention} pending` : label;
    tabs.child(pressable("nav-" + id, name, () => host.navigate(id)).flex().items_center().justify_center()
      .h(32).min_w(34).px(showLabels ? 9 : 7).gap(6).rounded(11).flex_none().tooltip(name)
      .border_1().border_color(active ? t.input : "#00000000")
      .when(active, el => el.bg(t.selected).accessibility_label(name + ", current view"))
      .text_color(active ? t.foreground : t.muted)
      .hover(el => el.bg(t.hover).text_color(t.foreground)).focus(el => el.border_color(t.accent))
      .child(icon(id === "objectives" ? "objective" : id, active ? t.accent : t.muted, 15))
      .when(showLabels, el => el.child(text(label, 12).font_medium()))
      .when(id === "inbox" && attention > 0, el => el.child(div().size(5).rounded_full().bg(t.blocked))));
  }
  const identity = row(9)
    .child(div().size(34).flex_none().rounded(12).bg(t.selected).flex().items_center()
      .justify_center().child(icon("brand", t.accent, 17)))
    .child(text("Orchestration", 14).font_semibold().truncate());
  const back = pressable("close-portal", "Back to terminal", () => host.closePortal())
    .flex().flex_none().items_center().gap(7).h(34).px(9).rounded_full().bg(t.raised)
    .border_1().border_color("#00000000").tooltip("Back to terminal (Esc)")
    .hover(el => el.bg(t.hover)).focus(el => el.border_color(t.accent))
    .child(icon("terminal", t.accent, 15))
    .when(width >= 460, el => el.child(text("Terminal", 12).font_semibold()))
    .child(text("Esc", 10).px(5).py(2).font_medium().rounded(5).bg(t.chrome).text_color(t.muted));
  return column(8).flex_none().px(14).pt(12).pb(10)
    .child(row(12).w_full().justify_between().child(identity).when(inline, el => el.child(tabs)).child(back))
    .when(!inline, el => el.child(row().justify_center().child(tabs)));
}

function connectionState(host) {
  const t = theme();
  const s = host.snapshot;
  const fresh = host.constructor.isFresh(s);
  const held = fresh && (s.restore_quarantined || (s.operator_ingress_held && !host.bridgeConfigured));
  return {
    fresh,
    label: held ? "Recovery hold" : fresh ? "Engine connected" : host.sawSnapshot ? "Engine stale" : "Engine disconnected",
    color: fresh && !held ? t.accent : t.blocked,
  };
}

export function statusBar(host) {
  const t = theme();
  const s = host.snapshot;
  const { fresh, label, color } = connectionState(host);
  const bridgeCount = Object.keys(host.bridgePending() || {}).length;
  const unknown = host.lastReceipt?.error?.code === "OUTCOME_UNKNOWN";
  const attention = fresh ? pendingCount(s) : 0;
  const pending = bridgeCount || host.pendingOperator();
  const status = unknown ? "Outcome unknown" : pending ? "Receipt pending" : label;
  const launch = (id, hint, activate) => pressable(id, hint, activate).flex().items_center().gap(5)
    .h(24).px(8).rounded_full().border_1().border_color("#00000000")
    .text_color(t.foreground).bg(t.surface).tooltip(hint)
    .hover(el => el.bg(t.hover)).focus(el => el.border_color(t.accent));
  return row(4).size_full().justify_center().bg(t.chrome)
    .child(launch("caor-launcher-button", "Open CAOR · " + status, () => host.navigate(host.route))
      .child(icon("brand", t.accent, 14)).child(text("CAOR", 11).font_semibold())
      .child(div().size(5).rounded_full().bg(unknown || pending ? t.blocked : color)))
    .when(attention > 0, el => el.child(launch("caor-launcher-inbox", `CAOR Inbox · ${attention} pending`,
      () => host.navigate("inbox")).child(icon("inbox", t.accent, 13))
      .child(text(attention > 99 ? "99+" : attention, 11))));
}

function banners(host, s) {
  const lines = [
    s.restore_quarantined || (s.operator_ingress_held && !host.bridgeConfigured) ? "Recovery hold · engine mutations are held." : null,
    host.selectionWarning, host.readError,
    host.lastReceipt?.ok === false ? "Operator receipt · " + (host.lastReceipt.error?.code || "FAILED") : null,
  ].filter(Boolean);
  return lines.length ? sheet(4).children(lines.map(line => text(line, 12).text_color(theme().blocked))) : null;
}

function policyPreview(policy, revision, run) {
  const t = theme();
  const limits = policy?.limits || {};
  const scopes = (policy?.write_scopes || []).map(p => p === "." ? "Root (.)" : p);
  const box = well(10).w(350).max_w_full().flex_none().p(14)
    .child(row(8).justify_between()
      .child(row(7).child(icon("shield", t.accent, 15)).child(text(revision != null ? "Policy r" + revision : "Automation policy", 13).font_semibold()))
      .when(Boolean(policy), el => el.child(chip(scopes.length ? "Worktree" : "Read-only", { glyph: scopes.length ? "branch" : "role-reviewer" }))));
  if (!policy) return box.child(muted("No automation policy configured yet."));
  box.child(sectionRule())
    .child(field("Repository", policy.repo_path))
    .child(column(4).child(muted("Supervisor profile")).child(chip(policy.supervisor_profile_id || "—", { glyph: "spark", color: t.foreground })))
    .child(column(4).child(muted("Worker profiles"))
      .child(wrap().gap(5).children((policy.worker_profile_ids || []).length
        ? policy.worker_profile_ids.map(id => chip(id, { glyph: "agents", color: t.foreground }))
        : [muted("None")])))
    .child(column(4).child(muted("Write scopes"))
      .child(wrap().gap(5).children(scopes.length
        ? scopes.map(s => chip(s, { glyph: "branch", color: t.foreground }))
        : [chip("Read-only", { glyph: "role-reviewer" })])))
    .when(Boolean(policy.verifier_ref), el => el.child(column(4).child(muted("Verifier")).child(chip(policy.verifier_ref, { glyph: "role-verifier", color: t.foreground }))))
    .child(column(4).child(muted("Worktree retention")).child(chip(policy.worktree_retention_policy || "retain_on_issue", { glyph: "branch", color: t.foreground })))
    .when(Boolean(run?.base_oid), el => el.child(column(4).child(muted("Base OID")).child(chip(String(run.base_oid).slice(0, 12), { glyph: "git-commit", color: t.foreground }))))
    .child(column(5).child(muted("Budgets & limits"))
      .child(wrap().gap(5)
        .when(limits.max_tasks != null, el => el.child(chip("tasks " + limits.max_tasks)))
        .when(limits.max_attempts != null, el => el.child(chip("attempts " + limits.max_attempts)))
        .when(limits.max_supervisor_turns != null, el => el.child(chip("turns " + limits.max_supervisor_turns)))
        .when(limits.worker_capacity != null, el => el.child(chip("capacity " + limits.worker_capacity)))
        .when(limits.max_provider_requests != null, el => el.child(chip("requests " + limits.max_provider_requests)))
        .when(limits.max_reworks_per_task != null, el => el.child(chip("reworks " + limits.max_reworks_per_task)))
        .when(limits.max_runtime_retries != null, el => el.child(chip("retries " + limits.max_runtime_retries)))));
  return box;
}

const RUN_ROUTES = new Set(["objectives", "agents", "tasks", "inbox", "delivery"]);

function compactHeader(host, _s, connection, attention, width) {
  const t = theme();
  const isRun = RUN_ROUTES.has(host.route);
  const nav = [
    ["objectives", "Run", isRun, attention],
    ["activity", "Activity", host.route === "activity", 0],
    ["settings", "Settings", host.route === "settings", 0],
  ];
  const tabs = row(4).flex_none();
  for (const [id, label, active, badge] of nav) {
    tabs.child(pressable("nav-" + id, badge ? `${label}, ${badge} waiting` : label, () => host.navigate(id))
      .flex().items_center().gap(6).h(30).px(11).rounded(8).flex_none()
      .when(active, el => el.bg(t.selected))
      .text_color(active ? t.foreground : t.muted)
      .hover(el => el.bg(t.hover).text_color(t.foreground))
      .focus(el => el.border_1().border_color(t.accent))
      .child(text(label, 12).font_medium())
      .when(badge > 0, el => el.child(div().size(6).rounded_full().bg(t.blocked))));
  }
  const identity = row(8).flex_none()
    .child(icon("brand", t.accent, 15))
    .child(text("CAOR", 13).font_semibold())
    .child(div().size(6).rounded_full().bg(connection.color).tooltip(connection.label))
    .when(!connection.fresh, el => el.child(text(connection.label, 11).text_color(t.blocked)));
  const close = pressable("close-portal", "Back to terminal", () => host.closePortal())
    .flex().flex_none().items_center().gap(6).h(28).px(9).rounded(8)
    .text_color(t.muted).hover(el => el.bg(t.hover).text_color(t.foreground))
    .focus(el => el.border_1().border_color(t.accent))
    .when(width >= 480, el => el.child(text("Terminal", 12)))
    .child(text("Esc", 10).px(4).py(1).rounded(4).bg(t.surface).text_color(t.muted));
  return row(12).flex_none().w_full().h(46).px(16).justify_between()
    .bg(t.canvas).border_b_1().border_color(t.border)
    .child(identity)
    .child(tabs)
    .child(close);
}

function decisionBanner(host, s, attention) {
  const t = theme();
  const proposal = s.completion_proposal;
  if (proposal?.disposition === "pending") {
    return row(10).w_full().justify_between().flex_wrap().px(14).py(10).rounded(10)
      .bg(t.surface).border_1().border_color(t.input)
      .child(row(8).flex_1().min_w(200)
        .child(icon("check", t.accent, 15))
        .child(text("Ready for delivery · " + (proposal.summary || "Proposal #" + proposal.proposal_id), 13).font_medium()))
      .child(control("banner-review-proposal", "Review & deliver", () => {
        host.navigate("inbox");
        host.open({ proposalId: proposal.proposal_id });
      }, { compact: true, primary: true }));
  }
  if (attention > 0) {
    return row(10).w_full().justify_between().flex_wrap().px(14).py(10).rounded(10)
      .bg(t.surface).border_1().border_color(t.input)
      .child(row(8).flex_1().min_w(200)
        .child(icon("alert", t.blocked, 15))
        .child(text(attention + (attention === 1 ? " decision waiting for your review" : " decisions waiting for your review"), 13).font_medium()))
      .child(control("banner-open-inbox", "Review", () => host.navigate("inbox"), { compact: true, primary: true }));
  }
  return null;
}

function taskRowOrder(task) {
  const st = String(task.state || "").toLowerCase();
  if (st === "active" || st === "running" || st === "cancelling") return 0;
  if (st === "reported" || st === "review") return 1;
  if (st === "failed" || st === "blocked") return 2;
  if (st === "queued") return 3;
  return 4;
}

function flatTaskRow(host, task) {
  const t = theme();
  const roleInfo = formatWorkerRole(task?.details?.worker_role);
  const label = roleInfo?.name || task.role || "worker";
  const st = String(task.state || "queued").toLowerCase();
  const dot = stateColor(st, t);
  const titleText = taskTitle(task);
  const idLabel = task.task_id != null ? "T" + task.task_id : "";
  const open = () => host.inspectTaskInPlace
    ? host.inspectTaskInPlace({ task_id: task.task_id, revision: task.revision, attempt_id: task.attempt_id })
    : host.open({ taskId: task.task_id, revision: task.revision, attemptId: task.attempt_id });
  return pressable("flat-task-" + (task.task_id ?? titleText), titleText + ", " + labelState(st), open)
    .flex().items_center().justify_between().w_full().gap(10).px(10).py(9)
    .border_b_1().border_color(t.border)
    .hover(el => el.bg(t.hover)).focus(el => el.bg(t.selected))
    .child(row(9).flex_1().min_w(0)
      .child(icon(roleIcon(label), dot, 14))
      .when(Boolean(idLabel), el => el.child(text(idLabel, 11).text_color(t.muted).flex_none()))
      .child(text(titleText, 13).text_color(st === "accepted" || st === "done" ? t.muted : t.foreground).truncate()))
    .child(row(10).flex_none()
      .child(text(label, 11).text_color(t.muted))
      .child(row(5).w(76).justify_end()
        .child(div().size(6).rounded_full().bg(dot))
        .child(text(labelState(st), 11).text_color(t.muted))));
}

function objectives(host, s, model, compact) {
  const t = theme();
  if (!s.objective) {
    const auto = s.automation;
    const autoCapable = supportsAutomation(s, "automation.run");
    const useAuto = autoCapable && host.composerMode !== "manual";
    const wrapCenter = col => column(16).w_full().max_w(680).mx_auto().py(compact ? 12 : 28).child(col);
    if (useAuto) {
      const form = column(12).w_full()
        .child(text("What should the agents work on?", 20).font_semibold());
      if (host.runPending()) return wrapCenter(form.child(muted("Starting workflow…")));
      const rev = auto?.policy_revision;
      const canRun = canSubmitAutomationRun(s, rev);
      const goalInput = host.runGoalField();
      if (!goalInput) return wrapCenter(form);
      const scopes = (auto?.policy?.write_scopes || []).map(p => p === "." ? "Root" : p);
      const modeLabel = scopes.length ? "Worktree" : "Read-only";
      form.child(Textarea.new(goalInput).id("automation-goal")
        .accessibility_label("Goal").w_full().px(14).py(12).rounded(10).border_1().border_color(t.input)
        .focus(el => el.border_color(t.accent)).bg(t.surface).text_size(14));
      if (auto?.blocker) {
        form.child(row(6).child(icon("alert", t.blocked, 14)).child(text(auto.blocker.message || auto.blocker.code, 12).text_color(t.blocked)));
      }
      if (host.runError) form.child(row(6).child(icon("alert", t.blocked, 14)).child(text(host.runError, 12).text_color(t.blocked)));
      const draftGoal = goalInput.value();
      const defaultPolicy = auto?.default_policy;
      form.child(row(8).w_full().justify_between().flex_wrap()
        .child(wrap().gap(6)
          .child(chip(modeLabel, { glyph: scopes.length ? "branch" : "role-reviewer" }))
          .when(Boolean(auto?.policy?.supervisor_profile_id), el =>
            el.child(chip(auto.policy.supervisor_profile_id, { glyph: "spark" })))
          .child(control("switch-manual-composer", "Manual", () => { host.composerMode = "manual"; }, { compact: true })))
        .child(row(6).flex_none()
          .when(!canRun && Boolean(defaultPolicy), el =>
            el.child(action(host, "apply-default-policy", "Use read-only defaults",
              () => host.sendOperator("automation.policy.set", { policy: defaultPolicy }), { primary: true, glyph: "check" })))
          .child(canRun
            ? action(host, "submit-automation-run", "Run", () => host.submitAutomationRun(rev, draftGoal), { primary: true, glyph: "arrow" })
            : control("open-automation-settings", "Configure policy", () => {
              host.settingsSection = "automation";
              host.navigate("settings");
            }, { primary: !defaultPolicy, compact: Boolean(defaultPolicy), glyph: "settings" }))));
      return wrapCenter(form);
    }

    const form = column(12).w_full()
      .child(text("New objective", 20).font_semibold());
    if (host.objectivePending()) return wrapCenter(form.child(muted("Creating objective…")));
    if (!host.composer) return wrapCenter(form);
    for (const [key, label, hint] of [
      ["goal", "Goal", "What should the team accomplish?"],
      ["criterion", "Acceptance criterion", "How will you verify it is done?"],
    ]) {
      form.child(column(5).child(text(label, 12).font_medium().text_color(t.muted))
        .child(Textarea.new(host.composer[key]).id("objective-" + key)
          .accessibility_label(hint).w_full().px(12).py(9).rounded(10).border_1().border_color(t.input)
          .focus(el => el.border_color(t.accent)).bg(t.surface).text_size(14)));
    }
    if (host.objectiveError) form.child(text(host.objectiveError, 12).text_color(t.blocked));
    const draft = { ...host.objectiveDraft };
    form.child(row(8).w_full().justify_between().flex_wrap()
      .child(wrap().gap(6)
        .child(control("objective-template-read_only", "Assess repo", () => host.loadObjectiveTemplate("read_only"), { compact: true }))
        .child(control("objective-template-worktree", "Code changes", () => host.loadObjectiveTemplate("worktree"), { compact: true }))
        .when(autoCapable, el => el.child(control("switch-auto-composer", "Auto Run", () => { host.composerMode = "auto"; }, { compact: true }))))
      .child(action(host, "submit-objective", "Create objective", () => {
        if (draft.goal === host.objectiveDraft.goal && draft.criterion === host.objectiveDraft.criterion)
          return host.submitObjective();
        host.objectiveError = "The draft changed. Review it and submit again.";
      }, { primary: true, glyph: "arrow" })));
    return wrapCenter(form);
  }

  const o = s.objective;
  const scheduler = o.state === "completed" ? null : s.scheduler;
  const completed = o.state === "completed";
  const attention = pendingCount(s);
  const banner = decisionBanner(host, s, attention);
  const sorted = [...(model.tasks || [])].sort((a, b) => taskRowOrder(a) - taskRowOrder(b));
  const activeCount = model.states?.active || 0;
  const acceptedCount = model.states?.accepted || 0;
  const totalCount = sorted.length;
  const scopes = (s.automation?.policy?.write_scopes || []).map(p => p === "." ? "Root" : p);
  const modeSummary = scopes.length ? "Worktree" : "Read-only";

  const showAll = Boolean(host.showAllTasks);
  const activeRows = sorted.filter(task => taskRowOrder(task) !== 3);
  const queuedRows = sorted.filter(task => taskRowOrder(task) === 3);
  const visibleQueued = showAll ? queuedRows : queuedRows.slice(0, 4);
  const hiddenQueued = queuedRows.length - visibleQueued.length;
  const visible = [...activeRows, ...visibleQueued].sort((a, b) => taskRowOrder(a) - taskRowOrder(b));

  const titleBar = row(12).w_full().justify_between().flex_wrap()
    .child(column(3).flex_1().min_w(220)
      .child(text(o.goal, 18).font_semibold())
      .child(muted(`${acceptedCount} / ${totalCount || 0} done` + (activeCount ? ` · ${activeCount} running` : "") + ` · ${modeSummary}` + (completed ? " · Completed" : scheduler?.paused ? " · Paused" : ""))))
    .child(row(6).flex_none()
      .when(Boolean(scheduler), el => el.child(action(host, "run-toggle-pause", scheduler.paused ? "Resume" : "Pause", () => host.toggleDispatch(scheduler.paused), { compact: true })))
      .child(control("run-new-task", "New task", () => { host.navigate("tasks"); host.openTaskComposer(); }, { compact: true, glyph: "plus" }))
      .child(control("run-toggle-advanced", host.showAdvanced ? "Hide details" : "Graph & races",
        () => { host.showAdvanced = !host.showAdvanced; }, { compact: true, selected: Boolean(host.showAdvanced) })));

  const list = column(0).w_full().rounded(10).border_1().border_color(t.border).bg(t.surface).overflow_hidden();
  if (!visible.length) {
    list.child(column(6).p(18).child(text("Waiting for plan", 13).font_medium())
      .child(muted("The Supervisor will break this goal into tasks shortly.")));
  } else {
    for (const task of visible) list.child(flatTaskRow(host, task));
    if (hiddenQueued > 0) {
      list.child(pressable("run-show-more-queued", `Show ${hiddenQueued} more queued tasks`, () => { host.showAllTasks = true; })
        .w_full().px(12).py(8).text_color(t.muted).hover(el => el.bg(t.hover).text_color(t.foreground))
        .child(text(`Show ${hiddenQueued} more queued`, 12)));
    } else if (showAll && queuedRows.length > 4) {
      list.child(pressable("run-show-less-queued", "Collapse queued tasks", () => { host.showAllTasks = false; })
        .w_full().px(12).py(8).text_color(t.muted).hover(el => el.bg(t.hover).text_color(t.foreground))
        .child(text("Collapse queued tasks", 12)));
    }
  }

  const out = column(14).w_full().max_w(900).mx_auto().pb(12)
    .when(Boolean(banner), el => el.child(banner))
    .child(titleBar)
    .child(list);

  if (host.showAdvanced) {
    const showRacePanel = Boolean(model.races?.length || host.raceDraft || s.automation?.run_id);
    out.child(sectionRule())
      .when(showRacePanel, el => el.child(racePanel(host, model, s)))
      .child(workflowFlowCanvas(host, s, model, compact ? 700 : host.portalWidth || 900))
      .child(activeFleetStrip(host, model));
  }
  return out;
}

function racePanel(host, model, s) {
  const t = theme();
  const races = model.races || [];
  const cards = wrap().gap(10).items_stretch();
  const box = sheet(10).p(14)
    .child(row(8).justify_between().flex_wrap()
      .child(row(7)
        .child(icon("role-judge", t.accent, 16))
        .child(text("Best-of-N races", 14).font_semibold())
        .child(chip(races.length + (races.length === 1 ? " race" : " races"))))
      .child(row(8)
        .child(muted("TypeSafe decision gates"))
        .when(Boolean(s?.automation?.run_id && !host.raceDraft), el =>
          el.child(control("race-new", "New race", () => host.openRaceComposer(), { compact: true, glyph: "plus" })))));
  if (host.raceError) {
    box.child(text(host.raceError, 12).text_color(t.blocked));
  }
  if (host.raceDraft) {
    const d = host.raceDraft;
    const input = (id, label, stateObj) => column(3).flex_1().min_w(160)
      .child(muted(label))
      .child(Textarea.new(stateObj).id(id).accessibility_label(label)
        .w_full().px(9).py(5).rounded(8).border_1().border_color(t.input).bg(t.canvas).text_size(12));
    const composer = well(8).p(12)
      .child(text("Create Best-of-N race", 13).font_semibold())
      .child(row(8).flex_wrap()
        .child(input("race-name", "Race name", d.name))
        .child(input("race-scope", "Worktree scope paths", d.scopePaths)))
      .child(row(8).flex_wrap()
        .child(input("race-label-a", "Candidate A label", d.labelA))
        .child(input("race-profile-a", "Candidate A profile", d.profileA))
        .child(input("race-criterion-a", "Candidate A criterion", d.criterionA)))
      .child(input("race-brief-a", "Candidate A brief", d.briefA))
      .child(row(8).flex_wrap()
        .child(input("race-label-b", "Candidate B label", d.labelB))
        .child(input("race-profile-b", "Candidate B profile", d.profileB))
        .child(input("race-criterion-b", "Candidate B criterion", d.criterionB)))
      .child(input("race-brief-b", "Candidate B brief", d.briefB))
      .child(wrap().gap(6)
        .child(action(host, "race-submit", "Create race", () =>
          host.submitRaceCreate({
            name: d.name.value(),
            paths: d.scopePaths.value(),
            candidates: [
              { label: d.labelA.value(), brief: d.briefA.value(), criterion: d.criterionA.value(), worker_profile_id: d.profileA.value() },
              { label: d.labelB.value(), brief: d.briefB.value(), criterion: d.criterionB.value(), worker_profile_id: d.profileB.value() },
            ],
          }).then(ok => { if (ok) host.closeRaceComposer(); }), { primary: true, glyph: "check" }))
        .child(control("race-cancel", "Cancel", () => host.closeRaceComposer(), { compact: true })));
    box.child(composer);
  }
  for (const race of races) {
    const decision = race.decision || null;
    const winnerId = decision?.status === "winner_selected" ? decision.winning_task_id : null;
    const needsSupervisor = race.state === "needs_supervisor";
    const scopeLabel = formatScope(race.scope);
    const card = well(8).p(12).flex_1().min_w(420)
      .child(row(8).justify_between().flex_wrap()
        .child(row(7)
          .child(text(race.name || "Race #" + race.group_id, 13).font_semibold())
          .when(Boolean(scopeLabel), el => el.child(chip(scopeLabel, { glyph: "branch" }))))
        .child(state(race.state || "open")));
    const membersRow = wrap().gap(8);
    for (const member of race.members || []) {
      const isWinner = winnerId != null && member.task_id === winnerId;
      const isLoser = winnerId != null && member.task_id !== winnerId;
      const task = model.tasks.find(item => item.task_id === member.task_id);
      const memberCard = column(5).min_w(180).p(9).rounded(10).bg(t.surface)
        .border_1().border_color(isWinner ? (t.done || t.accent) : t.border)
        .child(row(6).justify_between()
          .child(row(6)
            .child(text(member.label, 12).font_semibold())
            .child(chip("T" + member.task_id)))
          .when(isWinner, el => el.child(chip("Winner", { glyph: "check", color: t.done || t.accent })))
          .when(isLoser, el => el.child(chip("Superseded"))))
        .child(wrap().gap(5)
          .child(state(member.task_state || "ready"))
          .when(Boolean(member.verified), el => el.child(chip("Verified", { glyph: "check", color: t.done || t.accent })))
          .when(Boolean(member.candidate_oid), el => el.child(chip(String(member.candidate_oid).slice(0, 8), { glyph: "git-commit" }))))
        .child(wrap().gap(5)
          .when(Boolean(task), el => el.child(control("race-task-" + race.group_id + "-" + member.task_id,
            "Inspect task", () => host.inspectTaskInPlace ? host.inspectTaskInPlace(task) : host.showTask(task), { compact: true })))
          .when(Boolean(needsSupervisor && member.verified), el => el.child(action(
            host,
            "race-select-" + race.group_id + "-" + member.task_id,
            "Select winner",
            () => host.resolveRace({ group_id: race.group_id, winning_task_id: member.task_id }),
            { primary: true, compact: true, glyph: "check" }
          ))));
      membersRow.child(memberCard);
    }
    card.child(membersRow);
    if (decision) {
      const needsAttention = decision.status !== "winner_selected";
      const pct = value => typeof value === "number" && Number.isFinite(value) ? Math.round(value * 100) + "%" : "—";
      card.child(sectionRule())
        .child(wrap().gap(6).items_center()
          .child(state(decision.status))
          .when(Boolean(decision.verdict), el => el.child(chip("Verdict: " + labelState(decision.verdict))))
          .child(chip("Confidence " + pct(decision.confidence)))
          .child(chip("Evidence " + pct(decision.evidence_sufficient_prob)))
          .when(Boolean(decision.provider && decision.provider !== "none"), el =>
            el.child(chip(decision.provider + (decision.model ? " · " + decision.model : ""))))
          .when(needsSupervisor, el => el.child(action(
            host,
            "race-retry-" + race.group_id,
            "Retry judge",
            () => host.resolveRace({ group_id: race.group_id, retry_judge: true }),
            { compact: true, glyph: "refresh" }
          ))))
        .when(Boolean(decision.recommendation), el =>
          el.child(text(decision.recommendation, 12).text_color(needsAttention ? t.blocked : t.muted)));
    }
    cards.child(card);
  }
  box.child(cards);
  return box;
}

function workerRolesSettings(host, s) {
  const t = theme();
  const roles = s.automation?.worker_roles || [];
  const box = column(12);
  if (host.roleDraft) {
    const d = host.roleDraft;
    box.child(text(!d.isNew ? "Edit role: " + d.id : "New worker role preset", 15).font_semibold())
      .child(muted("Preset instructions guide how the role works. Supervisor always writes each task's specific brief and acceptance criterion."));
    if (d.isNew) {
      box.child(column(4).child(muted("Preset ID")).child(Textarea.new(d.idInput).id("role-id")
        .accessibility_label("Preset ID").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.canvas)));
    }
    for (const [key, label] of [["name", "Display name"], ["description", "Description for Supervisor"], ["instructions", "Role prompt (instructions)"]]) {
      box.child(column(4).child(muted(label)).child(Textarea.new(d[key]).id("role-" + key)
        .accessibility_label(label).w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.canvas)));
    }
    box.child(wrap().child(muted("Scope:"))
      .child(control("role-scope-ro", "Read-only", () => { d.scopeKind = "read_only"; }, { compact: true, selected: d.scopeKind === "read_only" }))
      .child(control("role-scope-rov", "Read-only + validation", () => { d.scopeKind = "read_only_validation"; }, { compact: true, selected: d.scopeKind === "read_only_validation" }))
      .child(control("role-scope-wt", "Worktree", () => { d.scopeKind = "worktree"; }, { compact: true, selected: d.scopeKind === "worktree" })));
    if (d.scopeKind === "worktree") {
      box.child(column(4).child(muted("Allowed paths (comma-separated)"))
        .child(Textarea.new(d.scopePaths).id("role-scope-paths").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.canvas)));
    }
    box.child(wrap().child(control("role-toggle-enabled", d.enabled ? "Enabled" : "Disabled",
      () => { d.enabled = !d.enabled; }, { compact: true, selected: d.enabled })));
    if (host.roleError) box.child(text(host.roleError, 12).text_color(t.blocked));
    return box.child(wrap()
      .child(action(host, "save-worker-role", "Save preset", () => {
        const id = d.isNew ? d.idInput.value().trim() : d.id;
        if (!id) {
          host.roleError = "Enter a preset ID.";
          return;
        }
        const paths = d.scopePaths.value().split(",").map(p => p.trim()).filter(Boolean);
        return host.saveWorkerRole({
          id, expected_revision: d.isNew ? 0 : d.expected_revision,
          name: d.name.value().trim(), description: d.description.value().trim(),
          instructions: d.instructions.value().trim(),
          scope: d.scopeKind === "worktree" ? { kind: "worktree", paths } : { kind: d.scopeKind },
          worker_profile_ids: d.worker_profile_ids, enabled: d.enabled,
          ...(d.output_contract ? { output_contract: d.output_contract } : {}),
          ...(Array.isArray(d.capabilities) ? { capabilities: d.capabilities } : {}),
        }).then(ok => {
          if (ok) host.closeRoleEditor();
        }, err => {
          host.roleError = err?.message || String(err) || "Failed to save worker role.";
        });
      }, { primary: true }))
      .child(control("cancel-worker-role", "Cancel", () => host.closeRoleEditor())));
  }
  box.child(row().justify_between().flex_wrap()
    .child(muted("Role presets define how a role works. Every task still receives a separate task brief and acceptance criterion from Supervisor."))
    .child(control("new-worker-role", "New preset", () => host.openRoleEditor(null), { compact: true })));
  if (host.roleError) box.child(text(host.roleError, 12).text_color(t.blocked));
  const activeFilter = host.roleFilter || "all";
  const filteredRoles = roles.filter(r => activeFilter === "all" || (r.scope?.kind || "read_only") === activeFilter);
  const filters = wrap().gap(6).children([
    ["all", "All (" + roles.length + ")"],
    ["read_only", "Read-only"],
    ["read_only_validation", "Validation"],
    ["worktree", "Writable"],
  ].map(([key, label]) => control("role-filter-" + key, label, () => { host.roleFilter = key; },
    { compact: true, selected: activeFilter === key })));
  box.child(filters);
  const grid = split().gap(10);
  for (const role of filteredRoles) {
    const scopeKind = role.scope?.kind || "read_only";
    const card = column(8).flex_1().min_w(280).p(12).bg(t.canvas)
      .rounded(12).border_1().border_color(role.enabled ? t.border : t.chrome)
      .child(row(8).justify_between()
        .child(row(9).child(iconBox(roleIcon(role.id), role.enabled ? t.accent : t.muted, 32, 16))
          .child(column(1)
            .child(text(role.name, 13).font_semibold())
            .child(muted(role.id + " · r" + role.revision))))
        .child(state(role.enabled ? "ready" : "disabled")))
      .when(Boolean(role.description), el => el.child(muted(role.description)))
      .child(wrap().gap(5)
        .child(chip(formatScope(role.scope) || "Read-only", {
          glyph: scopeKind === "read_only_validation" ? "role-verifier" : scopeKind === "worktree" ? "branch" : "role-reviewer",
        }))
        .when(Boolean(role.output_contract), el => el.child(chip("Contract · " + role.output_contract, { glyph: "layers" })))
        .children((role.capabilities || []).map(cap => chip(cap, { glyph: cap === "judgment_typesafe" ? "role-judge" : "role-verifier", color: t.accent }))))
      .child(row(6).justify_between().pt(2)
        .child(control("edit-role-" + role.id, "Edit", () => host.openRoleEditor(role), { compact: true }))
        .child(action(host, "toggle-role-" + role.id, role.enabled ? "Disable" : "Enable",
          () => host.saveWorkerRole({
            id: role.id, expected_revision: role.revision, name: role.name,
            description: role.description, instructions: role.instructions,
            scope: role.scope, worker_profile_ids: role.worker_profile_ids || [],
            enabled: !role.enabled,
            ...(role.output_contract ? { output_contract: role.output_contract } : {}),
            ...(Array.isArray(role.capabilities) ? { capabilities: role.capabilities } : {}),
          }), { compact: true })));
    grid.child(card);
  }
  box.child(grid);
  if (!roles.length) box.child(muted("No worker role presets published."));
  return box;
}

function automationPolicySettings(host, s) {
  const t = theme();
  const auto = s.automation || {};
  const box = column(12);
  if (host.policyDraft) {
    const d = host.policyDraft;
    for (const [key, label] of [
      ["repo_path", "Canonical repository path"],
      ["supervisor_profile_id", "Supervisor profile ID"],
      ["worker_profile_ids", "Worker profile IDs (comma-separated)"],
      ["write_scopes", "Write scopes (comma-separated, empty for read-only)"],
      ["provision_root", "Provision root (required when write scopes set)"],
      ["verifier_ref", "Verifier ref (optional, e.g. automatic_verification)"],
      ["worktree_retention_policy", "Worktree retention (retain | retain_on_issue | cleanup_after_delivery)"],
    ]) {
      box.child(column(4).child(muted(label)).child(Textarea.new(d[key]).id("policy-" + key)
        .w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.canvas)));
    }
    const limitFields = [
      ["max_tasks", "Max tasks"],
      ["max_attempts", "Max attempts"],
      ["max_supervisor_turns", "Supervisor turns"],
      ["worker_capacity", "Worker capacity"],
      ["max_provider_requests", "Provider requests"],
      ["max_reworks_per_task", "Reworks/task (0-5)"],
      ["max_runtime_retries", "Retries/task (0-5)"],
    ];
    box.child(wrap().gap(8).children(limitFields.map(([key, label]) =>
      column(4).w(140).child(muted(label)).child(Textarea.new(d[key]).id("policy-" + key)
        .accessibility_label(label).w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.canvas)))));
    if (host.policyError) box.child(text(host.policyError, 12).text_color(t.blocked));
    return box.child(wrap()
      .child(action(host, "save-policy", "Save policy", () => {
        const workers = d.worker_profile_ids.value().split(",").map(v => v.trim()).filter(Boolean);
        const scopes = d.write_scopes.value().split(",").map(v => v.trim()).filter(Boolean);
        const provisionRoot = d.provision_root.value().trim();
        const verifier = d.verifier_ref.value().trim();
        return host.saveAutomationPolicy({
          repo_path: d.repo_path.value().trim(),
          supervisor_profile_id: d.supervisor_profile_id.value().trim(),
          worker_profile_ids: workers,
          write_scopes: scopes,
          provision_root: provisionRoot || null,
          verifier_ref: verifier || null,
          worktree_retention_policy: d.worktree_retention_policy.value().trim() || "retain_on_issue",
          limits: {
            max_tasks: d.max_tasks.value().trim(),
            max_attempts: d.max_attempts.value().trim(),
            max_supervisor_turns: d.max_supervisor_turns.value().trim(),
            worker_capacity: d.worker_capacity.value().trim(),
            max_provider_requests: d.max_provider_requests.value().trim(),
            max_reworks_per_task: d.max_reworks_per_task.value().trim(),
            max_runtime_retries: d.max_runtime_retries.value().trim(),
          },
        }).then(ok => {
          if (ok) host.closePolicyEditor();
        }, err => {
          host.policyError = err?.message || String(err) || "Failed to save automation policy.";
        });
      }, { primary: true }))
      .child(control("cancel-policy", "Cancel", () => host.closePolicyEditor())));
  }
  box.child(policyPreview(auto.policy, auto.policy_revision, auto).w_full())
    .when(Boolean(auto.blocker), el => el.child(text(auto.blocker.code + " · " + auto.blocker.message, 12).text_color(t.blocked)))
    .child(row().child(control("edit-policy", auto.policy ? "Edit policy" : "Create policy",
      () => host.openPolicyEditor(auto.policy))));
  return box;
}

const DEFAULT_JUDGE_PRESETS = [
  { id: "typesafe_cloud", label: "TypeSafe Cloud (System One)", endpoint_url: "https://api.typesafe.ai/v1/systemone", model: "jev-latest" },
  { id: "cloudflare_systemone", label: "Workers AI / SystemOne-compat", endpoint_url: "", model: "typesafe/jev-1.13" },
  { id: "local_compat", label: "Local SystemOne-compat", endpoint_url: "http://127.0.0.1:8080/v1/systemone", model: "jev-latest" },
  { id: "custom", label: "Custom endpoint", endpoint_url: "", model: "" },
];

function typesafeJudgeSettings(host, s) {
  const t = theme();
  const status = s.typesafe_judgment || {};
  const presets = Array.isArray(status.presets) && status.presets.length ? status.presets : DEFAULT_JUDGE_PRESETS;
  const activePreset = presets.find(p => p.id === (host.typesafeDraft?.provider_preset || status.provider_preset)) || presets[0];
  const configured = Boolean(status.configured);
  const classifyStalled = Boolean(host.typesafeDraft ? host.typesafeDraft.classify_stalled_attempts : status.classify_stalled_attempts);
  const card = column(10).p(14).bg(t.canvas).rounded(12).border_1().border_color(configured ? t.input : t.border)
    .child(row(10).justify_between()
      .child(row(9).child(iconBox("role-judge", configured ? t.accent : t.muted, 34, 18))
        .child(column(2)
          .child(text("Judge · TypeSafe Decision Provider", 14).font_semibold())
          .child(muted("TypeSafe-style endpoints only (no chat LLM fallback). Key stays host-side in secrets/typesafe.key."))))
      .child(state(configured ? "connected" : "unconfigured")));

  if (host.typesafeDraft) {
    const d = host.typesafeDraft;
    card.child(sectionRule())
      .child(column(6).child(muted("Provider preset"))
        .child(wrap().gap(6).children(presets.map(preset =>
          control("judge-preset-" + preset.id, preset.label,
            () => host.selectTypeSafePreset(preset),
            { compact: true, primary: d.provider_preset === preset.id }))))
        .when(Boolean(activePreset?.note), el => el.child(muted(activePreset.note))))
      .child(column(4).child(muted("API Key (leave empty to keep existing key)"))
        .child(Textarea.new(d.api_key).id("typesafe-api-key")
          .accessibility_label("TypeSafe API Key").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.surface)))
      .child(split().gap(10)
        .child(column(4).flex_1().min_w(200).child(muted("Endpoint URL"))
          .child(Textarea.new(d.endpoint_url).id("typesafe-endpoint").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.surface)))
        .child(column(4).w(150).child(muted("Model"))
          .child(Textarea.new(d.model).id("typesafe-model").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.surface)))
        .child(column(4).w(130).child(muted("Abstain threshold"))
          .child(Textarea.new(d.abstain_confidence_threshold).id("typesafe-threshold").w_full().px(10).rounded(10).border_1().border_color(t.input).bg(t.surface))))
      .child(row(8).justify_between()
        .child(column(2).flex_1()
          .child(text("Classify stalled attempts (liveness reaper)", 12).font_semibold())
          .child(muted("Only called when an attempt exceeds no_progress_timeout. Requires confidence ≥ 0.90; otherwise falls back to heuristic.")))
        .child(control("toggle-judge-liveness", d.classify_stalled_attempts ? "Enabled" : "Disabled",
          () => { d.classify_stalled_attempts = !d.classify_stalled_attempts; },
          { compact: true, primary: Boolean(d.classify_stalled_attempts) })));
    if (host.typesafeError) card.child(text(host.typesafeError, 12).text_color(t.blocked));
    return card.child(wrap().gap(8)
      .child(action(host, "save-typesafe", "Save & activate", () => host.saveTypeSafeConfig({
        provider_preset: d.provider_preset,
        classify_stalled_attempts: Boolean(d.classify_stalled_attempts),
        api_key: d.api_key.value(),
        endpoint_url: d.endpoint_url.value(),
        model: d.model.value(),
        abstain_confidence_threshold: d.abstain_confidence_threshold.value(),
      }).then(ok => {
        if (ok) host.closeTypeSafeEditor();
      }), { primary: true, glyph: "key" }))
      .when(configured, el => el.child(action(host, "clear-typesafe-key", "Clear key", () =>
        host.saveTypeSafeConfig({ clear_key: true }).then(ok => {
          if (ok) host.closeTypeSafeEditor();
        }), { compact: true })))
      .child(control("cancel-typesafe", "Cancel", () => host.closeTypeSafeEditor(), { compact: true })));
  }

  card.child(sectionRule())
    .child(wrap().gap(8)
      .child(chip(activePreset?.label || status.provider_preset || "TypeSafe Cloud", { glyph: "role-judge" }))
      .child(chip("Model · " + (status.model || "jev-latest"), { glyph: "spark" }))
      .child(chip("Abstain < " + (status.abstain_confidence_threshold ?? 0.6), { glyph: "shield" }))
      .child(chip(classifyStalled ? "Triggers: Judge · Race ≥2 · Stalled" : "Triggers: Judge · Race ≥2", { glyph: "activity" }))
      .when(Boolean(status.key_preview), el => el.child(chip("Key " + status.key_preview, { glyph: "key", color: t.foreground })))
      .when(!configured, el => el.child(muted("No API key saved yet"))))
    .child(row(8).child(control("edit-typesafe", configured ? "Configure provider & key" : "Select provider & enter key",
      () => host.openTypeSafeEditor(status), { glyph: "key", primary: !configured, compact: configured })));
  return card;
}

function settings(host, s, _model, compact) {
  const t = theme();
  const autoCapable = supportsAutomation(s, "automation.policy.set");
  const essentials = [["providers", "Providers & Judge"]];
  const advanced = [
    ["profiles", "Objective profiles"],
    ...(autoCapable ? [["roles", "Worker roles"], ["automation", "Automation policy"]] : []),
    ["engine", "Engine & dispatch"],
  ];
  const sections = [...essentials, ...advanced];
  const section = sections.some(([key]) => key === host.settingsSection) ? host.settingsSection : "providers";
  const showAdvanced = Boolean(host.settingsShowAdvanced || advanced.some(([key]) => key === section));
  const list = well(4).w(212).max_w_full().flex_none()
    .children(essentials.map(([key, label]) => selectable("settings-" + key, label, null, null,
      () => { host.settingsSection = key; }, section === key)))
    .child(sectionRule().my(4))
    .child(pressable("settings-toggle-advanced", showAdvanced ? "Hide advanced settings" : "Show advanced settings",
      () => { host.settingsShowAdvanced = !showAdvanced; })
      .flex().items_center().justify_between().w_full().px(10).py(6).rounded(8)
      .text_color(t.muted).hover(el => el.bg(t.hover).text_color(t.foreground))
      .child(text("Advanced", 11).font_medium())
      .child(text(showAdvanced ? "−" : "+", 13).text_color(t.muted)))
    .when(showAdvanced, el => el.children(advanced.map(([key, label]) => selectable("settings-" + key, label, null, null,
      () => { host.settingsSection = key; }, section === key))));
  const detail = sheet(14).flex_1().min_w(380)
    .child(sectionTitle(sections.find(([key]) => section === key)[1]))
    .child(sectionRule());
  if (section === "providers") detail.child(renderProviderSurface(s)).child(typesafeJudgeSettings(host, s));
  else if (section === "profiles") detail.child(renderProfilesSurface({ sendOperator: (op, body) => host.dispatchUi(() => host.sendOperator(op, body)) }, s));
  else if (section === "roles") detail.child(workerRolesSettings(host, s));
  else if (section === "automation") detail.child(automationPolicySettings(host, s));
  else {
    const scheduler = s.objective?.state === "completed" ? null : s.scheduler;
    if (scheduler) detail.child(column(8).child(sectionTitle("Worker capacity"))
      .child(text(scheduler.occupied_slots + " / " + scheduler.worker_capacity + " slots occupied", 20).font_semibold())
      .child(muted("Fan-out limit · " + scheduler.max_fan_out))
      .child(wrap().child(action(host, "capacity-dec", "Decrease capacity", () => host.adjustCapacity(-1)))
        .child(action(host, "capacity-inc", "Increase capacity", () => host.adjustCapacity(1)))
        .child(action(host, "scheduler-toggle", scheduler.paused ? "Resume dispatch" : "Pause dispatch",
          () => host.toggleDispatch(scheduler.paused)))).child(sectionRule()));
    detail.child(split().child(field("Runtime observation", labelState(s.runtime.state)).flex_1())
      .child(field("Operator transport", host.bridgeConfigured ? "IPC bridge" : "Spool").flex_1()));
    detail.child(field("Workspace repositories",
      (s.git_repos || []).map(repo => repo.canonical_root).join("\n") || "No registered repository."));
  }
  const choices = compact
    ? wrap().gap(6)
      .children(essentials.map(([key, label]) =>
        control("settings-compact-" + key, label, () => { host.settingsSection = key; }, { selected: section === key, compact: true })))
      .child(control("settings-compact-advanced", showAdvanced ? "Hide advanced" : "Advanced",
        () => { host.settingsShowAdvanced = !showAdvanced; }, { compact: true, selected: showAdvanced }))
      .when(showAdvanced, el => el.children(advanced.map(([key, label]) =>
        control("settings-compact-" + key, label, () => { host.settingsSection = key; }, { selected: section === key, compact: true }))))
    : list;
  return column(16).child(pageHeader("Settings")).child(compact ? column(12).child(choices).child(detail.min_w(0)) :
    split().child(choices).child(detail));
}

const renderers = { objectives, agents, tasks, inbox, activity, delivery, settings };

export function renderPage(host, width = 1100) {
  const t = theme();
  const s = host.snapshot;
  const connection = connectionState(host);
  const attention = connection.fresh ? pendingCount(s) : 0;
  const compact = width < 820;
  const model = connection.fresh ? projectWorkspace(s, host.selection?.key, host.page || s.review_queue) : { tasks: [], roles: [], decisions: [], total: 0 };
  const inspector = connection.fresh ? contextualInspector(host, s, model, width) : null;
  const hideMainForCompactInspector = Boolean(inspector && width < 1040);

  const body = column(14).w_full().p(width < 700 ? 12 : 16);
  if (!connection.fresh) {
    const stale = host.sawSnapshot;
    body.child(sheet(14).max_w(620).p(22)
      .child(row(11).child(div().size(38).flex_none().rounded(12).bg(t.raised)
        .flex().items_center().justify_center().child(icon("plug", t.blocked, 20)))
        .child(text(stale ? "Engine connection interrupted" : "Connect the CAOR engine", 21).font_semibold()))
      .child(text(stale ? "The last engine snapshot expired. CAOR is waiting for a current snapshot." :
        "Herdr is ready. CAOR needs an engine snapshot before you can create or manage objectives.", 14))
      .child(sectionRule())
      .child(column(5).child(kicker("CONNECTION DIRECTORY")).child(codeText(host.transportHome())))
      .child(row().child(control(
        "connection-refresh",
        host.checkingConnection ? "Checking..." : "Check connection",
        () => host.checkConnection(),
        { glyph: "plug", primary: true, disabled: Boolean(host.checkingConnection) }
      )))
      .when(Boolean(host.connectionFeedback), el =>
        el.child(text(host.connectionFeedback, 12).text_color(t.muted))));
  } else {
    const notice = banners(host, s);
    if (notice) body.child(notice);
    body.child(renderers[host.route](host, s, model, compact));
  }

  const scroller = div().id("caor-page-" + host.route).flex_1().min_w(0).h_full().overflow_y_scroll().child(body);
  const workspaceRow = row(0).flex_1().min_h(0).w_full().overflow_hidden()
    .when(!hideMainForCompactInspector, e => e.child(scroller))
    .when(Boolean(inspector), e => e.child(inspector));

  return column(0).size_full().min_h(0).p(6)
    .child(column(0).flex_1().min_h(0).rounded(12).border_1().border_color(t.input)
      .bg(t.canvas).text_color(t.foreground).overflow_hidden()
      .child(compactHeader(host, s, connection, attention, width))
      .child(workspaceRow));
}
