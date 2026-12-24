import { div } from "gpui-kit";
import { theme } from "herdr";
import {
  action, brandLogo, brandLogoBox, chip, codeText, column, control, empty, field,
  icon, iconBox, labelState, muted, pressable, provider, providerIcon, roleIcon,
  row, sectionRule, sectionTitle, state, stateColor, stateMark, taskTitle, text, wrap,
} from "./ui.js";
import { computeDependencyLayers, formatScope, formatWorkerRole, short } from "./model.js";
import { reportDetails, selectedTask } from "./review.js";

export function activeMode(route) {
  if (route === "objectives" || route === "tasks") return "control";
  if (route === "inbox" || route === "delivery") return "decisions";
  if (route === "agents") return "fleet";
  if (route === "activity") return "journal";
  return "settings";
}

function modeTarget(mode) {
  if (mode === "control") return "objectives";
  if (mode === "decisions") return "inbox";
  if (mode === "fleet") return "agents";
  if (mode === "journal") return "activity";
  return "settings";
}

export function commandHeader(host, s, connection, width, attention) {
  const t = theme();
  const compact = width < 820;
  const o = s?.objective;
  const scheduler = o && o.state !== "completed" ? s?.scheduler : null;
  const hasSelection = Boolean(host.selection && host.inspectorOpen);

  const left = row(8).min_w(0).flex_1()
    .when(!compact, el => el.child(pressable("toggle-rail",
      host.railCollapsed ? "Expand navigation rail" : "Collapse navigation rail",
      () => { host.railCollapsed = !host.railCollapsed; })
      .flex().items_center().justify_center().size(28).rounded(8)
      .border_1().border_color("#00000000").hover(e => e.bg(t.hover).border_color(t.border))
      .focus(e => e.border_color(t.accent)).tooltip(host.railCollapsed ? "Expand sidebar" : "Collapse sidebar")
      .child(icon("panel-left", host.railCollapsed ? t.accent : t.muted, 15))))
    .child(row(7).flex_none()
      .child(div().size(24).rounded(7).bg(t.selected).border_1().border_color(t.border)
        .flex().items_center().justify_center().child(icon("brand", t.accent, 14)))
      .child(text("CAOR", 13).font_semibold()))
    .when(Boolean(o?.goal) && width >= 680, el => el
      .child(div().w(1).h(14).bg(t.border).flex_none())
      .child(div().min_w(0).flex_1().truncate().text_size(12).text_color(t.muted).child(o.goal)));

  const right = row(6).flex_none()
    .when(Boolean(scheduler) && width >= 720, el => el
      .child(state(scheduler.paused ? "paused" : "running"))
      .child(action(host, "header-dispatch", scheduler.paused ? "Resume" : "Pause",
        () => host.toggleDispatch(scheduler.paused), { compact: true })))
    .when(connection.fresh && attention > 0 && activeMode(host.route) !== "decisions" && width >= 620, el =>
      el.child(control("header-decisions", attention + " waiting",
        () => host.navigate("inbox"), { compact: true, glyph: "inbox" })))
    .when(hasSelection, el => el.child(pressable("toggle-inspector", "Close inspector",
      () => host.closeInspector())
      .flex().items_center().justify_center().size(28).rounded(8)
      .border_1().border_color(t.border).bg(t.selected)
      .hover(e => e.bg(t.hover)).focus(e => e.border_color(t.accent)).tooltip("Close inspector")
      .child(icon("panel-right", t.accent, 15))))
    .child(pressable("close-portal", "Back to terminal", () => host.closePortal())
      .flex().items_center().gap(6).h(28).px(8).rounded(8).bg(t.surface)
      .border_1().border_color(t.border).tooltip("Back to terminal (Esc)")
      .hover(e => e.bg(t.hover)).focus(e => e.border_color(t.accent))
      .child(icon("terminal", t.accent, 13))
      .when(width >= 560, el => el.child(text("Terminal", 11).font_medium()))
      .child(text("Esc", 10).px(4).py(1).rounded(4).bg(t.chrome).text_color(t.muted)));

  return row(10).h(44).flex_none().px(10).bg(t.chrome)
    .border_b_1().border_color(t.border)
    .child(left).child(right);
}

export function navigationRail(host, s, model, attention, width) {
  const t = theme();
  const mode = activeMode(host.route);
  const collapsed = Boolean(host.railCollapsed) && width >= 820;
  const runCount = model.roles.reduce((sum, g) => sum + g.runs.length, 0);
  const taskCount = model.tasks.length;
  const items = [
    { id: "control", label: "Control", glyph: "tasks", count: taskCount },
    { id: "decisions", label: "Decisions", glyph: "inbox", count: attention, alert: attention > 0 },
    { id: "fleet", label: "Fleet", glyph: "agents", count: runCount },
    { id: "journal", label: "Journal", glyph: "activity", count: 0 },
  ];
  const makeItem = (item) => {
    const active = mode === item.id;
    const btn = pressable("rail-" + item.id, item.label + (item.count ? `, ${item.count}` : ""), () => {
      host.navigate(modeTarget(item.id));
    }).flex().items_center().h(34).gap(9).rounded(9).border_1()
      .border_color(active ? t.input : "#00000000")
      .bg(active ? t.selected : "#00000000")
      .text_color(active ? t.foreground : t.muted)
      .hover(e => e.bg(t.hover).text_color(t.foreground))
      .focus(e => e.border_color(t.accent))
      .tooltip(item.label)
      .px(collapsed ? 0 : 10)
      .when(collapsed, e => e.justify_center().w(36))
      .when(!collapsed, e => e.w_full())
      .child(icon(item.glyph, active ? t.accent : item.alert ? t.blocked : t.muted, 15));
    if (!collapsed) {
      btn.child(div().min_w(0).flex_1().truncate().text_size(12).font_medium().child(item.label));
      if (item.count > 0) {
        btn.child(div().flex_none().px(5).py(1).rounded_full()
          .bg(item.alert ? t.selected : t.surface)
          .border_1().border_color(item.alert ? t.blocked : t.border)
          .text_size(10).font_family("monospace")
          .text_color(item.alert ? t.blocked : t.muted)
          .child(String(item.count > 99 ? "99+" : item.count)));
      }
    }
    return btn;
  };

  if (width < 820) {
    return row(4).flex_none().px(8).py(6).bg(t.chrome).border_b_1().border_color(t.border).flex_wrap()
      .children([...items, { id: "settings", label: "Settings", glyph: "settings", count: 0 }].map(item => {
        const active = mode === item.id;
        return pressable("rail-compact-" + item.id, item.label, () => host.navigate(modeTarget(item.id)))
          .flex().items_center().gap(5).h(28).px(8).rounded(8).border_1()
          .border_color(active ? t.input : t.border)
          .bg(active ? t.selected : t.surface)
          .text_color(active ? t.foreground : t.muted)
          .child(icon(item.glyph, active ? t.accent : t.muted, 13))
          .child(text(item.label, 11).font_medium())
          .when(item.count > 0 && item.alert, el => el.child(div().size(5).rounded_full().bg(t.blocked)));
      }));
  }

  return column(4).w(collapsed ? 54 : 156).flex_none().h_full().p(8).bg(t.chrome)
    .border_r_1().border_color(t.border).justify_between()
    .child(column(3).w_full().when(collapsed, e => e.items_center()).children(items.map(makeItem)))
    .child(column(3).w_full().pt(6).border_t_1().border_color(t.border)
      .when(collapsed, e => e.items_center())
      .child(makeItem({ id: "settings", label: "Settings", glyph: "settings", count: 0 })));
}

export function statusFooter(host, s, connection, attention, width) {
  const t = theme();
  const auto = s?.automation;
  const turnsUsed = auto?.supervisor_turns_used ?? 0;
  const turnsMax = auto?.policy?.limits?.max_supervisor_turns ?? 0;
  const reqsUsed = auto?.provider_requests_used ?? 0;
  const reqsMax = auto?.policy?.limits?.max_provider_requests ?? 0;
  const scheduler = s?.scheduler;
  const writeScopes = (auto?.policy?.write_scopes || []).map(p => p === "." ? "Root (.)" : p);

  const left = row(10).min_w(0).flex_1()
    .child(row(5).flex_none().child(div().size(6).rounded_full().bg(connection.color))
      .child(text(connection.label, 11).text_color(t.muted)))
    .when(Boolean(auto?.run_policy_revision) && width >= 680, el => el
      .child(codeText("Policy r" + auto.run_policy_revision).text_size(11).text_color(t.muted)))
    .when(Boolean(auto?.base_oid) && width >= 880, el => el
      .child(row(4).flex_none().child(icon("git-commit", t.muted, 11))
        .child(codeText(short(auto.base_oid)).text_size(11).text_color(t.muted))))
    .when(width >= 1040 && Boolean(auto?.policy), el => el
      .child(text(writeScopes.length ? "Scope: " + writeScopes.join(", ") : "Read-only", 11).text_color(t.muted)));

  const mid = row(10).flex_none()
    .when(Boolean(turnsMax) && width >= 760, el => el.child(codeText("Turns " + turnsUsed + "/" + turnsMax).text_size(11).text_color(t.muted)))
    .when(Boolean(reqsMax) && width >= 860, el => el.child(codeText("Reqs " + reqsUsed + "/" + reqsMax).text_size(11).text_color(t.muted)))
    .when(Boolean(scheduler) && width >= 960, el => el.child(codeText("Slots " + scheduler.occupied_slots + "/" + scheduler.worker_capacity).text_size(11).text_color(t.muted)));

  const right = row(8).flex_none()
    .when(connection.fresh && attention > 0, el => el
      .child(pressable("footer-decisions", "Open pending decisions", () => host.navigate("inbox"))
        .flex().items_center().gap(5).px(6).py(1).rounded(5)
        .hover(e => e.bg(t.hover))
        .child(div().size(5).rounded_full().bg(t.blocked))
        .child(text(attention + " pending", 11).font_medium().text_color(t.blocked))));

  return row(12).h(28).flex_none().px(12).bg(t.chrome)
    .border_t_1().border_color(t.border).justify_between()
    .child(left).child(mid).child(right);
}

function taskNodeCard(host, task, assigned, incomingDeps, blockers) {
  const t = theme();
  const effState = task.effect === "uncertain" ? "uncertain" : task.state;
  const active = host.inspectorOpen && host.selection?.taskId === task.task_id;
  const roleInfo = formatWorkerRole(task.details?.worker_role);
  const roleGlyph = roleIcon(roleInfo?.isPreset ? task.details?.worker_role?.source?.id : task.details?.worker_role?.name);
  const scopeLabel = formatScope(task.details?.scope);
  const taskBlockers = blockers.filter(b => b.task_id === task.task_id);

  return pressable("flow-node-" + task.task_id, taskTitle(task), () => host.inspectTaskInPlace(task))
    .flex().flex_col().gap(7).min_w(0).p(11).rounded(12).border_1()
    .border_color(active ? t.accent : taskBlockers.length || ["blocked", "failed", "uncertain"].includes(effState) ? t.blocked : t.border)
    .bg(active ? t.selected : t.surface)
    .hover(el => el.bg(t.hover).border_color(t.input))
    .focus(el => el.border_color(t.accent))
    .child(row(6).justify_between()
      .child(row(5).child(codeText("T" + task.task_id).text_size(11).font_semibold())
        .when(task.revision > 1, el => el.child(codeText("r" + task.revision).text_size(10).text_color(t.muted))))
      .child(state(effState)))
    .child(text(taskTitle(task), 12).font_medium().max_h(36).overflow_hidden())
    .when(Boolean(roleInfo || scopeLabel), el => el.child(wrap().gap(4)
      .when(Boolean(roleInfo), c => c.child(chip(roleInfo.name, { glyph: roleGlyph, color: t.foreground })))
      .when(Boolean(scopeLabel), c => c.child(chip(scopeLabel)))))
    .when(incomingDeps.length > 0, el => el.child(wrap().gap(4)
      .children(incomingDeps.slice(0, 3).map(d =>
        chip("T" + d.depends_on_task_id + (d.kind === "candidate_verified" ? " verified" : ""), { glyph: "chevron-right" })))))
    .when(taskBlockers.length > 0, el => el.child(row(5)
      .child(icon("alert", t.blocked, 12))
      .child(div().min_w(0).flex_1().truncate().text_size(11).text_color(t.blocked).child(taskBlockers[0].code || "Blocked"))))
    .when(Boolean(assigned), el => el.child(row(6)
      .child(brandLogo(providerIcon(assigned.provider), 14))
      .child(muted(provider(assigned.provider) + " #" + assigned.run_id))));
}

export function workflowFlowCanvas(host, s, model, width) {
  const t = theme();
  const assignments = new Map(model.roles.flatMap(g => g.runs.filter(e => e.task).map(e => [e.task.task_id, e.run])));
  const { layers, incoming } = computeDependencyLayers(model.tasks, s.dependencies || []);
  const blockers = model.automationBlockers || [];

  if (!model.tasks.length) {
    return column(12).p(24).bg(t.surface).rounded(12).border_1().border_color(t.border)
      .child(empty("No tasks planned yet", "The Supervisor will decompose the objective into parallel and dependent task nodes here."));
  }

  const stackVertically = width < 820;
  const flow = stackVertically ? column(10).w_full() : row(10).items_start().w_full().flex_wrap();
  for (let i = 0; i < layers.length; i++) {
    const layer = layers[i];
    const colLabel = layer.depth === 0 ? "Initial · Parallel" : "Stage " + (layer.depth + 1);
    const lane = column(8).bg(t.chrome).rounded(12).border_1().border_color(t.border).p(10)
      .when(stackVertically, el => el.w_full())
      .when(!stackVertically, el => el.flex_1().min_w(215))
      .child(row(6).justify_between().px(2)
        .child(text(colLabel, 11).font_semibold().text_color(t.muted))
        .child(codeText(layer.tasks.length).text_size(11).text_color(t.muted)))
      .children(layer.tasks.map(task =>
        taskNodeCard(host, task, assignments.get(task.task_id), incoming.get(task.task_id) || [], blockers)));
    flow.child(lane);
    if (!stackVertically && i < layers.length - 1) {
      flow.child(div().flex_none().pt(38).child(icon("chevron-right", t.muted, 16)));
    }
  }
  return flow;
}

export function activeFleetStrip(host, model) {
  const t = theme();
  const runs = model.roles.flatMap(g => g.runs);
  if (!runs.length) return div();
  const strip = row(8).flex_wrap().w_full();
  for (const { run, task } of runs.slice(0, 8)) {
    const selected = host.inspectorOpen && host.selection?.runId === run.run_id;
    strip.child(pressable("fleet-pill-" + run.run_id, provider(run.provider) + " #" + run.run_id,
      () => host.inspectAgentInPlace(run.role, run.run_id))
      .flex().items_center().gap(7).px(9).py(6).rounded(9).border_1()
      .border_color(selected ? t.accent : t.border)
      .bg(selected ? t.selected : t.surface)
      .hover(e => e.bg(t.hover))
      .child(brandLogo(providerIcon(run.provider), 15))
      .child(text(run.role === "supervisor" ? "Supervisor" : task ? "T" + task.task_id : "Worker", 11).font_semibold())
      .child(codeText("#" + run.run_id).text_size(10).text_color(t.muted))
      .child(stateMark(run.state, t)));
  }
  return column(6).w_full()
    .child(text("Agents in this Run", 11).font_semibold().text_color(t.muted))
    .child(strip);
}

function renderStructuredOutput(output) {
  const t = theme();
  if (!output || typeof output !== "object") {
    return muted("No structured output payload attached to this report.");
  }
  const box = column(8);
  box.child(wrap().gap(6)
    .when(Boolean(output.contract), el => el.child(chip("Contract · " + output.contract, { glyph: "layers" })))
    .when(Boolean(output.status), el => el.child(state(output.status))));
  if (output.summary) box.child(text(output.summary, 12));
  const res = output.result;
  if (res && typeof res === "object") {
    if (res.verdict) {
      box.child(wrap().gap(6).child(chip("Verdict: " + res.verdict, { glyph: "role-judge", color: t.accent }))
        .when(typeof res.confidence === "number", el => el.child(chip("Confidence " + Math.round(res.confidence * 100) + "%"))));
    }
    if (Array.isArray(res.files_modified) && res.files_modified.length) {
      box.child(column(3).child(muted("Files modified")).children(res.files_modified.map(f =>
        row(5).child(icon("file", t.accent, 12)).child(codeText(f).text_size(11)))));
    }
    if (Array.isArray(res.changes) && res.changes.length) {
      box.child(column(3).child(muted("Changes")).children(res.changes.map(c => text("• " + c, 12))));
    }
    if (Array.isArray(res.findings) && res.findings.length) {
      box.child(column(4).child(muted("Findings")).children(res.findings.map(f =>
        column(2).p(7).rounded(8).bg(t.canvas).border_1().border_color(t.border)
          .child(row(6).child(chip(f.severity || "note")).child(codeText(f.location || "").text_size(11)))
          .child(text(f.issue || "", 12)))));
    }
    if (Array.isArray(res.checks) && res.checks.length) {
      box.child(column(4).child(muted("Validation checks")).children(res.checks.map(c =>
        row(6).justify_between().p(6).rounded(7).bg(t.canvas).border_1().border_color(t.border)
          .child(codeText(c.command || "").text_size(11).flex_1())
          .child(state(c.outcome === "pass" ? "passed" : c.outcome || "unknown")))));
    }
  }
  if (Array.isArray(output.evidence) && output.evidence.length) {
    box.child(column(3).child(muted("Evidence")).children(output.evidence.map(ev =>
      row(6).child(codeText(ev.reference || ev.kind || "").text_size(11).text_color(t.accent))
        .child(muted(ev.detail || "")))));
  }
  return box;
}

export function contextualInspector(host, s, model, width) {
  const t = theme();
  const sel = host.selection;
  if (!host.inspectorOpen || !sel) return null;

  const task = selectedTask(host, model);
  const runEntry = sel.runId != null ? model.roles.flatMap(g => g.runs).find(e => e.run.run_id === sel.runId) : null;
  const decision = sel.key ? model.decisions.find(d => d.key === sel.key)?.item : null;
  const proposal = sel.proposalId ? s.completion_proposal : null;
  if (!task && !runEntry && !decision && !proposal) return null;

  const fullWidth = width < 1040;
  const tabs = task
    ? [["summary", "Summary"], ["role", "Role"], ["output", "Output"], ["evidence", "Evidence"]]
    : [["summary", "Summary"]];
  const activeTab = tabs.some(([id]) => id === host.inspectorTab) ? host.inspectorTab : "summary";

  let titleText = "Inspector";
  let subtitleText = "";
  let badgeState = null;
  let headerIcon = null;
  const body = column(12).flex_1().min_h(0).p(14).overflow_y_scroll();
  const footer = row(8).flex_wrap().flex_none().p(10).bg(t.chrome).border_t_1().border_color(t.border);

  if (task) {
    const roleInfo = formatWorkerRole(task.details?.worker_role);
    const scopeLabel = formatScope(task.details?.scope) || labelState(task.details?.scope_kind);
    const exact = host.openedTarget && JSON.stringify(host.openedTarget) === JSON.stringify(host.detailTarget());
    const target = exact ? host.openedTarget : null;
    const blockers = (model.automationBlockers || []).filter(b => b.task_id === task.task_id);
    const linked = model.roles.flatMap(g => g.runs).find(e => e.task === task);
    const pane = linked && host.agentPane(linked.run.role, linked.run.run_id);

    titleText = "T" + task.task_id + " · Rev " + task.revision;
    subtitleText = taskTitle(task);
    badgeState = task.effect === "uncertain" ? "uncertain" : task.state;
    headerIcon = roleInfo ? iconBox(roleIcon(roleInfo.isPreset ? task.details?.worker_role?.source?.id : task.details?.worker_role?.name), t.accent, 30, 16) : null;

    if (activeTab === "summary") {
      body.child(field("Brief", task.details?.brief))
        .child(field("Acceptance criterion", task.details?.criterion))
        .child(wrap().gap(6)
          .when(Boolean(scopeLabel), el => el.child(chip(scopeLabel, { glyph: "shield" })))
          .when(Boolean(task.details?.worker_profile_id), el => el.child(chip(task.details.worker_profile_id, { glyph: "agents" }))));
      for (const b of blockers) {
        body.child(column(3).p(9).rounded(9).bg(t.canvas).border_1().border_color(t.blocked)
          .child(row(5).child(icon("alert", t.blocked, 13)).child(text(b.code || "Blocker", 11).font_semibold().text_color(t.blocked)))
          .child(text(b.message, 12)));
      }
      const attempts = (s.attempts || []).filter(a => a.task_id === task.task_id);
      if (attempts.length) {
        body.child(sectionRule()).child(muted("Attempts (" + attempts.length + ")"))
          .children(attempts.map(a => row(6).justify_between().p(7).rounded(8).bg(t.canvas).border_1().border_color(t.border)
            .child(codeText("A" + a.attempt_id + " · r" + a.task_rev).text_size(11))
            .child(state(a.state))));
      }
    } else if (activeTab === "role") {
      if (roleInfo) {
        body.child(wrap().gap(6)
          .child(chip(roleInfo.name, { glyph: roleIcon(roleInfo.isPreset ? task.details?.worker_role?.source?.id : task.details?.worker_role?.name), color: t.foreground }))
          .child(chip(roleInfo.sourceLabel)))
          .child(sectionRule())
          .child(text(roleInfo.instructions || "No role prompt recorded.", 12).line_height("18px"));
      } else {
        body.child(empty("No role snapshot", "This task does not have a pinned worker role."));
      }
    } else if (activeTab === "output") {
      body.child(renderStructuredOutput(task.details?.report?.output));
    } else if (activeTab === "evidence") {
      if (task.details?.report) {
        body.child(reportDetails(host, task.details.report, task.details.verification, target));
      } else {
        body.child(empty("No report yet", "Evidence appears after the Worker submits a report."));
      }
    }

    if (pane) footer.child(control("insp-terminal", "Terminal", () => host.showTerminal(pane), { compact: true, glyph: "terminal" }));
    footer.child(control("insp-activity", "Journal", () => host.showActivity({ taskId: task.task_id }), { compact: true, glyph: "activity" }));
    if (target?.cancel) footer.child(action(host, "insp-cancel", "Cancel attempt", () => host.act(sel, target, "attempt.cancel"), { compact: true }));
    if (target?.delivery) footer.child(control("insp-delivery", "Delivery", () => { host.navigate("delivery"); host.open(sel); }, { compact: true, glyph: "delivery" }));
  } else if (runEntry) {
    const { run, task: linkedTask } = runEntry;
    const pane = host.agentPane(run.role, run.run_id);
    titleText = provider(run.provider) + " #" + run.run_id;
    subtitleText = labelState(run.role);
    badgeState = run.state;
    headerIcon = brandLogoBox(providerIcon(run.provider), 32, 20);
    body.child(field("Model", run.reported_model))
      .child(field("Profile", run.profile_revision))
      .child(field("CLI", run.cli_version))
      .child(field("Session", run.session_id || "No provider session"))
      .when(Boolean(run.reason), el => el.child(chip(run.reason, { color: t.blocked })))
      .when(Boolean(linkedTask), el => el.child(sectionRule())
        .child(field("Linked task", "T" + linkedTask.task_id + " · " + taskTitle(linkedTask)))
        .child(control("insp-open-linked", "Inspect T" + linkedTask.task_id, () => host.inspectTaskInPlace(linkedTask), { compact: true })));
    if (pane) footer.child(control("insp-focus-term", "Focus terminal", () => host.selectAgent(run.role, run.run_id), { compact: true, primary: true, glyph: "terminal" }));
    footer.child(control("insp-run-log", "Run journal", () => host.showActivity({ runId: run.run_id }), { compact: true, glyph: "activity" }));
  } else if (decision) {
    const exact = host.openedTarget && JSON.stringify(host.openedTarget) === JSON.stringify(host.detailTarget());
    titleText = decision.task_id ? "Decision · T" + decision.task_id : "Decision";
    subtitleText = labelState(decision.category);
    badgeState = decision.verification?.status || decision.state || "pending";
    if (decision.category === "report") {
      body.child(reportDetails(host, decision, decision.verification, exact ? host.openedTarget : null));
    } else {
      body.child(codeText(decision.operation_id || decision.delivery_id || decision.worktree_id || decision.id));
    }
    footer.child(control("insp-full-decision", "Open in Decisions", () => host.showDecision(sel.key), { compact: true, primary: true }));
  } else if (proposal) {
    titleText = "Proposal #" + proposal.proposal_id;
    subtitleText = "Completion proposal";
    badgeState = proposal.disposition;
    body.child(text(proposal.summary, 13))
      .child(wrap().gap(5).children((proposal.report_ids || []).map(id => chip("Report #" + id, { glyph: "file" }))));
    footer.child(control("insp-open-proposal", "Review in Decisions", () => { host.navigate("inbox"); host.open({ proposalId: proposal.proposal_id }); }, { compact: true, primary: true }));
  }

  return column(0).flex_none().h_full().bg(t.surface).border_l_1().border_color(t.border)
    .when(fullWidth, e => e.w_full())
    .when(!fullWidth, e => e.w(width >= 1400 ? 392 : 348))
    .child(row(9).p(12).border_b_1().border_color(t.border).justify_between()
      .child(row(9).min_w(0).flex_1()
        .when(Boolean(headerIcon), e => e.child(headerIcon))
        .child(column(1).min_w(0).flex_1()
          .child(row(6).child(text(titleText, 13).font_semibold()).when(Boolean(badgeState), e => e.child(state(badgeState))))
          .when(Boolean(subtitleText), e => e.child(div().min_w(0).truncate().text_size(11).text_color(t.muted).child(subtitleText)))))
      .child(pressable("insp-close", "Close inspector", () => host.closeInspector())
        .flex().items_center().justify_center().size(26).rounded(7)
        .hover(e => e.bg(t.hover)).focus(e => e.border_color(t.accent))
        .child(icon("close", t.muted, 14))))
    .when(tabs.length > 1, e => e.child(row(4).px(10).py(6).border_b_1().border_color(t.border).bg(t.chrome)
      .children(tabs.map(([id, label]) => pressable("insp-tab-" + id, label, () => { host.inspectorTab = id; })
        .px(8).py(4).rounded(6).text_size(11).font_medium()
        .bg(activeTab === id ? t.selected : "#00000000")
        .text_color(activeTab === id ? t.foreground : t.muted)
        .hover(el => el.bg(t.hover))
        .child(label)))))
    .child(body)
    .child(footer);
}
