import { theme } from "herdr";
import { control, column, row, wrap, text, muted, field, provider, labelState, state, split, brandLogoBox, providerIcon, chip, sectionRule } from "./ui.js";

function providerCard(id, entry, runs) {
  const t = theme();
  const { reference_version: version, config } = entry;
  const observed = runs.find(run => run.provider === id && run.cli_version)?.cli_version;
  const statusKey = config?.mode || (config ? "ready" : "unconfigured");
  const card = column(10).flex_1().min_w(210).p(14).bg(t.canvas)
    .rounded(12).border_1().border_color(config ? t.input : t.border)
    .child(row(10).justify_between()
      .child(row(9).child(brandLogoBox(providerIcon(id), 36, 22))
        .child(column(2)
          .child(text(provider(id), 14).font_semibold())
          .child(muted(config ? "Configured" : "Not configured"))))
      .child(state(statusKey)));
  if (config) {
    const model = config.model || (config.provider_model_selection ? "Provider default" : "Unavailable");
    const route = [config.route, config.reasoning_effort].filter(Boolean).join(" · ");
    const showRoute = route && !String(model).startsWith(route + "/");
    card.child(sectionRule())
      .child(wrap().gap(10)
        .child(field("Model", model).flex_1().min_w(120))
        .when(showRoute, el => el.child(field("Route", route).min_w(90))));
    const limits = id === "omp" ? [
      config.relay_budget?.max_requests != null && config.relay_budget.max_requests + " req cap",
      config.relay_budget?.timeout_secs != null && config.relay_budget.timeout_secs + "s timeout",
    ] : [
      config.turn_limit != null && config.turn_limit + " turns",
      config.turn_timeout_secs != null && config.turn_timeout_secs + "s/turn",
      config.invocation_timeout_secs != null && config.invocation_timeout_secs + "s max",
    ];
    const summary = limits.filter(Boolean).join(" · ");
    if (summary) card.child(chip(summary, { glyph: "shield" }));
  } else {
    card.child(sectionRule()).child(muted("No runtime-config.json entry"));
  }
  const meta = wrap().gap(6);
  if (observed) meta.child(chip("CLI " + observed));
  if (version) meta.child(chip("Ref " + version));
  if (observed || version) card.child(meta);
  return card;
}

function profileAction(host, profile, active, objective) {
  const p = profile;
  if (active || !objective || !p.enabled) return null;
  if (p.admitted) {
    const field = p.role === "supervisor" ? "supervisor_profile_id" : "default_worker_profile_id";
    return control("select-prof-" + p.id, "Set as " + p.role, () =>
      host.sendOperator("objective.profiles", { [field]: p.id }), { compact: true });
  }
  if (p.external_scoped_admission && p.role === "supervisor") {
    return control("select-ext-prof-" + p.id, "Select external-scoped", () =>
      host.sendOperator("objective.profiles", { supervisor_profile_id: p.id, allow_external_scoped: true }),
    { compact: true });
  }
  if (p.provider === "omp" && p.work_scope === "worktree" && p.role === "worker") {
    return control("auth-wt-prof-" + p.id, "Authorize worktree profile", () =>
      host.sendOperator("objective.profiles", { default_worker_profile_id: p.id, authorize_writable_workers: true }),
    { compact: true });
  }
  return null;
}

export function renderProviderSurface(snap) {
  const { provider_runtime: runtime, provider_runs: runs = [] } = snap;
  const cards = split().gap(10);
  for (const id of ["omp", "codex", "antigravity", "claude"]) {
    if (runtime?.[id]) cards.child(providerCard(id, runtime[id], runs));
  }
  return runtime ? cards : muted("Runtime configuration unavailable. Inspect with caor doctor.");
}

export function renderProfilesSurface(host, snap) {
  const { profiles = [], objective_profiles: assigned = {} } = snap;
  const profileList = column(0);
  for (const p of profiles) {
    const active = p.id === assigned.supervisor_profile_id || p.id === assigned.default_worker_profile_id;
    const choice = profileAction(host, p, active, snap.objective);
    const status = active ? "Assigned" : !p.enabled ? "Disabled" :
      p.external_scoped_admission ? "External-scoped" : !p.admitted && !choice ? p.admission_reason || "Gated" : null;
    profileList.child(wrap().justify_between().py(10).border_b_1().border_color(theme().border)
      .child(column(4).flex_1().min_w(220).child(text(p.id, 13).font_medium())
        .child(muted([provider(p.provider), p.model, p.reasoning_effort, labelState(p.work_scope)]
          .filter(Boolean).join(" · "))))
      .child(row().child(muted(labelState(p.role))).when(Boolean(status), el => el.child(muted(status)))
        .when(Boolean(choice), el => el.child(choice))));
  }
  return profiles.length ? profileList : muted("No profiles published.");
}
