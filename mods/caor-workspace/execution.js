import { div } from "gpui-kit";
import { Textarea } from "gpui-base";
import { theme } from "herdr";
import { control, labelState, column, row, wrap, text, muted, field, state, pageHeader,
  empty, action, targetAction, taskTitle, selectable, provider, panel, split, sectionTitle, pressable, stateColor, sheet, well, kicker, sectionRule, codeText, icon, brandLogo, brandLogoBox, chip, providerIcon, roleIcon } from "./ui.js";
import { activityContext, formatScope, formatWorkerRole, taskRoleSummary } from "./model.js";
import { reportDetails, selectedTask } from "./review.js";

function agentTitle(run, role) {
  return [labelState(role), run?.run_id ? "#" + run.run_id : null, run?.provider ? provider(run.provider) : null]
    .filter(Boolean).join(" · ");
}

export function agents(host, s, model, compact) {
  const entries = model.roles.flatMap(group => group.runs);
  const selected = entries.find(({ run }) => run.run_id === host.selection?.runId);
  const shown = selected || entries.find(({ run }) => !["exited", "failed", "stopped"].includes(run.state)) || entries[0];
  const roster = well().w(292).max_w_full().flex_none();
  for (const { role, runs } of model.roles) {
    roster.child(kicker((role === "supervisor" ? "SUPERVISOR" : "WORKERS") + " · " + runs.length).px(8).mt(4));
    for (const { run, task } of runs) roster.child(selectable("run-" + run.run_id, provider(run.provider),
      task ? "T" + task.task_id + " · " + taskTitle(task) : run.reported_model || "Run #" + run.run_id,
      run.state, () => host.showAgent(role, run.run_id), shown?.run === run,
      { logo: providerIcon(run.provider) }));
    if (!runs.length) roster.child(muted("No runs"));
    if (s.runtime.panes.some(pin => pin.role === role)) roster.child(row().py(4)
      .child(control("role-terminal-" + role, "Open " + role + " terminal ↗", () => host.focusRole(role), { compact: true })));
  }
  if (s.external_supervisor?.attached) roster.child(sectionRule()).child(field("Attended Supervisor", s.external_supervisor.session_id))
    .child(row().child(action(host, "detach-supervisor", "Detach session", () =>
      host.sendOperator("supervisor.detach_external", {}))));

  const inspector = column(12).flex_1().min_w(380);
  if (!shown) return column(16).child(pageHeader("Agents")).child(roster.w_full())
    .child(sheet().child(empty("No provider runs", "Agent runs appear here after dispatch.")));
  const { run, task } = shown;
  const pane = host.agentPane(run.role, run.run_id);
  const details = sheet(12).child(row(12)
    .child(brandLogoBox(providerIcon(run.provider), 44, 28))
    .child(column(3).flex_1().child(text(provider(run.provider), 22).font_semibold())
      .child(muted(labelState(run.role) + " / Run #" + run.run_id)))
    .child(wrap().child(state(run.state))
      .when(Boolean(pane), el => el.child(control("agent-terminal", "Focus terminal",
        () => host.selectAgent(run.role, run.run_id), { glyph: "terminal", primary: true })))))
    .child(sectionRule()).child(split().child(field("Model", run.reported_model).flex_1().min_w(170))
      .child(field("Profile", run.profile_revision).flex_1().min_w(170))
      .child(field("CLI", run.cli_version).flex_1().min_w(110)));
  if (run.reason) details.child(text(run.reason).text_color(theme().blocked));
  details.child(wrap().child(control("agent-activity", "Run activity ↗", () => host.showActivity({ runId: run.run_id }))));
  inspector.child(details);
  const assignment = sheet(8).flex_1().min_w(228).child(sectionTitle("Current assignment"));
  if (task) assignment.child(text(taskTitle(task), 16).font_semibold())
    .child(row().child(state(task.state)).child(muted("T" + task.task_id)))
    .child(row().child(control("agent-task", "Open task ↗", () => host.showTask(task))));
  else if (run.role === "supervisor" && s.objective) assignment.child(field("Workspace objective", s.objective.goal))
    .child(row().child(control("agent-objective", "Open objective ↗", () => host.navigate("objectives"))));
  else assignment.child(muted("No matching assignment"));
  const session = sheet(8).flex_1().min_w(228).child(sectionTitle("Session"))
    .child(run.session_id ? codeText(run.session_id) : muted("No provider session recorded"));
  if (!pane) session.child(muted("No unique native terminal binding"));
  if (selected && ["requested", "starting", "ready"].includes(run.state)) session.child(row()
    .child(action(host, "stop-run", "Stop invocation", () => {
      if (host.selection?.runId === run.run_id && host.snapshot.provider_runs?.some(current =>
        current.run_id === run.run_id && current.state === run.state))
        return host.sendOperator("provider.stop_offline", { run_id: run.run_id });
    })));
  inspector.child(split().child(assignment).child(session));
  return column(16).child(pageHeader("Agents"))
    .child(compact ? column(12).child(roster.w_full()).child(inspector.min_w(0)) :
      split().child(roster).child(inspector));
}
const lanes = [
  { title: "Ready & queued", states: ["ready", "queued", "pending", "assigned"], tone: "ready" },
  { title: "In flight", states: ["active", "running", "cancelling"], tone: "active" },
  { title: "Review", states: ["reported", "awaiting_review"], tone: "verified" },
  { title: "Settled", states: ["accepted", "completed", "cancelled"], tone: "accepted" },
  { title: "Needs attention", states: ["failed", "blocked", "uncertain"], tone: "blocked" },
];

function taskState(task) {
  return task.effect === "uncertain" ? "uncertain" : task.state;
}

function taskBoard(host, tasks, assignments) {
  const board = split().gap(12);
  const t = theme();
  const groups = lanes.map(lane => ({ ...lane, tasks: [] }));
  for (const task of tasks) {
    const lane = groups.find(group => group.states.includes(taskState(task))) || groups[0];
    lane.tasks.push(task);
  }
  for (const lane of groups.filter(group => group.tone !== "blocked" || group.tasks.length)) {
    const limit = host.expandedTaskLane === lane.title ? lane.tasks.length : 4;
    const columnView = well(7).flex_1().min_w(212)
      .child(row(8).px(4).pt(3).pb(5)
        .child(div().size(7).rounded_full().bg(stateColor(lane.tone, t)))
        .child(text(lane.title, 13).font_semibold().flex_1())
        .child(muted(lane.tasks.length)));
    if (!lane.tasks.length) columnView.child(muted("No tasks").p(8));
    for (const task of lane.tasks.slice(0, limit)) {
      const assigned = assignments.get(task.task_id);
      const roleInfo = formatWorkerRole(task.details?.worker_role);
      const roleGlyph = roleIcon(roleInfo?.source === "preset" ? task.details?.worker_role?.source?.id : task.details?.worker_role?.name);
      const scopeLabel = formatScope(task.details?.scope);
      columnView.child(pressable("task-card-" + task.task_id, taskTitle(task), () => host.showTask(task))
        .flex().flex_col().gap(8).min_w(0).p(11).bg(t.surface).rounded(12).tooltip(taskTitle(task))
        .border_1().border_color(t.border).hover(el => el.bg(t.hover).border_color(t.input)).focus(el => el.border_color(t.accent))
        .child(row().justify_between().child(chip("T" + task.task_id)).child(state(taskState(task))))
        .child(text(taskTitle(task), 13).max_h(42).overflow_hidden().font_medium())
        .when(Boolean(roleInfo), el => el.child(wrap().gap(5)
          .child(chip(roleInfo.name + (roleInfo.isPreset ? " · preset" : " · task"), { glyph: roleGlyph, color: t.foreground }))
          .when(Boolean(scopeLabel), el => el.child(chip(scopeLabel)))))
        .when(Boolean(assigned) || task.revision > 1, el =>
          el.child(row(6).justify_between()
            .when(Boolean(assigned), el2 => el2.child(row(6).child(brandLogo(providerIcon(assigned.provider), 14)).child(muted(provider(assigned.provider) + " #" + assigned.run_id))))
            .when(task.revision > 1, el2 => el2.child(chip("rev " + task.revision))))));
    }
    if (lane.tasks.length > 4) columnView.child(row().child(control("lane-more-" + lane.tone,
      limit === 4 ? "Show " + (lane.tasks.length - 4) + " more" : "Show fewer",
      () => { host.expandedTaskLane = limit === 4 ? lane.title : null; })));
    board.child(columnView);
  }
  return board;
}

export function tasks(host, s, model, compact) {
  const chosen = selectedTask(host, model);
  if (chosen) return taskDetails(host, s, chosen, model, compact);
  const all = model.tasks;
  const filters = ["all", ...new Set(all.map(t => t.state))];
  const filtered = all.filter(t => host.taskFilter === "all" || t.state === host.taskFilter);
  const perPage = 12;
  const index = Math.max(0, Math.min(host.taskPage, Math.ceil(filtered.length / perPage) - 1));
  const start = index * perPage;
  const create = s.objective ? control("new-task", "New task", () => host.openTaskComposer(), { primary: true, glyph: "plus" }) : null;
  const board = (host.taskDisplay || (compact ? "list" : "board")) === "board";
  const box = column(16).child(pageHeader("Tasks", model.progress, wrap()
    .child(control("task-mode-board", "Board", () => { host.taskDisplay = "board"; }, { selected: board }))
    .child(control("task-mode-list", "List", () => { host.taskDisplay = "list"; }, { selected: !board }))
    .when(Boolean(create), el => el.child(create))));
  if (host.taskDraft) {
    const draft = host.taskDraft;
    const form = panel(12).max_w(790).child(sectionTitle("New task"));
    for (const [key, label] of [["brief", "Task brief"], ["criterion", "Acceptance criterion"]]) {
      form.child(column(4).child(muted(label)).child(Textarea.new(draft[key]).id("task-draft-" + key)
        .accessibility_label(label).w_full().px(10).rounded(10).border_1().border_color(theme().input)
        .focus(el => el.border_color(theme().accent)).bg(theme().canvas)));
    }
    if (host.taskError) form.child(text(host.taskError, 12).text_color(theme().blocked));
    form.child(wrap().child(action(host, "submit-task", "Create task", () => {
      const payload = Object.fromEntries(Object.entries(draft).map(([key, input]) => [key, input.value().trim()]));
      return host.createTask(draft, payload);
    }, { primary: true })).child(control("close-task-draft", "Close", () => host.closeTaskComposer())));
    return box.child(form);
  }
  if (host.selection?.taskId != null) box.child(muted("The selected task changed. Select its current revision."));
  if (!all.length) return box.child(empty("No tasks yet", "Assignments will appear here after the engine records them."));
  const assignments = new Map(model.roles.flatMap(group => group.runs.filter(entry => entry.task)
    .map(entry => [entry.task.task_id, entry.run])));
  if (s.objective_progress?.total > all.length) box.child(muted("Showing the " + all.length + " most recent tasks published by the engine."));
  if (board) return box.child(taskBoard(host, all, assignments));
  box.child(wrap().children(filters.map(key => control("task-filter-" + key, key === "all" ? "All states" : labelState(key), () => {
    host.taskFilter = key;
    host.taskPage = 0;
  }, { selected: host.taskFilter === key }))));
  box.child(column(0).children(filtered.slice(start, start + perPage).map(t => {
    const assigned = assignments.get(t.task_id);
    const roleSummary = taskRoleSummary(t);
    return selectable("task-" + t.task_id, taskTitle(t),
      ["T" + t.task_id, "Rev " + t.revision, roleSummary, assigned && agentTitle(assigned, assigned.role)].filter(Boolean).join(" · "),
      t.effect === "uncertain" ? "uncertain" : t.state, () => host.showTask(t));
  })));
  box.child(wrap().child(muted(filtered.length ? (start + 1) + "–" + Math.min(filtered.length, start + perPage) + " of " + filtered.length : "No tasks in this state."))
    .when(index > 0, el => el.child(control("tasks-prev", "Previous", () => { host.taskPage = index - 1; })))
    .when(start + perPage < filtered.length, el => el.child(control("tasks-next", "Next", () => { host.taskPage = index + 1; }))));
  return box;
}

function taskDetails(host, s, task, model, compact) {
  const target = host.openedTarget;
  const current = host.detailTarget();
  const exact = target && JSON.stringify(target) === JSON.stringify(current);
  const linked = model.roles.flatMap(g => g.runs).find(entry => entry.task === task);
  const pane = linked && host.agentPane(linked.run.role, linked.run.run_id);
  const actions = wrap().child(control("task-back", "Back to tasks", () => host.open(null)))
    .child(control("task-collaboration", host.taskContext ? "Hide collaboration" : "Collaboration", () => {
      host.taskContext = host.taskContext ? null : task.task_id;
    }, { selected: Boolean(host.taskContext) }));
  actions.child(control("task-activity", "Task activity", () => host.showActivity({ taskId: task.task_id })));
  if (pane) actions.child(control("task-terminal", "Open bound terminal", () => host.showTerminal(pane)));
  const head = column(10).child(actions)
    .child(pageHeader(taskTitle(task), "T" + task.task_id + " · Revision " + task.revision, state(taskState(task))));
  const main = column(12).flex_1().min_w(400);
  const roleInfo = formatWorkerRole(task.details?.worker_role);
  const scopeLabel = formatScope(task.details?.scope) || labelState(task.details?.scope_kind);
  const blockers = (model.automationBlockers || []).filter(b => b.task_id === task.task_id);
  const body = panel(12)
    .child(field("Task brief (read-only)", task.details?.brief))
    .child(field("Acceptance criterion (read-only)", task.details?.criterion))
    .when(Boolean(scopeLabel || task.details?.worker_profile_id), el => el.child(wrap().gap(14)
      .when(Boolean(scopeLabel), c => c.child(field("Scope", scopeLabel)))
      .when(Boolean(task.details?.worker_profile_id), c => c.child(field("Worker profile", task.details.worker_profile_id)))));
  if (roleInfo) {
    body.child(sectionRule())
      .child(column(6)
        .child(row().justify_between().flex_wrap()
          .child(text("Worker role · " + roleInfo.name, 13).font_semibold())
          .child(muted(roleInfo.sourceLabel)))
        .child(field("Role prompt (separate from task brief)", roleInfo.instructions)));
  }
  for (const b of blockers) {
    const label = [b.attempt_id ? "A" + b.attempt_id : null, b.code].filter(Boolean).join(" · ");
    body.child(text("Waiting / blocker (" + label + "): " + b.message, 12).text_color(theme().blocked));
  }
  if (task.details?.source_report_id) body.child(muted("Follow-up to report #" + task.details.source_report_id));
  const sidebar = column(12).w(354).max_w_full().flex_none();
  const attempts = (s.attempts || []).filter(a => a.task_id === task.task_id);
  const attemptPanel = panel(8).child(sectionTitle("Attempts", muted(attempts.length)));
  for (const a of attempts) attemptPanel.child(row().justify_between().flex_wrap().px(8).py(6).rounded(8).bg(theme().chrome)
    .child(text("A" + a.attempt_id + " · Rev " + a.task_rev + (a.scope_kind ? " · " + labelState(a.scope_kind) : ""), 12))
    .child(state(a.state)));
  if (!attempts.length) attemptPanel.child(muted("No attempts in the snapshot."));
  sidebar.child(attemptPanel);
  const deps = (s.dependencies || []).filter(d => d.task_id === task.task_id || d.depends_on_task_id === task.task_id);
  if (deps.length) sidebar.child(panel(8).child(sectionTitle("Dependencies"))
    .children(deps.map(d => muted("T" + d.task_id + " depends on T" + d.depends_on_task_id +
      " · Rev " + d.required_rev + " · " + labelState(d.kind)))));
  if (!exact && target) body.child(control("task-refresh", "Refresh selected evidence", () => host.showTask(task)));
  if (exact) {
    const launch = host.workerLaunchTarget(target.id);
    const draft = host.workerLaunchDraft?.body.attempt_id === target.id ? host.workerLaunchDraft : null;
    if (target.cancel || launch || draft) {
      body.child(wrap()
        .when(target.cancel, el => el.child(targetAction(host, target, "attempt.cancel", "Cancel attempt")))
        .when(Boolean(launch), el => el.child(targetAction(host, target, "launch", "Review worker launch")))
        .when(Boolean(draft), el => el.child(muted(draft.summary))
          .child(targetAction(host, target, "confirm-launch", "Confirm worker launch", { primary: true }))));
    }
  }
  if (host.workerLaunchError) body.child(muted(host.workerLaunchError));
  main.child(body);
  if (task.details?.report) {
    const report = panel(10).child(reportDetails(host, task.details.report, task.details.verification, exact ? target : null));
    if (target?.delivery) report.child(row().child(control("task-delivery", "Open candidate and delivery", () => {
      host.navigate("delivery");
      host.open({ taskId: task.task_id, revision: task.revision, attemptId: task.attempt_id });
    })));
    main.child(report);
  }
  if (host.taskContext) sidebar.child(panel(8).child(sectionTitle("Task collaboration"))
    .child(messages(s, task.attempt_id ?? 0)));
  return column(14).child(head).child(compact ? column(12).child(main.min_w(0)).child(sidebar.w_full()) :
    split().child(main).child(sidebar));
}

function messageTitle(message) {
  const recipient = labelState(message.recipient);
  if (message.kind === "message")
    return (message.recipient === "worker" ? "Supervisor" : "Worker") + " → " + recipient;
  if (message.kind === "report") return "Worker report → Supervisor";
  return [labelState(message.kind), recipient && "to " + recipient].filter(Boolean).join(" ");
}

function messages(s, attemptId, taskId) {
  const list = (s.inbox || []).filter(m => (attemptId == null || m.attempt_id === attemptId) &&
    (taskId == null || (s.attempts || []).some(a => a.task_id === taskId && a.attempt_id === m.attempt_id)));
  if (!list.length || attemptId === 0) return empty("No collaboration entries", "Assignment acknowledgements, follow-ups and reports appear here.");
  const box = column(0).w_full().rounded(10).border_1().border_color(theme().border).bg(theme().surface).overflow_hidden();
  for (const m of [...list].sort((a, b) => a.message_id - b.message_id)) {
    const attempt = (s.attempts || []).find(a => a.attempt_id === m.attempt_id);
    const incoming = m.kind === "message" || m.kind === "report";
    const meta = ["#" + m.message_id, attempt && "T" + attempt.task_id, "A" + m.attempt_id].filter(Boolean).join(" · ");
    box.child(column(4).w_full().px(14).py(11).border_b_1().border_color(theme().border)
      .child(row(8).justify_between().flex_wrap()
        .child(row(7)
          .child(div().size(6).rounded_full().bg(incoming ? theme().accent : theme().muted).flex_none())
          .child(text(messageTitle(m), 13).font_medium()))
        .child(muted(m.acknowledged ? "Acknowledged" : "Awaiting acknowledgement")))
      .when(Boolean(m.body?.text || m.summary), el => el.child(text(m.body?.text || m.summary, 13)))
      .when(Boolean(m.body?.report_id), el => el.child(muted("Report #" + m.body.report_id + " · " + labelState(m.body.kind))))
      .child(muted(meta)));
  }
  return box;
}

export function activity(host, s, _model, compact) {
  const scope = host.activityScope;
  const entries = (s.activity || []).map(event => ({ event, context: activityContext(s, event) }))
    .filter(({ context }) => (!scope?.taskId || context.taskId === scope.taskId) &&
      (!scope?.runId || context.runId === scope.runId));
  const collaboration = host.activityFilter === "collaboration";
  const filesView = host.activityFilter === "files";
  const tabs = wrap()
    .child(control("activity-files", "Agent files", () => {
      host.activityFilter = "files";
    }, { selected: filesView }))
    .child(control("activity-all", "Engine journal",
      () => { host.activityFilter = "all"; }, { selected: !collaboration && !filesView }))
    .when(!scope?.runId, el => el.child(control("activity-collaboration", "Collaboration", () => {
      host.activityFilter = "collaboration";
      host.activityThread = null;
    }, { selected: collaboration })));
  const box = column(14).child(pageHeader("Activity",
    scope?.taskId ? "Task #" + scope.taskId : scope?.runId ? "Run #" + scope.runId : null,
    scope ? control("clear-activity-scope", "Clear scope", () => host.showActivity(null)) : null))
    .child(tabs);
  if (filesView) {
    const touched = (s.activity_summary?.recent_files || []).filter(
      f => !scope?.taskId || f.task_id === scope.taskId
    );
    const panel = sheet(0).child(sectionTitle("Agent Activity Inspector", muted(touched.length + " files")));
    if (!touched.length) {
      panel.child(empty("No agent file activity recorded", "Observed worker/provider file operations appear here."));
    }
    for (const f of touched) {
      const tierBadge = f.tier === "verified" ? "[VER]" : f.tier === "inferred" ? "[INF]" : "[OBS]";
      const tone = f.tool_status === "error" || f.tool_status === "denied" ? "blocked" :
        f.tier === "verified" ? "verified" : "ready";
      panel.child(row(10).min_h(40).py(6).border_b_1().border_color(theme().border)
        .child(codeText(tierBadge).w(48).flex_none().text_color(stateColor(tone, theme())))
        .child(codeText(f.op).w(62).flex_none().text_color(theme().muted))
        .child(codeText(f.file_path).flex_1())
        .child(muted(["T" + f.task_id, "A" + f.attempt_id, f.provider, f.touches > 1 && (f.touches + "×")]
          .filter(Boolean).join(" · ")))
        .when(f.file_path && f.file_path !== ".", el => el.child(
          control("open-act-" + f.attempt_id + "-" + f.file_path, "Neovim ↗", () =>
            host.openFileInEditor({ attemptId: f.attempt_id, filePath: f.file_path }),
          { compact: true })
        )));
    }
    return box.child(panel);
  }
  if (collaboration) {
    const attempts = s.attempts || [];
    const records = (s.inbox || []).filter(m => !scope?.taskId ||
      attempts.some(a => a.task_id === scope.taskId && a.attempt_id === m.attempt_id));
    const ids = [...new Set(records.map(m => m.attempt_id))];
    const active = ids.includes(host.activityThread) ? host.activityThread : null;
    const rail = well().w(242).max_w_full().flex_none().child(kicker("THREADS").px(8).pt(3))
      .child(selectable("thread-all", "All attempts", records.length + " entries", null,
        () => { host.activityThread = null; }, active == null));
    for (const id of ids) {
      const attempt = attempts.find(a => a.attempt_id === id);
      const task = s.tasks.find(t => t.task_id === attempt?.task_id);
      rail.child(selectable("thread-" + id, task ? taskTitle(task) : "Attempt " + id, "A" + id,
        null, () => { host.activityThread = id; }, active === id));
    }
    const thread = messages(s, active, scope?.taskId);
    return box.child(compact ? column(10).child(rail.w_full()).child(thread) :
      split().child(rail).child(column(10).flex_1().min_w(385).child(thread)));
  }
  const kinds = [...new Set(entries.map(({ event }) => event.kind.split(".")[0]))];
  const filters = [["all", "All events"], ...kinds.map(key => [key, labelState(key)])];
  const rail = well().w(206).max_w_full().flex_none().child(kicker("EVENT TYPE").px(8).pt(3));
  for (const [key, label] of filters) rail.child(selectable("activity-type-" + key, label, null, null,
    () => { host.activityFilter = key; }, host.activityFilter === key));
  const visible = entries.filter(({ event }) => host.activityFilter === "all" || event.kind.startsWith(host.activityFilter + "."));
  const timeline = sheet(0).flex_1().min_w(385).child(sectionTitle("Journal", muted(visible.length + " events")));
  if (!visible.length) timeline.child(empty("No events in this view", s.activity ? "Choose another event type." : "The publisher has no journal available."));
  for (const { event: e, context } of visible) {
    const label = labelState(e.kind.replace(".", " "));
    const tone = e.kind.includes("fail") || e.kind.includes("uncertain") ? "blocked" :
      e.kind.startsWith("review.") || e.kind.startsWith("report.") ? "verified" : "ready";
    timeline.child(row(12).min_h(42).border_b_1().border_color(theme().border)
      .child(codeText("#" + e.seq).w(56).flex_none().text_color(theme().muted))
      .child(div().size(7).rounded_full().bg(stateColor(tone, theme())).flex_none())
      .child(text(label).flex_1())
      .child(muted(context.taskId != null ? "T" + context.taskId : context.runId != null ? "Run #" + context.runId : "Entity #" + e.entity_id)));
  }
  if (compact) {
    const choices = wrap().gap(4).children(filters.map(([key, label]) =>
      control("activity-compact-" + key, label, () => { host.activityFilter = key; },
        { compact: true, selected: host.activityFilter === key })));
    return box.child(choices).child(timeline.min_w(0));
  }
  return box.child(split().child(rail).child(timeline));
}
