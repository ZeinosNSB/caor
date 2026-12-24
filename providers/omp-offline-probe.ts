import { existsSync, readdirSync, readFileSync, readlinkSync, writeFileSync } from "node:fs";
import { createConnection } from "node:net";
import { registerOrchestrationTools } from "./omp.ts";

export default function (pi) {
  const probe = JSON.parse(readFileSync("/fixture/bridge.json", "utf8"));
  const handlers = new Map();
  registerOrchestrationTools(pi, probe, (tool) => {
    handlers.set(tool.name, tool);
    pi.registerTool(tool);
  });
  pi.on("session_start", async () => {
    const leakedHandle = readdirSync("/proc/self/fd").some((fd) => {
      try {
        return probe.hidden.includes(readlinkSync(`/proc/self/fd/${fd}`));
      } catch (error) {
        if (error.code !== "ENOENT") throw error;
        return false;
      }
    });
    if (process.pid !== 1 || readlinkSync("/proc/self/ns/net") === probe.host_network
        || readlinkSync("/proc/self/ns/pid") === probe.host_pid
        || process.env.HOME !== "/home/agent"
        || process.env.CAOR_ISOLATION_CANARY || leakedHandle
        || probe.hidden.some((path) => existsSync(path))) {
      throw new Error("Offline provider namespace is not isolated");
    }
    let writable = false;
    try {
      writeFileSync("/work/probe", "public canary");
      writable = true;
    } catch (error) {
      if (error.code !== "EROFS" && error.code !== "EACCES") throw error;
    }
    if (writable) throw new Error("Unexpected write access to work directory");

    const deny = (op, body) => new Promise((resolve, reject) => {
      const socket = createConnection(probe.socket);
      socket.setTimeout(2000);
      socket.setEncoding("utf8");
      let data = "";
      socket.on("error", reject);
      socket.on("timeout", () => socket.destroy(new Error("Offline probe timeout")));
      socket.on("connect", () => socket.write(JSON.stringify({
        v: 1, request_id: "probe-denial", op, ...(body ? { body } : {}),
      }) + "\n"));
      socket.on("data", (chunk) => {
        data += chunk;
        if (!data.endsWith("\n")) return;
        socket.destroy();
        try { resolve(JSON.parse(data).error?.code); } catch (error) { reject(error); }
      });
    });
    if (await deny("snapshot.get") !== "DENIED_OFFLINE_TOOL") {
      throw new Error("Offline bridge allowed Operator capability");
    }
    if (probe.attempt_id && await deny("assignment.get", { attempt_id: probe.attempt_id === 1 ? 2 : 1 }) !== "NOT_FOUND") {
      throw new Error("Offline bridge allowed access to another attempt");
    }
    const result = await handlers.get("role_discover").execute("managed-offline-readiness", {});
    if (result.isError) throw new Error("Offline typed read failed");
    if (probe.attempt_id) {
      // Let the daemon finish the activation transaction before the Worker read.
      // This bounded loop retries a read on the same attempt only.
      setTimeout(async () => {
        for (let index = 0; index < 40; index++) {
          try {
            const read = await handlers.get("assignment_get").execute("managed-offline-assignment",
              { attempt_id: probe.attempt_id });
            if (!read.isError) return;
            if (read.details.receipt.code !== "NOT_FOUND") return;
            await new Promise((resolve) => setTimeout(resolve, 50));
          } catch {
            return;
          }
        }
      }, 0);
    }
    // This hook is deterministic. It never triggers a model prompt or turn.
  });
}
