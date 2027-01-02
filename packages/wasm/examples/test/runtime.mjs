import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";

/** Starts workerd on ports of its own choice, which it reports on descriptor 3. */
export function serve(workerd, config) {
  return spawn(workerd, ["serve", "--inspector-addr", "127.0.0.1:0", "--control-fd", "3", config], { stdio: ["ignore", "pipe", "pipe", "pipe"] });
}

/** Which port one control line reports, or `null` for a line that workerd would not write. */
function reported(line) {
  let message;
  try { message = JSON.parse(line); } catch { return null; }
  const { event, socket, port } = message ?? {};
  const name = event === "listen-inspector" ? "inspector" : event === "listen" && socket === "http" ? "http" : null;
  return name && Number.isInteger(port) && port > 0 && port < 65536 ? { name, port } : null;
}

export class WorkerdDiagnostics {
  constructor(child, label) {
    this.child = child;
    this.label = label;
    this.stdout = [];
    this.stderr = [];
    this.launchError = null;
    this.startupFailure = null;
    this.ports = { http: null, inspector: null };
    this.controlBroken = false;
    this.answer = null;
    this.started = performance.now();
    this.closed = new Promise(resolve => child.once("close", resolve));
    child.on("error", error => { this.launchError = error; });
    child.stdout.setEncoding("utf8").on("data", chunk => this.stdout.push(chunk));
    child.stderr.setEncoding("utf8").on("data", chunk => this.stderr.push(chunk));
    let line = "";
    child.stdio?.[3]?.setEncoding("utf8").on("data", chunk => {
      const lines = (line + chunk).split("\n");
      line = lines.pop();
      for (const found of lines.map(reported)) {
        if (found && this.ports[found.name] === null && !Object.values(this.ports).includes(found.port)) this.ports[found.name] = found.port;
        else this.controlBroken = true;
      }
    });
  }

  /** Throws if the process could not be launched, has ended, or wrote something else than two different ports. */
  async check() {
    if (this.launchError) throw this.failure("launch");
    if (this.child.exitCode !== null || this.child.signalCode !== null) {
      await this.closed;
      throw this.failure("exit");
    }
    if (this.controlBroken) throw this.failure("control");
  }

  /**
   * The JSON that the worker answers at `path` once it has started. A start
   * may be slow, so waiting for it ends only after `limit` milliseconds, but a
   * process that `check` refuses, before or after its answer, has not started.
   */
  async ready(path, limit = 60000) {
    const end = performance.now() + limit;
    do {
      await this.check();
      if (this.ports.http && this.ports.inspector) {
        let ok = false;
        let answer = null;
        try {
          const response = await fetch(`http://127.0.0.1:${this.ports.http}${path}`, { signal: AbortSignal.timeout(Math.max(1, Math.ceil(end - performance.now()))) });
          this.answer = response.status;
          ok = response.ok;
          const text = await response.text();
          if (ok) answer = { json: JSON.parse(text) };
        } catch (error) {
          this.answer = error.cause?.code ?? error.name;
          if (ok && error.name !== "TimeoutError") throw this.failure("answer");
        }
        if (answer) {
          await this.check();
          return answer.json;
        }
      }
      await delay(20);
    } while (performance.now() < end);
    await this.check();
    throw this.failure("deadline");
  }

  async assertOutputAbsent(pattern) {
    await this.closed;
    if (pattern.test(this.stdout.join("") + this.stderr.join(""))) throw new Error("workerd output contains a secret marker");
  }

  failure(reason) {
    const { exitCode, signalCode } = this.child;
    const ms = Math.round(performance.now() - this.started);
    const bytes = Buffer.byteLength(this.stdout.join("") + this.stderr.join(""));
    this.startupFailure = { reason, exitCode, signalCode, launchError: this.launchError?.code ?? null, ms, ports: this.ports, answer: this.answer, bytes };
    return new Error(`workerd startup failed: stage=${this.label} reason=${reason} exit=${exitCode ?? "none"} signal=${signalCode ?? "none"} launch=${this.launchError?.code ?? "ok"} after=${ms}ms http=${this.ports.http ?? "not_listening"} inspector=${this.ports.inspector ?? "not_listening"} answer=${this.answer ?? "none"} output=${bytes}B; process output is in .harness/runtime.log`);
  }

  record() {
    return { label: this.label, pid: this.child.pid ?? null, exitCode: this.child.exitCode, signalCode: this.child.signalCode,
      startupFailure: this.startupFailure, stdout: this.stdout.join(""), stderr: this.stderr.join("") };
  }
}
