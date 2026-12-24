import { div, image, svg } from "gpui-kit";
import { theme } from "herdr";

export function icon(name, color = theme().muted, size = 16) {
  return svg("mods/caor-workspace/icons/" + name + ".svg").size(size).flex_none().text_color(color);
}

export function brandLogo(name, size = 18) {
  return image("mods/caor-workspace/icons/" + name + ".svg").size(size).flex_none();
}

export function brandLogoBox(name, size = 34, logoSize = 20) {
  const t = theme();
  return div().size(size).flex_none().rounded(10).bg(t.surface)
    .border_1().border_color(t.border)
    .flex().items_center().justify_center()
    .child(brandLogo(name, logoSize));
}

export function providerIcon(id) {
  if (id === "omp") return "provider-omp";
  if (id === "codex") return "provider-codex";
  if (id === "antigravity") return "provider-antigravity";
  return "plug";
}

export function roleIcon(aliasOrName) {
  const key = String(aliasOrName || "").trim().toLowerCase();
  const known = ["general", "planner", "architect", "researcher", "coder", "designer", "debugger", "reviewer", "verifier", "judge"];
  if (known.includes(key)) return "role-" + key;
  if (key.includes("implement")) return "role-coder";
  if (key.includes("review")) return "role-reviewer";
  if (key.includes("verif") || key.includes("qa")) return "role-verifier";
  if (key.includes("judge") || key.includes("typesafe")) return "role-judge";
  if (key.includes("plan")) return "role-planner";
  if (key.includes("arch")) return "role-architect";
  if (key.includes("research")) return "role-researcher";
  if (key.includes("design") || key.includes("front")) return "role-designer";
  if (key.includes("debug")) return "role-debugger";
  if (key === "supervisor") return "spark";
  return "role-general";
}

export function iconBox(name, color = theme().accent, size = 34, iconSize = 18) {
  const t = theme();
  return div().size(size).flex_none().rounded(10).bg(t.selected)
    .border_1().border_color(t.border)
    .flex().items_center().justify_center()
    .child(icon(name, color, iconSize));
}

export function chip(label, { glyph, color, bg } = {}) {
  const t = theme();
  const fg = color || t.muted;
  return div().flex_none().flex().items_center().gap(5).px(8).py(3)
    .rounded_full().border_1().border_color(t.border)
    .bg(bg || t.canvas).text_color(fg).text_size(11).font_medium()
    .when(Boolean(glyph), el => el.child(icon(glyph, fg, 12)))
    .child(String(label ?? ""));
}

export function metricTile(label, value, { sub, glyph, percent, color } = {}) {
  const t = theme();
  const accent = color || t.accent;
  const tile = column(6).flex_1().min_w(138).p(12).bg(t.canvas)
    .rounded(12).border_1().border_color(t.border)
    .child(row(6).justify_between()
      .child(text(label, 11).text_color(t.muted).font_medium())
      .when(Boolean(glyph), el => el.child(icon(glyph, t.muted, 13))))
    .child(text(value, 18).font_semibold());
  if (typeof percent === "number" && Number.isFinite(percent)) {
    const clamped = Math.max(0, Math.min(100, Math.round(percent * 100)));
    tile.child(div().w_full().h(4).rounded_full().bg(t.surface).overflow_hidden()
      .child(div().h_full().w(clamped + "%").bg(accent).rounded_full()));
  }
  if (sub) tile.child(muted(sub));
  return tile;
}

export function workflowStepper(steps) {
  const t = theme();
  const container = row(6).flex_wrap().w_full();
  for (let i = 0; i < steps.length; i++) {
    const step = steps[i];
    const done = step.status === "done";
    const active = step.status === "active";
    const tone = done ? (t.done || t.accent) : active ? t.accent : t.muted;
    const node = row(6).px(10).py(6).rounded_full().border_1()
      .border_color(active || done ? tone : t.border)
      .bg(active ? t.selected : t.canvas)
      .child(div().size(6).rounded_full().bg(tone))
      .when(Boolean(step.glyph), el => el.child(icon(step.glyph, tone, 12)))
      .child(text(step.label, 11).font_semibold().text_color(active || done ? t.foreground : t.muted));
    container.child(node);
    if (i < steps.length - 1) {
      container.child(icon("chevron-right", t.muted, 13));
    }
  }
  return container;
}

export function pressable(id, label, act) {
  const activate = async (_, cx) => {
    await act();
    cx.notify();
  };
  return div().id(id).role("button").accessibility_label(label).tab_index(0).cursor_pointer()
    .on_click(activate).on_key_down((ev, cx) => {
      if (!["enter", "space"].includes(ev.keystroke)) return;
      cx.stop_propagation();
      activate(ev, cx);
    });
}

export function control(id, label, act, { selected = false, primary = false, compact = false, accessible = label, glyph } = {}) {
  const t = theme();
  return pressable(id, accessible, act).flex().items_center().justify_center().flex_none()
    .h(compact ? 28 : 34).gap(6).px(compact ? 9 : 13).rounded_full().border_1()
    .border_color(primary || selected ? t.accent : t.border)
    .bg(primary ? t.solid : selected ? t.selected : t.surface)
    .text_color(primary ? t.solid_foreground : t.foreground).text_size(13).font_semibold()
    .hover(el => primary ? el.border_color(t.foreground) : el.bg(t.hover))
    .focus(el => el.border_color(t.foreground))
    .when(Boolean(glyph), el => el.child(icon(glyph, primary ? t.solid_foreground : t.accent, 15)))
    .child(label);
}

export function railItem(id, label, act, { selected = false, count, trailing, glyph } = {}) {
  const t = theme();
  return pressable(id, label, act).flex().items_center().w_full().min_w(0).h(36).gap(8)
    .px(10).rounded_md().border_l_2().border_color(selected ? t.accent : t.chrome)
    .bg(selected ? t.selected : t.chrome)
    .text_color(selected ? t.foreground : t.muted)
    .hover(el => el.bg(t.hover).text_color(t.foreground))
    .focus(el => el.bg(t.hover).border_color(t.accent))
    .when(Boolean(glyph), el => el.child(icon(glyph, selected ? t.accent : t.muted)))
    .child(div().min_w(0).flex_1().truncate().text_size(13).font_medium().child(label))
    .when(count > 0, el => el.child(div().flex_none().px(5).py(2).rounded_sm().bg(t.surface)
      .text_color(t.foreground).text_size(11).child(String(count))))
    .when(Boolean(trailing), el => el.child(muted(trailing)));
}

export function labelState(value) {
  return value ? String(value).replaceAll("_", " ").replace(/^./, c => c.toUpperCase()) : "";
}

export function stateColor(value, colors) {
  if (["verified", "accepted", "applied", "passed", "completed", "judged", "winner_selected"].includes(value)) return colors.done || colors.accent;
  if (["running", "active", "open"].includes(value)) return colors.working || colors.accent;
  if (["failed", "rejected", "denied"].includes(value)) return colors.ansi1;
  if (["blocked", "uncertain", "unresolved", "pending", "ready_for_review", "cancel_requested", "inconclusive", "recovery_hold", "stale_projection", "needs_supervisor", "abstained", "provider_unavailable", "provider_error"].includes(value))
    return colors.blocked;
  if (["ready", "connected"].includes(value))
    return colors.accent;
  return colors.muted;
}

export function stateMark(value, colors, ring = false) {
  const color = stateColor(value, colors);
  const mark = div().flex_none().size(ring ? 8 : 5).rounded_full();
  return ring ? mark.border_1().border_color(color) : mark.bg(color);
}

export function stateLabel(value, colors) {
  const color = stateColor(value, colors);
  return div().flex_none().flex().items_center().gap(5).px(8).py(2)
    .rounded_full().border_1().border_color(colors.border).bg(colors.canvas)
    .text_size(11).font_medium().text_color(colors.foreground)
    .child(stateMark(value, colors)).child(labelState(value));
}

export const providers = { codex: "Codex", omp: "Oh My Pi", antigravity: "Antigravity" };
export const title = value => div().min_w(0).whitespace_normal().text_size(24).line_height("32px").font_semibold().child(value);
export const column = (gap = 12) => div().flex().flex_col().min_w(0).gap(gap);
export const row = (gap = 8) => div().flex().items_center().min_w(0).gap(gap);
export const text = (value, size = 13) => div().min_w(0).whitespace_normal().text_size(size).child(String(value ?? ""));
export const muted = value => text(value, 12).text_color(theme().muted);
export const field = (name, value) => column(3).child(muted(name)).child(text(value ?? "Unavailable"));
export const short = value => typeof value === "string" ? value.slice(0, 12) : "—";
export const taskTitle = t => t?.details?.brief || (t ? "Task #" + t.task_id : "Task");
export const provider = id => providers[id] || id || "Provider unavailable";
export const state = value => stateLabel(value, theme());
export const sectionTitle = (label, trailing) => row().justify_between()
  .child(text(label, 14).font_semibold()).when(Boolean(trailing), el => el.child(trailing));
export const sheet = (gap = 12) => column(gap).p(16).bg(theme().surface)
  .border_1().border_color(theme().border).rounded(14);
export const sectionRule = () => div().w_full().h(1).flex_none().bg(theme().border);
export const kicker = value => text(value, 11).text_color(theme().muted).font_semibold();
export const panel = (gap = 12) => column(gap).p(16).bg(theme().surface)
  .border_1().border_color(theme().border).rounded(14);
export const well = (gap = 6) => column(gap).p(10).bg(theme().chrome)
  .border_1().border_color(theme().border).rounded(14);
export const split = () => div().min_w(0).flex().flex_wrap().items_start().gap(16);
export const codeText = value => text(value, 12).font_family("monospace");
export const wrap = () => row().flex_wrap();
export const pageHeader = (name, sub, actions) => row().justify_between().flex_wrap()
  .child(column(4).child(title(name)).when(Boolean(sub), el => el.child(muted(sub))))
  .when(Boolean(actions), el => el.child(actions));
export const empty = (name, detail) => column(5).py(20)
  .child(text(name, 15).font_semibold()).child(muted(detail));

export function action(host, id, label, fn, options) {
  const s = host.snapshot;
  if (s?.restore_quarantined || (s?.operator_ingress_held && !host.bridgeConfigured)) return div();
  return control(id, label, () => host.dispatchUi(fn), options);
}

export function targetAction(host, target, op, label, options) {
  const selection = host.selection;
  return action(host, op, label, () => host.act(selection, target, op), options);
}

export function selectable(id, label, hint, status, select, active = false, { glyph, logo } = {}) {
  const t = theme();
  return pressable(id, label, select).flex().items_center().min_w(0).gap(10)
    .px(11).py(9).rounded(10).border_1()
    .border_color(active ? t.input : "#00000000")
    .when(active, el => el.bg(t.selected))
    .hover(el => el.bg(t.hover)).focus(el => el.bg(t.hover).border_color(t.accent))
    .when(Boolean(logo), el => el.child(brandLogo(logo, 18)))
    .when(!logo && Boolean(glyph), el => el.child(icon(glyph, active ? t.accent : t.muted, 16)))
    .child(column(3).flex_1().child(div().min_w(0).truncate().text_size(13).font_medium().child(label))
      .when(Boolean(hint), el => el.child(div().min_w(0).truncate().text_size(11).text_color(t.muted).child(hint))))
    .when(Boolean(status), el => el.child(state(status).flex_none()));
}
