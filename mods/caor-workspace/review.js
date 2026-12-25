import { Textarea, TextareaState } from "gpui-base";
import { theme } from "herdr";
import { action, control, labelState, column, row, wrap, text, muted, field, state, stateColor, pageHeader,
  empty, targetAction, taskTitle, selectable, short, split, sheet, well, sectionTitle, codeText, kicker, sectionRule, icon, chip } from "./ui.js";

const categories = {
  report: "Report review", operation: "Operation needs inspection", writer: "Writer recovery",
  worktree: "Worktree recovery", effect: "Uncertain assignment", delivery: "Delivery recovery",
};

export function selectedTask(host, model) {
  const sel = host.selection;
  if (!sel || sel.taskId == null) return null;
  return model.tasks.find(task => task.task_id === sel.taskId && task.revision === sel.revision && task.attempt_id === sel.attemptId);
}

function reasonForm(host, target, op, label) {
  if (!host.reasonInput) return row().child(control(op + "-start", label, () => {
    if (target === host.openedTarget && !host.reasonInput) host.reasonInput = TextareaState.new({ value: "", rows: 2 });
  }));
  const rejecting = op === "review.reject";
  const input = host.reasonInput;
  const reason = input.value();
  return column(8).child(muted(rejecting ? "Reason for rejecting this report" : "Changes needed before completion"))
    .child(Textarea.new(input).id("decision-reason").accessibility_label("Decision reason")
      .w_full().px(10).rounded(10).border_1().border_color(theme().input).bg(theme().canvas).text_size(14))
    .child(wrap().child(action(host, op, rejecting ? "Confirm rejection" : "Send request", () => {
      if (input === host.reasonInput && input.value() === reason)
        return host.submitLifecycleDecision(op, target, { reason });
      host.selectionWarning = "The reason changed. Review it and submit again.";
    })).child(control("cancel-reason", "Cancel", () => host.clearLifecycleDraft())));
}

function proposalDetails(host, p, detail) {
  const target = host.openedTarget;
  detail.child(sectionTitle("Completion proposal #" + p.proposal_id, p.disposition ? state(p.disposition) : undefined))
    .child(text(p.summary)).child(muted(p.report_ids.map(id => "Report #" + id).join(" · ")));
  if (p.reason) detail.child(text(p.reason));
  if (p.disposition !== "pending") return;
  for (const blocker of p.approval_blockers) detail.child(text(blocker, 13).text_color(theme().blocked));
  const exact = target?.proposalId && JSON.stringify(target) === JSON.stringify(host.detailTarget());
  const ready = exact && host.lifecycleReady();
  for (const id of p.writable_report_ids) {
    detail.child(muted("Applied delivery for report #" + id));
    for (const d of p.delivery_options.filter(d => d.report_id === id)) {
      const label = "#" + d.delivery_id + " · " + d.target_ref + " · " + short(d.result_oid);
      detail.child(ready ? selectable("option-" + d.delivery_id, label, d.result_oid, null, () => {
        if (host.openedTarget === target) host.deliveryChoices[id] = d.delivery_id;
      }, host.deliveryChoices[id] === d.delivery_id) : codeText(label));
    }
  }
  if (!exact) detail.child(row().child(control("open-proposal", "Review proposal", () => host.open({ proposalId: p.proposal_id }))));
  else if (!ready) detail.child(muted("Check the Operator bridge and pending receipts."));
  else {
    const deliveries = { ...host.deliveryChoices };
    if (p.current && !p.approval_blockers.length && !host.reasonInput) {
      if (p.writable_report_ids.every(id => deliveries[id])) detail.child(row().child(action(host,
        "approve-completion", "Complete objective", () => {
          if (JSON.stringify(deliveries) === JSON.stringify(host.deliveryChoices))
            return host.submitLifecycleDecision("objective.approve_completion", target, { deliveries });
        }, { primary: true })));
      else detail.child(muted("Select one delivery per writable report to complete the objective."));
    }
    detail.child(reasonForm(host, target, "objective.request_changes", "Request changes"));
  }
}

export function reportDetails(host, report, verification, target) {
  const box = column(8).child(row().child(text(report.report_id == null ? "Report" : "Report #" + report.report_id, 14).font_semibold())
    .child(state(report.disposition || (report.accepted ? "accepted" : "reported"))));
  if (report.verdict) {
    box.child(row(8).child(muted("Advisory verdict")).child(state(report.verdict))
      .child(muted("Distinct from Operator approval")));
  }
  if (report.summary) box.child(text(report.summary, 15).line_height("23px"));
  if (report.disposition === "rejected") {
    const feedback = host.snapshot.inbox?.find(m => m.kind === "review.rejected" && m.body?.report_id === report.report_id);
    if (feedback) box.child(field("Reason", feedback.body.reason));
  }
  if (verification) box.child(wrap().gap(8).py(6)
    .child(state(verification.status))
    .when(Boolean(verification.verification_outcome), el => el.child(chip(labelState(verification.verification_outcome), { glyph: "check" })))
    .when(Boolean(verification.candidate_oid), el => el.child(chip(short(verification.candidate_oid), { glyph: "git-commit", color: theme().foreground }))));
  if (target?.accept && !host.reasonInput) box.child(row().child(targetAction(host, target, "review.accept", "Accept report", { primary: true, glyph: "check" })));
  if (target?.reject && host.snapshot.operator_lifecycle === 1) {
    if (host.lifecycleReady()) box.child(reasonForm(host, target, "review.reject", "Reject report"));
    else box.child(muted("Rejection requires the Operator bridge and no pending receipts."));
  }
  if (target?.operation) box.child(row().child(targetAction(host, target, "git.operation_get", "Inspect verification")));
  if (host.inspection) box.child(text(JSON.stringify(host.inspection, null, 2), 12).font_family("monospace"));
  const findings = report.attempt_id == null
    ? []
    : (host.snapshot?.review_findings?.open || []).filter(f => f.attempt_id === report.attempt_id);
  if (findings.length) {
    const fbox = column(6).pt(8).border_t_1().border_color(theme().border)
      .child(sectionTitle("Structured findings", wrap()
        .child(muted(findings.length + " open"))
        .when(report.attempt_id != null, el => el.child(control(
          "send-findings-" + report.attempt_id,
          "Send to agent",
          () => host.sendFindingsToAgent(report.attempt_id, findings.map(f => f.id)),
          { compact: true }
        )))));
    for (const f of findings) {
      const loc = f.line_start ? `${f.file_path}:${f.line_start}` : f.file_path;
      const tone = f.severity === "blocking" ? "blocked" : f.severity === "should_fix" ? "warning" : "ready";
      fbox.child(column(4).py(6).border_b_1().border_color(theme().border)
        .child(wrap().justify_between()
          .child(row(6)
            .child(codeText("[" + f.severity + "]").text_color(stateColor(tone, theme())))
            .child(codeText(loc)))
          .child(wrap()
            .child(control("open-find-" + f.id, "Neovim ↗", () =>
              host.openFileInEditor({ attemptId: f.attempt_id, filePath: f.file_path, line: f.line_start }),
            { compact: true }))
            .child(control("resolve-find-" + f.id, "Resolve", () =>
              host.resolveFinding(f.id, "resolved"), { compact: true }))
            .child(control("wontfix-find-" + f.id, "Wontfix", () =>
              host.resolveFinding(f.id, "wontfix"), { compact: true }))))
        .child(text(f.description, 13)));
    }
    box.child(fbox);
  }
  return box;
}

export function inbox(host, s, model, compact) {
  const selected = model.selected;
  const target = host.openedTarget;
  const list = [...model.decisions].sort((a, b) => Number(a.item.category === "report") - Number(b.item.category === "report"));
  const proposal = s.completion_proposal;
  const preview = host.selection?.proposalId ? null : selected || (!compact ? list[0]?.item : null);
  const queue = well().w(294).max_w_full().flex_none()
    .child(sectionTitle("Open items", muted(model.total + Number(proposal?.disposition === "pending"))).px(8).py(4));
  if (!list.length && !proposal?.proposal_id) queue.child(empty("Queue clear", "Pending reviews and recovery items appear here."));
  for (const { item, key } of list) {
    const task = model.tasks.find(t => t.task_id === item.task_id);
    const category = categories[item.category] || labelState(item.category);
    queue.child(selectable("inbox-" + key, task?.details?.brief || category,
      [category, item.task_id && "T" + item.task_id, item.phase].filter(Boolean).join(" · "),
      item.verification?.status || item.state || item.effect_state, () => host.showDecision(key), item === preview));
  }
  if (host.page || s.review_queue?.next_cursor) queue.child(wrap()
    .when(Boolean(host.page), el => el.child(control("queue-first", "First page", () => host.firstPage())))
    .when(Boolean((host.page || s.review_queue)?.next_cursor), el =>
      el.child(control("queue-next", "Next page", () => host.nextPage()))));

  const failures = model.tasks.filter(t => ["blocked", "failed"].includes(t.state));
  const autoBlockers = model.automationBlockers || [];
  const interventions = (Array.isArray(s.interventions?.items) ? s.interventions.items : []).filter(i => i.status === "pending");
  const blockedReports = (s.inbox || []).filter(m => m.kind === "report" && m.body?.kind === "blocked");
  if (failures.length || blockedReports.length || autoBlockers.length || interventions.length) {
    queue.child(sectionTitle("Tasks requiring attention").px(8).pt(4));
    for (const b of autoBlockers) {
      const id = [b.task_id ? "T" + b.task_id : "Supervisor", b.attempt_id ? "A" + b.attempt_id : null, b.code].filter(Boolean).join(" · ");
      const task = b.task_id != null && model.tasks.find(t => t.task_id === b.task_id);
      if (task) queue.child(selectable("auto-blocker-" + b.task_id, id, b.message, "blocked", () => host.showTask(task)));
      else queue.child(text(id + ": " + b.message, 12).text_color(theme().blocked));
    }
    for (const item of interventions) {
      queue.child(text("Intervention #" + item.intervention_id + (item.attempt_id ? " · A" + item.attempt_id : "") + (item.reason_code ? " · " + item.reason_code : ""), 12)
        .text_color(theme().blocked));
    }
    for (const t of failures) queue.child(selectable("attention-" + t.task_id, taskTitle(t), "T" + t.task_id, t.state, () => host.showTask(t)));
    for (const message of blockedReports) {
      const task = model.tasks.find(t => t.attempt_id === message.attempt_id);
      const label = "Blocked report #" + message.body.report_id;
      if (task) queue.child(selectable("blocked-" + message.message_id, label, taskTitle(task), "blocked", () => host.showTask(task)));
      else queue.child(muted(label + " · A" + message.attempt_id));
    }
  }

  if (proposal?.proposal_id) queue.child(selectable("proposal-" + proposal.proposal_id, "Completion proposal #" + proposal.proposal_id,
    proposal.summary, proposal.disposition, () => host.open({ proposalId: proposal.proposal_id }),
    host.selection?.proposalId === proposal.proposal_id));
  else if (preview && s.completion_proposal) queue.child(sectionRule())
    .child(sectionTitle("Completion proposal")).child(text(s.completion_proposal.summary));

  const detail = sheet(14).flex_1().min_w(390);
  if (preview) {
    const exact = selected && target && JSON.stringify(target) === JSON.stringify(host.detailTarget());
    const task = model.tasks.find(t => t.task_id === preview.task_id && t.revision === preview.task_rev);
    detail.child(kicker(categories[preview.category] || labelState(preview.category)))
      .child(pageHeader(task?.details?.brief || categories[preview.category], [
        preview.task_id && "T" + preview.task_id, preview.attempt_id && "A" + preview.attempt_id,
        preview.phase && labelState(preview.phase), preview.state && labelState(preview.state),
      ].filter(Boolean).join(" · "),
      selected ? control("inbox-back", compact ? "Back to queue" : "Clear selection", () => host.open(null)) : null))
      .child(sectionRule());
    if (preview.category === "report") {
      detail.child(reportDetails(host, preview, preview.verification, exact ? target : null));
    } else {
      detail.child(codeText(preview.operation_id || preview.delivery_id || preview.worktree_id || preview.id));
      if (exact && target.operation) detail.child(row().child(targetAction(host, target, "git.operation_get", "Inspect operation")));
      if (selected && host.inspection) detail.child(codeText(JSON.stringify(host.inspection, null, 2)));
    }
    if (!selected) detail.child(row().child(control("inbox-open-preview", "Select for review",
      () => host.showDecision(preview.category + ":" + preview.id), { primary: true })));
    else if (target && !exact) detail.child(row().child(control("inbox-refresh-selection", "Refresh selected evidence",
      () => host.showDecision(selected.category + ":" + selected.id))));
  } else if (proposal?.proposal_id) {
    proposalDetails(host, proposal, detail);
  } else if (s.completion_proposal) {
    detail.child(sectionTitle("Completion proposal")).child(text(s.completion_proposal.summary));
  } else {
    detail.child(empty("You're caught up", "There are no pending reviews or recovery items on this page."));
  }
  const contents = !compact ? split().child(queue).child(detail) :
    selected ? detail.min_w(0) : column(10).child(queue.w_full())
      .when(Boolean(s.completion_proposal), el => el.child(detail.min_w(0)));
  return column(16).child(pageHeader("Operator inbox")).child(contents);
}

function changedFiles(host, attemptId, stat) {
  const result = sheet(5).child(sectionTitle("Verified file changes"));
  for (const line of stat.split("\n").filter(line => line.trim())) {
    const match = line.match(/^(.*?)\s+\|\s+(.+)$/);
    const t = theme();
    const entry = wrap().py(7).border_b_1().border_color(t.border);
    if (match) {
      const filePath = match[1].trim();
      entry.child(icon("file", t.accent, 15))
        .child(codeText(filePath).flex_1())
        .child(codeText(match[2]).text_color(t.muted))
        .child(control("open-diff-" + attemptId + "-" + filePath, "Neovim ↗", () =>
          host.openFileInEditor({ attemptId, filePath }), { compact: true }));
    } else entry.child(codeText(line.trim()).text_color(t.muted));
    result.child(entry);
  }
  return result;
}

export function delivery(host, s, model, compact) {
  const selected = selectedTask(host, model);
  const reported = model.tasks.filter(t => t.details?.report);
  const task = selected || (!compact ? reported.find(t => s.git_worktrees?.some(w =>
    w.attempt_id === t.attempt_id && w.candidate_oid)) || reported[0] : null);
  const openReport = t => host.open({ taskId: t.task_id, revision: t.revision, attemptId: t.attempt_id });
  const queue = well().w(262).max_w_full().flex_none()
    .child(sectionTitle("Submitted reports", muted(reported.length)).px(8).py(4));
  for (const t of reported) queue.child(selectable("delivery-task-" + t.task_id, taskTitle(t),
    ["T" + t.task_id, t.details.report.report_id != null && "Report #" + t.details.report.report_id].filter(Boolean).join(" · "),
    t.details.report.disposition || (t.details.report.accepted ? "accepted" : "reported"),
    () => openReport(t), t === task));
  const work = column(12).flex_1().min_w(430);
  if (!task) {
    work.child(sheet().child(empty("No delivery evidence", "Reports appear after a worker submits a result.")));
  } else {
    const target = host.openedTarget;
    const exact = selected && target && JSON.stringify(target) === JSON.stringify(host.detailTarget());
    const worktrees = (s.git_worktrees || []).filter(w => w.attempt_id === task.attempt_id);
    const deliveries = (s.git_deliveries || []).filter(d => d.attempt_id === task.attempt_id);
    const header = sheet(12).child(pageHeader(taskTitle(task), "T" + task.task_id,
      wrap().when(Boolean(compact && selected), el => el.child(control("delivery-back", "Back to reports", () => host.open(null))))
        .child(control("delivery-task", "Open task ↗", () => host.showTask(task)))
        .when(!selected, el => el.child(control("delivery-open-preview", "Select report", () => openReport(task), { primary: true })))))
      .child(sectionRule());
    if (task.details.report) header.child(reportDetails(host, task.details.report, task.details.verification, exact ? target : null));
    work.child(header);
    for (const w of worktrees) {
      const identity = sheet(8).flex_1().min_w(222)
        .child(sectionTitle("Candidate", state(w.state)))
        .child(field("Worktree", "#" + w.worktree_id))
        .child(column(4).child(muted("Base")).child(codeText(short(w.base_oid)).tooltip(w.base_oid || "")))
        .child(column(4).child(muted("Candidate commit")).child(codeText(short(w.candidate_oid)).tooltip(w.candidate_oid || "")));
      const evidence = split();
      if (w.verified_diff_stat) evidence.child(changedFiles(host, task.attempt_id, w.verified_diff_stat).flex_grow(2).min_w(270));
      work.child(evidence.child(identity));
    }
    const publication = sheet(10).child(sectionTitle("Private-ref publication"));
    for (const d of deliveries) publication.child(column(6).pt(8).border_t_1().border_color(theme().border)
      .child(row().justify_between().child(codeText(d.target_ref)).child(state(d.effect_state)))
      .child(muted("Delivery #" + d.delivery_id))
      .child(field("Candidate", d.candidate_oid))
      .child(field("Expected old commit", d.expected_old_oid))
      .when(Boolean(d.conflict_detail), el => el.child(field("Conflict", d.conflict_detail))));
    if (!deliveries.length && !target?.delivery) publication.child(muted("No publication recorded."));
    if (selected && !exact) publication.child(row().child(control("delivery-refresh", "Refresh selected evidence", () => host.open(host.selection))));
    if (exact && target.delivery?.action) publication.child(row().child(targetAction(host, target, target.delivery.action, target.delivery.label, { primary: true })));
    work.child(publication);
  }
  const contents = !compact ? split().child(queue).child(work) :
    task ? work.min_w(0) : reported.length ? queue.w_full() : work.min_w(0);
  return column(16).child(pageHeader("Delivery")).child(contents);
}
