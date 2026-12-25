// Optional external Neovim integration via `herdr-nvim`'s public CLI contract.
// Never forks `herdr-nvim` and degrades gracefully when Neovim is unavailable.

const PROBE_TTL_MS = 30_000;

export function isSafeRelativePath(rel) {
  if (typeof rel !== "string") return false;
  const clean = rel.trim().replace(/^(\.\/)+/, "");
  if (!clean || clean.length > 512) return false;
  if (clean.startsWith("/") || clean.startsWith("-") || clean.includes("\0") || clean.includes("\\")) return false;
  if (/[\x00-\x1f\x7f]/.test(clean)) return false;
  const parts = clean.split("/");
  return !parts.some(p => p === ".." || p.toLowerCase() === ".git");
}

export function formatLocation(filePath, line, col) {
  if (!line || line < 1) return filePath;
  if (col && col >= 1) return `${filePath}:${line}:${col}`;
  return `${filePath}:${line}`;
}

export function buildHerdrNvimArgs({ tabId, spaceId, filePath, line, col, noFocus = false }) {
  const args = ["open"];
  if (tabId) args.push("--tab", String(tabId));
  if (spaceId) args.push("--space", String(spaceId));
  if (noFocus) args.push("--no-focus");
  args.push(formatLocation(filePath, line, col));
  return args;
}

export function resolveAttemptFilePath(snapshot, { attemptId, filePath }) {
  if (!isSafeRelativePath(filePath)) return null;
  const clean = filePath.trim().replace(/^(\.\/)+/, "");
  const run = (snapshot?.provider_runs || []).find(r => r.attempt_id === attemptId && r.worktree_path);
  const task = (snapshot?.tasks || []).find(t => t.attempt_id === attemptId && t.details?.worktree_path);
  const wt = (snapshot?.git_worktrees || []).find(w => w.attempt_id === attemptId && w.worktree_path);
  const base = run?.worktree_path || task?.details?.worktree_path || wt?.worktree_path ||
    snapshot?.git_repos?.[0]?.canonical_root || null;
  if (!base || base.startsWith("-")) return null;
  return base.replace(/\/+$/, "") + "/" + clean;
}

export class EditorBridge {
  constructor({ appHome, execFn, runFn, nowFn = () => Date.now() }) {
    this.appHome = appHome;
    this.execFn = execFn;
    this.runFn = runFn;
    this.nowFn = nowFn;
    this._cachedBin = null;
    this._checkedAt = 0;
  }

  candidateBinary() {
    if (!this.appHome) return null;
    return this.appHome.replace(/\/+$/, "") + "/mods/herdr-nvim/bin/herdr-nvim";
  }

  async probe() {
    const now = this.nowFn();
    if (this._checkedAt && now - this._checkedAt < PROBE_TTL_MS) {
      return this._cachedBin;
    }
    const bin = this.candidateBinary();
    this._checkedAt = now;
    if (!bin || !this.execFn) {
      this._cachedBin = null;
      return null;
    }
    try {
      // Always probe on the controller device (`on: null`) where Herdr App runs.
      const res = await this.execFn(bin, ["--version"], { on: null, timeout: 1500 });
      this._cachedBin = res && res.code === 0 ? bin : null;
    } catch {
      this._cachedBin = null;
    }
    return this._cachedBin;
  }

  async open({ filePath, line, col, tabId, spaceId, noFocus = false }) {
    if (!filePath || filePath.startsWith("-")) return { ok: false, mode: "none", error: "invalid file path" };
    const bin = await this.probe();
    if (bin) {
      const args = buildHerdrNvimArgs({ tabId, spaceId, filePath, line, col, noFocus });
      try {
        const res = await this.execFn(bin, args, { on: null, timeout: 3000 });
        if (res && res.code === 0) {
          return { ok: true, mode: "herdr-nvim", location: formatLocation(filePath, line, col) };
        }
      } catch {
        // Fall through to graceful fallback.
      }
    }
    if (this.runFn) {
      try {
        await this.runFn("file-editor.open", { path: filePath, line: line || 1 });
        return { ok: true, mode: "file-editor", location: formatLocation(filePath, line, col) };
      } catch {
        // Fall through to location-only fallback.
      }
    }
    return {
      ok: false,
      mode: "fallback",
      location: formatLocation(filePath, line, col),
      error: "herdr-nvim is not installed; use location manually",
    };
  }
}
