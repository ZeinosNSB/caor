// Invocation-local, bounded scope evidence. Full tool replies go to OMP only.
import { createHmac, randomBytes } from "node:crypto";
import { appendFileSync, readFileSync, writeFileSync } from "node:fs";
import { registerOrchestrationTools } from "./omp.ts";

const TRACE_LIMIT = 32 * 1024;
const DIAGNOSTIC_LIMIT = TRACE_LIMIT - 4096;
const SCOPE_OPERATIONS = new Set(["supervisor.briefing", "supervisor.continuation_ack", "objective.get", "task.create", "automation.plan", "inbox.list", "assignment.get", "message.ack", "report.submit"]);
const ERROR_CODES = new Set(["DENIED_OPERATION", "SCOPE_VIOLATION", "HISTORY_MISMATCH", "STALE_ATTEMPT",
  "FORBIDDEN", "UNAUTHORIZED", "INVALID_REQUEST", "UNAVAILABLE", "CONFLICT", "NOT_FOUND"]);

export default function (pi) {
  const config = JSON.parse(readFileSync("/fixture/bridge.json", "utf8"));
  const key = randomBytes(32);
  const scopeRecorded = new Set<string>();
  let traceBytes = 0;
  const tag = (value) => typeof value === "string" && value.length > 0
    ? createHmac("sha256", key).update(value).digest("hex") : undefined;
  registerOrchestrationTools(pi, config, (tool) => {
    const execute = tool.execute;
    const op = tool.label;
    tool.execute = async (...args) => {
      const result = await execute(...args);
      const { request, receipt, result: diagnostic } = result.details ?? {};
      const requestTag = tag(request?.request_id);
      const receiptTag = tag(receipt?.request_id);
      const firstScopeReceipt = SCOPE_OPERATIONS.has(op) && !scopeRecorded.has(op) &&
        receipt?.ok === true && requestTag !== undefined && requestTag === receiptTag;
      const details: Record<string, unknown> = {};
      if (request && receipt) {
        details.request = { op, request_id: requestTag };
        details.receipt = { request_id: receiptTag, ok: receipt.ok === true,
          code: ERROR_CODES.has(receipt.code) ? receipt.code : undefined };
      }
      const exitCode = diagnostic?.exit_code;
      if (op === "worktree.test" && Number.isSafeInteger(exitCode) && exitCode >= -1 && exitCode <= 255) {
        details.result = { exit_code: exitCode };
      }
      const line = JSON.stringify({ schema: 2, op, details, isError: result.isError === true }) + "\n";
      const bytes = Buffer.byteLength(line);
      // Reserve space for the first correlated success per scope operation.
      if (traceBytes + bytes <= (firstScopeReceipt ? TRACE_LIMIT : DIAGNOSTIC_LIMIT)) {
        appendFileSync("/home/worker/tool-trace.jsonl", line, { mode: 0o600 });
        traceBytes += bytes;
        if (firstScopeReceipt) scopeRecorded.add(op);
      }
      return result;
    };
    pi.registerTool(tool);
  });
  pi.on("session_start", () => {
    const actual = pi.getActiveTools();
    if (actual.length !== config.tools.length || config.tools.some(({ name }) => !actual.includes(name))) {
      throw new Error("OMP activated an unexpected tool set");
    }
    writeFileSync("/home/worker/extension-ready.json", JSON.stringify(actual));
  });
}
