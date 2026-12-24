import { createConnection } from "node:net";
import { readdirSync, readFileSync, realpathSync, statSync } from "node:fs";
import { resolve } from "node:path";

function callTool(socketPath, request, timeoutMs = 8000) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (reply) => {
      if (settled) return;
      settled = true;
      resolve(reply);
    };
    const failReply = (code, err) => finish({
      v: 1,
      request_id: request.request_id,
      ok: false,
      error: { code, message: String(err instanceof Error ? err.message : err) },
    });
    const socket = createConnection(socketPath);
    let buffer = "";
    let bytes = 0;
    socket.setEncoding("utf8");
    socket.setTimeout(timeoutMs);
    socket.on("error", (err) => failReply("TRANSPORT_ERROR", err));
    socket.on("timeout", () => {
      socket.destroy();
      failReply("TOOL_TIMEOUT", `Tool request ${request.op} timed out after ${timeoutMs}ms`);
    });
    socket.on("end", () => failReply("TRANSPORT_ERROR", "Engine closed before returning a receipt"));
    socket.on("connect", () => socket.write(JSON.stringify(request) + "\n"));
    socket.on("data", (chunk) => {
      bytes += Buffer.byteLength(chunk);
      if (bytes > 1024 * 1024) {
        socket.destroy();
        failReply("TRANSPORT_ERROR", "Engine receipt exceeds the response limit");
        return;
      }
      buffer += chunk;
      if (!buffer.endsWith("\n")) return;
      socket.destroy();
      try {
        const reply = JSON.parse(buffer);
        if (reply.v !== 1 || reply.request_id !== request.request_id || typeof reply.ok !== "boolean") {
          throw new Error("Invalid engine receipt");
        }
        finish(reply);
      } catch (error) {
        failReply("TRANSPORT_ERROR", error);
      }
    });
  });
}

export function registerOrchestrationTools(pi, { socket, tools }, register = (tool) => pi.registerTool(tool)) {
  if (typeof socket !== "string" || !socket.startsWith("/") || !Array.isArray(tools) || tools.length === 0) {
    throw new Error("Invalid invocation-local OMP bridge configuration");
  }
  const int = pi.zod.number().int().positive().max(Number.MAX_SAFE_INTEGER);
  const text = pi.zod.string().min(1).max(2048);
  const attempt = { attempt_id: int };
  const task = { task_id: int, task_rev: int };
  const key = pi.zod.string().regex(/^[A-Za-z0-9._-]{1,64}$/);
  const strict = (fields) => pi.zod.object(fields).strict();
  const reviewer = tools.some(({ op }) => op === "candidate.inspect");
  const dependencyKind = pi.zod.enum(["reported", "candidate_verified"]).optional();
  const planRevise = strict({
    task_id: int,
    expected_revision: int,
    kind: pi.zod.enum(["rework", "runtime_retry"]).optional(),
    source_report_id: int.optional(),
    source_candidate_oid: pi.zod.string().regex(/^[0-9a-f]{40}([0-9a-f]{24})?$/).optional(),
  });
  const planTask = strict({
    key, brief: text, criterion: text, worker_profile_id: key,
    scope: pi.zod.union([
      strict({ kind: pi.zod.literal("read_only") }),
      strict({ kind: pi.zod.literal("worktree"), paths: pi.zod.array(text).min(1).max(64) }),
    ]),
    role: pi.zod.union([
      strict({ kind: pi.zod.literal("preset"), id: key, revision: int }),
      strict({ kind: pi.zod.literal("task"), name: text, instructions: text }),
    ]),
    dependencies: pi.zod.array(pi.zod.union([strict({ key, kind: dependencyKind }), strict({ ...task, kind: dependencyKind })])).max(19),
    revise: planRevise.optional(),
  });
  const definition = {
    "intervention.ask": ["Ask the Operator for a choice. Supply attempt_id only as Worker. This cannot grant permissions.", "write", {
      attempt_id: int.optional(), question: text,
      choices: pi.zod.array(pi.zod.object({ id: pi.zod.string().regex(/^[A-Za-z0-9._-]{1,64}$/), text })).min(2).max(8),
    }],
    "supervisor.briefing": ["Read durable context, pending feedback and the current continuation claim", "read"],
    "supervisor.continuation_ack": ["Acknowledge the exact briefing claim and watermark", "write", {
      continuation_id: int, through_event_seq: int,
    }],
    "objective.get": ["Read the current objective and success criterion", "read"],
    "objective.propose_completion": ["Propose a synthesis for operator review with final report references", "write", {
      summary: text, report_ids: pi.zod.array(int).min(1).max(20),
    }],
    "worker_role.list": ["Search for a specialization by passing section roles and a case-insensitive name or ID query. Without a query, browse role summaries, approved Worker profiles and permitted worktree paths. To continue a page, pass its section, the same query if used, and the cursor from next, including an empty cursor.", "read", {
      section: pi.zod.enum(["roles", "worker_profiles", "write_scopes"]).optional(),
      after: pi.zod.string().regex(/^[A-Za-z0-9._-]{0,64}$/).optional(),
      query: pi.zod.string().min(1).max(128).optional(),
    }],
    "automation.plan": ["Submit a scoped plan atomically. Write a concrete objective and deliverables in each task brief and give a separate acceptance criterion.", "write", {
      tasks: pi.zod.array(planTask).min(1).max(20),
    }],
    "role.discover": ["List roles and their capabilities", "read"],
    "task.create": ["Create a read-only task for the current objective", "write", { brief: text, criterion: text }],
    "task.assign": ["Assign the exact task revision asynchronously", "write", {
      ...task, role: pi.zod.literal("reader"), provider: pi.zod.enum(["omp", "codex", "antigravity"]).optional(),
    }],
    "inbox.list": ["Read your scoped inbox. Supply a cursor and page size", "read", {
      after_seq: pi.zod.number().int().nonnegative().max(Number.MAX_SAFE_INTEGER), limit: int.max(40),
    }],
    "assignment.get": ["Read the assignment identified by an inbox item", "read", attempt],
    "message.ack": ["Explicitly acknowledge delivery of an inbox message", "write", { message_id: int }],
    "candidate.inspect": ["Read a page of the verified diff. Use your reviewer attempt_id and repeat the same optional path with each cursor.", "read", {
      ...attempt, path: text.optional(), cursor: pi.zod.string().min(1).max(128).optional(),
    }],
    "report.submit": ["Submit a structured report for the exact assignment", "write", {
      ...attempt, ...task, kind: pi.zod.enum(["progress", "blocked", "final"]), summary: text,
      ...(reviewer ? { review_verdict: pi.zod.enum(["pass", "changes_requested", "blocked"]).optional() } : {}),
      output: pi.zod.record(pi.zod.any()).optional(),
    }],
    "judge.evaluate": ["Evaluate evidence, compare candidates, or resolve conflicts via TypeSafe judgment", "read", {
      mode: pi.zod.enum(["evaluate_evidence", "compare_candidates", "resolve_conflict"]),
      state: pi.zod.string().min(1).max(32768),
      criteria: pi.zod.array(strict({
        id: key,
        instructions: text,
        rubric: pi.zod.array(text).min(2).max(10),
      })).max(8).optional(),
      candidates: pi.zod.array(strict({
        id: key,
        description: text,
      })).max(8).optional(),
      abstain_threshold: pi.zod.number().min(0).max(1).optional(),
    }],
    "result.get": ["Inspect reports for an attempt", "read", attempt],
    "delegation.get": ["Inspect the delegation relationship and final report reference", "read", attempt],
    "task.follow_up": ["Request one correction to the exact original final report", "write", {
      source_attempt_id: int, source_report_id: int, brief: text, criterion: text, reason: text,
    }],
    "repo.read": ["Read a file or list a directory inside /work (read-only)", "read", {
      path: pi.zod.string().min(1).max(256),
    }],
    "worktree.write": ["Write a file inside your assigned writable worktree scope", "write", {
      path: pi.zod.string().min(1).max(256),
      content: pi.zod.string().max(16384),
    }],
    "worktree.test": ["Run unit tests inside your assigned worktree", "read", {
      test_argv: pi.zod.array(pi.zod.string().min(1).max(128)).min(1).max(12),
    }],
    "git.candidate_commit": ["Seal your scoped changes as a candidate commit", "write", {
      attempt_id: int,
      message: text,
    }],
  };
  const names = new Set();
  for (const { op, name } of tools) {
    if (!Object.hasOwn(definition, op) || typeof name !== "string" || !/^[a-z][a-z0-9_]*$/.test(name)
        || names.has(name)) throw new Error("Invalid OMP tool profile");
    names.add(name);
    const [description, approval, fields] = definition[op];
    const parameters = pi.zod.object(fields ?? {}).strict();
    register({
      name, label: op, description, approval, loadMode: "essential", parameters,
      async execute(callId, input) {
        verifyActiveTools();
        const body = parameters.parse(input);
        if (op === "repo.read") {
          const workRoot = realpathSync("/work");
          const rel = body.path === "." ? "" : body.path.replace(/^\/+/, "");
          if (body.path.startsWith("/") || rel.split("/").includes("..")) {
            throw new Error("Path must stay within /work");
          }
          const target = realpathSync(resolve(workRoot, rel));
          if (target !== workRoot && !target.startsWith(workRoot + "/")) {
            throw new Error("Resolved path escapes /work");
          }
          const st = statSync(target);
          const content = st.isDirectory()
            ? JSON.stringify({ path: body.path, entries: readdirSync(target).sort() })
            : readFileSync(target, "utf8").slice(0, 16384);
          const record = { op, path: body.path, bytes: Buffer.byteLength(content) };
          return { content: [{ type: "text", text: content }], details: record, isError: false };
        }
        const request = { v: 1, request_id: callId, op, ...(fields ? { body } : {}) };
        const timeoutMs = op === "worktree.test" ? 25000 : 8000;
        const reply = await callTool(socket, request, timeoutMs);
        const record = {
          request,
          receipt: { request_id: reply.request_id, ok: reply.ok, code: reply.error?.code },
          result: reply.result,
          error: reply.error,
        };
        return { content: [{ type: "text", text: JSON.stringify(record) }], details: record, isError: !reply.ok };
      },
    });
  }
  function verifyActiveTools() {
    const active = pi.getActiveTools();
    if (active.length !== names.size || active.some((name) => !names.has(name))) {
      throw new Error("OMP activated an unexpected tool set");
    }
  }
  pi.on("session_start", verifyActiveTools);
}

export default function (pi) {
  const config = JSON.parse(readFileSync(new URL("./bridge.json", import.meta.url), "utf8"));
  registerOrchestrationTools(pi, config);
}
