#!/usr/bin/env bun
/** Production bounded OMP inference relay. Credentials stay in this host process and never enter bwrap. */

import { closeSync, constants, existsSync, fstatSync, fsyncSync, ftruncateSync, lstatSync, openSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { dlopen } from "bun:ffi";
import { createServer, request as httpRequest } from "node:http";
import { request as httpsRequest } from "node:https";

const [configPath] = Bun.argv.slice(2);
if (!configPath) {
  throw new Error("usage: omp_relay.ts <relay-config.json>");
}

const cfg = JSON.parse(readFileSync(configPath, "utf8"));
const mode: string = cfg.mode; // "managed_offline" | "authenticated"
const routeName: string = cfg.route || "9router";
const modelName: string = cfg.model || "default";
const socketPath: string = cfg.socket_path;
const auditPath: string = cfg.audit_path;
const budgetPath: string = cfg.budget_path;
const maxPerRun: number = cfg.max_requests_per_run;
const maxTotal: number = cfg.max_requests_total;
const timeoutMs: number = (cfg.request_timeout_secs || 50) * 1000;
const maxTokens: number = cfg.max_output_tokens || 768;
const bodyLimit = 128 * 1024;
const upstreamLimit = 1024 * 1024;
const maxConcurrent = 4;
let inFlight = 0;

if (!["managed_offline", "authenticated"].includes(mode)) {
  throw new Error(`unsupported relay mode: ${mode}`);
}

let credential = "";
let target: URL | undefined;
if (mode === "authenticated") {
  if (!cfg.models_yml || !cfg.yaml_module || typeof cfg.upstream_model !== "string" || !cfg.upstream_model) {
    throw new Error("authenticated mode requires a resolved model and host route configuration");
  }
  const { parse } = await import(cfg.yaml_module);
  let provider;
  try {
    provider = parse(await Bun.file(cfg.models_yml).text())?.providers?.[routeName];
  } catch {
    throw new Error("Cannot load OMP route configuration");
  }
  credential = String(provider?.apiKey ?? "");
  target = URL.parse(String(provider?.baseUrl ?? "")) ?? undefined;
  if (!credential || !target || target.protocol !== "https:") {
    throw new Error(`missing HTTPS configuration for route '${routeName}'`);
  }
  target.pathname = "/v1/chat/completions";
  if (cfg.expected_upstream_url != null) {
    const expected = URL.parse(cfg.expected_upstream_url);
    if (!expected || expected.protocol !== "https:" || expected.username || expected.password ||
        expected.search || expected.hash || target.href !== expected.href) {
      throw new Error("OMP route does not match the approved upstream URL");
    }
  }
}

const audit = {
  mode,
  route: routeName,
  model: modelName,
  accepted: 0,
  https_post_attempts: 0,
  rejected_budget: 0,
  statuses: [] as number[],
  forwards: [] as ForwardEvidence[],
};

type ForwardFailure = "deadline" | "response_limit" | "incomplete_response" | "transport_error";
type ForwardEvidence =
  | { outcome: "pending" }
  | { outcome: "upstream_http"; status: number }
  | { outcome: "relay_failure"; reason: ForwardFailure };

class ForwardError extends Error {
  constructor(readonly reason: ForwardFailure) {
    super(reason);
  }
}

function saveJson(path: string, data: unknown) {
  const tmp = `${path}.tmp`;
  writeFileSync(tmp, JSON.stringify(data));
  renameSync(tmp, path);
}

// Multiple trusted host relays share this counter. Lock its stable
// companion, as the counter itself is atomically replaced on each write.
const { symbols: { flock } } = dlopen("libc.so.6", {
  flock: { args: ["i32", "i32"], returns: "i32" },
});
const lockExclusive = 2; // Linux LOCK_EX
const unlock = 8; // Linux LOCK_UN

const lockPath = `${budgetPath}.lock`;
const openLock = () => openSync(lockPath,
  constants.O_WRONLY | constants.O_CREAT | constants.O_NOFOLLOW | constants.O_NONBLOCK, 0o600);
const automatic = cfg.automatic_budget_floor != null;
let floor = cfg.automatic_budget_floor ?? 0;
if (!Number.isSafeInteger(floor) || floor < 0) throw new Error("invalid automatic budget floor");
// Keep the original inode open for the lifetime of the automatic relay. All
// peers serialize on this same inode even as they replace the JSON ledger.
const pinnedLock = automatic ? openLock() : undefined;

function syncBudgetDirectory() {
  const dir = openSync(dirname(budgetPath), constants.O_RDONLY | constants.O_DIRECTORY);
  try {
    fsyncSync(dir);
  } finally {
    closeSync(dir);
  }
}

function claimGlobalBudget(snapshot = false): boolean {
  const lock = pinnedLock ?? openLock();
  try {
    if (flock(lock, lockExclusive) !== 0) throw new Error("budget lock unavailable");
    const state = existsSync(budgetPath)
      ? JSON.parse(readFileSync(budgetPath, "utf8"))
      : { total_posts: 0 };
    if (!Number.isSafeInteger(state.total_posts) || state.total_posts < 0) {
      throw new Error("invalid relay budget state");
    }
    if (automatic) {
      const held = fstatSync(lock, { bigint: true });
      const current = lstatSync(lockPath, { bigint: true, throwIfNoEntry: false });
      if (!held.isFile() || held.nlink !== 1n || !current ||
          current.dev !== held.dev || current.ino !== held.ino) return false;
      // Automatic limits are at most 256. Store the high-water mark as the
      // lock file length, one byte per reservation. Persist it BEFORE the
      // JSON replacement. A crash in between leaves a higher marker and
      // requires reconciliation instead of silently reusing the slot.
      floor = Math.max(floor, Number(held.size));
      if (state.total_posts < floor) return false;
      floor = Math.min(maxTotal, state.total_posts + (snapshot ? 0 : 1));
      if (floor > held.size) {
        ftruncateSync(lock, floor);
        fsyncSync(lock);
      }
      if (snapshot) return true;
    }
    if (state.total_posts >= maxTotal) return false;
    state.total_posts += 1;
    const tmp = `${budgetPath}.tmp`;
    const fd = openSync(tmp, constants.O_WRONLY | constants.O_CREAT | constants.O_TRUNC | constants.O_NOFOLLOW, 0o600);
    try {
      writeFileSync(fd, JSON.stringify(state));
      fsyncSync(fd);
    } finally {
      closeSync(fd);
    }
    renameSync(tmp, budgetPath);
    syncBudgetDirectory();
    return true;
  } finally {
    if (pinnedLock === undefined) closeSync(lock);
    else if (flock(lock, unlock) !== 0) throw new Error("budget unlock failed");
  }
}

// Observe any previous shared usage before announcing readiness. A lower
// ledger remains blocked until the persisted count is restored.
if (automatic) {
  syncBudgetDirectory(); // Make a newly created lock inode durable before the first reservation.
  claimGlobalBudget(true);
}

function forwardUpstream(payload: string): Promise<{ status: number; text: string }> {
  return new Promise((resolve, reject) => {
    const offline = mode === "managed_offline";
    const request = offline ? httpRequest : httpsRequest;
    const req = request(
      offline ? "http://localhost/v1/chat/completions" : target!,
      {
        ...(offline ? { socketPath: cfg.mock_relay_socket } : {}),
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          ...(offline ? {} : { Authorization: `Bearer ${credential}` }),
          "Content-Length": Buffer.byteLength(payload),
        },
      },
      (res) => {
        const chunks: Buffer[] = [];
        let bytes = 0;
        const incomplete = () => reject(new ForwardError("incomplete_response"));
        res.on("error", incomplete);
        res.on("close", () => {
          if (!res.complete) incomplete();
        });
        res.on("data", (chunk: Buffer) => {
          bytes += chunk.length;
          if (bytes > upstreamLimit) {
            reject(new ForwardError("response_limit"));
            req.destroy();
            return;
          }
          chunks.push(chunk);
        });
        res.on("end", () => {
          if (!res.complete || res.statusCode === undefined) {
            incomplete();
            return;
          }
          resolve({ status: res.statusCode, text: Buffer.concat(chunks).toString() });
        });
      },
    );
    const deadline = setTimeout(() => {
      reject(new ForwardError("deadline"));
      req.destroy();
    }, timeoutMs);
    req.on("close", () => clearTimeout(deadline));
    req.on("error", reject);
    req.end(payload);
  });
}

function mockCompletion(messages: any[]): string {
  const toolMsgs = messages.filter((m) => m.role === "tool");
  const step = toolMsgs.length;
  const callId = (n: number) => `call_prod_mock_${audit.accepted}_${n}`;
  const parsed = toolMsgs.map((m) => {
    try { return JSON.parse(m.content); } catch { return m.content; }
  });
  let choice: unknown;
  if (step === 0) {
    choice = { role: "assistant", tool_calls: [{ index: 0, id: callId(0), type: "function", function: { name: "e1_worker_inbox", arguments: JSON.stringify({ after_seq: 0, limit: 1 }) } }] };
  } else if (step === 1) {
    const attemptId = parsed[0]?.result?.items?.[0]?.attempt_id ?? 1;
    choice = { role: "assistant", tool_calls: [{ index: 0, id: callId(1), type: "function", function: { name: "e1_assignment_read", arguments: JSON.stringify({ attempt_id: attemptId }) } }] };
  } else if (step === 2) {
    const messageId = parsed[0]?.result?.items?.[0]?.message_id ?? 1;
    choice = { role: "assistant", tool_calls: [{ index: 0, id: callId(2), type: "function", function: { name: "e1_assignment_ack", arguments: JSON.stringify({ message_id: messageId }) } }] };
  } else if (step === 3) {
    const assign = parsed[1]?.result ?? {};
    choice = { role: "assistant", tool_calls: [{ index: 0, id: callId(3), type: "function", function: { name: "e1_report_submit", arguments: JSON.stringify({ attempt_id: assign.attempt_id, task_id: assign.task_id, task_rev: assign.task_rev, kind: "final", summary: "Offline production runtime report verified." }) } }] };
  } else {
    choice = { role: "assistant", content: "Completed assigned task." };
  }
  const id = `chatcmpl-prod-${audit.accepted}`;
  return (
    `data: ${JSON.stringify({ id, object: "chat.completion.chunk", choices: [{ index: 0, delta: choice, finish_reason: null }] })}\n\n` +
    `data: ${JSON.stringify({ id, object: "chat.completion.chunk", choices: [{ index: 0, delta: {}, finish_reason: step <= 3 ? "tool_calls" : "stop" }] })}\n\n` +
    `data: [DONE]\n\n`
  );
}

const server = createServer(async (req, res) => {
  if (req.method !== "POST" || req.url !== "/v1/chat/completions") {
    res.writeHead(404).end();
    return;
  }
  if (inFlight >= maxConcurrent) {
    res.writeHead(503, { Connection: "close" }).end();
    return;
  }
  inFlight += 1;
  try {
    await handleCompletion(req, res);
  } catch {
    if (!res.headersSent) res.writeHead(400, { Connection: "close" });
    res.end();
  } finally {
    inFlight -= 1;
  }
});

async function handleCompletion(
  req: import("node:http").IncomingMessage,
  res: import("node:http").ServerResponse,
) {
  const chunks: Buffer[] = [];
  let bytes = 0;
  // Bound body time independently of incoming progress.
  const deadline = setTimeout(() => req.destroy(), timeoutMs);
  try {
    for await (const chunk of req) {
      bytes += chunk.length;
      if (bytes > bodyLimit) {
        res.writeHead(413, { Connection: "close" }).end();
        return;
      }
      chunks.push(chunk);
    }
  } finally {
    clearTimeout(deadline);
  }
  const input = JSON.parse(Buffer.concat(chunks).toString());
  if (!Array.isArray(input?.messages) ||
      (input.tools !== undefined && !Array.isArray(input.tools)) ||
      (cfg.upstream_model !== undefined && input.model !== cfg.upstream_model)) {
    res.writeHead(400).end();
    return;
  }

  // No await between checking the per-invocation budget and reserving
  // the accepted request. Concurrent bodies cannot all observe one slot.
  if (audit.accepted >= maxPerRun || !claimGlobalBudget()) {
    audit.rejected_budget += 1;
    saveJson(auditPath, audit);
    res.writeHead(409, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: { message: "inference budget exhausted" } }));
    return;
  }
  audit.accepted += 1;

  if (mode === "managed_offline" && !cfg.mock_relay_socket) {
    const text = mockCompletion(input.messages ?? []);
    audit.statuses.push(200);
    saveJson(auditPath, audit);
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    res.end(text);
    return;
  }

  const upstreamModel = cfg.upstream_model;
  const payload = JSON.stringify({
    model: upstreamModel,
    stream: true,
    max_tokens: maxTokens,
    messages: input.messages ?? [],
    tools: input.tools ?? [],
  });
  // Index by forward attempt, even when concurrent responses finish out of order.
  const forwardIndex = audit.forwards.length;
  if (mode === "authenticated") audit.https_post_attempts++;
  audit.forwards.push({ outcome: "pending" });
  saveJson(auditPath, audit);
  let result;
  try {
    result = await forwardUpstream(payload);
  } catch (error) {
    const reason = error instanceof ForwardError ? error.reason : "transport_error";
    audit.forwards[forwardIndex] = { outcome: "relay_failure", reason };
    audit.statuses.push(502);
    saveJson(auditPath, audit);
    res.writeHead(502, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: { message: "upstream unavailable" } }));
    return;
  }
  audit.forwards[forwardIndex] = { outcome: "upstream_http", status: result.status };
  audit.statuses.push(result.status);
  saveJson(auditPath, audit);
  if (result.status !== 200) {
    res.writeHead(result.status, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ error: { message: `upstream ${result.status}` } }));
    return;
  }
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  res.end(result.text);
}

server.maxConnections = 16;
server.headersTimeout = 10_000;
server.keepAliveTimeout = 1_000;
saveJson(auditPath, audit);
server.listen(socketPath, () => {
  console.log(JSON.stringify({ omp_relay_ready: true, mode, route: routeName, model: modelName }));
});
