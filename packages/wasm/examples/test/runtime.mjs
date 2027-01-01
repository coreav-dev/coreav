import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";

const SHOWN = 4000;

/** Starts workerd on ports of its own choice, which it reports on descriptor 3. */
export function serve(workerd, config) {
  return spawn(workerd, ["serve", "--inspector-addr", "127.0.0.1:0", "--control-fd", "3", config], { stdio: ["ignore", "pipe", "pipe", "pipe"] });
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
      for (const { event, socket, port } of lines.map(text => JSON.parse(text))) {
        if (event === "listen") this.ports[socket] = port;
        if (event === "listen-inspector") this.ports.inspector = port;
      }
    });
  }

  /**
   * The JSON that the worker answers at `path` once it has started. A start
   * may be slow, so only a process that ended or `limit` milliseconds fail it.
   */
  async ready(path, limit = 60000) {
    const left = () => this.started + limit - performance.now();
    while (left() > 0) {
      if (this.launchError) throw this.failure("launch");
      if (this.child.exitCode !== null || this.child.signalCode !== null) throw this.failure("exit");
      if (this.ports.http && this.ports.inspector) {
        let response;
        try {
          response = await fetch(`http://127.0.0.1:${this.ports.http}${path}`, { signal: AbortSignal.timeout(Math.max(1, Math.ceil(left()))) });
          this.answer = response.status;
        } catch (error) { this.answer = error.cause?.code ?? error.name; }
        if (response?.ok) return response.json();
        await response?.body?.cancel();
      }
      await delay(20);
    }
    throw this.failure("deadline");
  }

  async assertOutputAbsent(pattern) {
    await this.closed;
    if (pattern.test(this.stdout.join("") + this.stderr.join(""))) throw new Error("workerd output contains a secret marker");
  }

  /** What the process has printed, for the log of a failed start. */
  async startupOutput(secret) {
    if (this.child.exitCode !== null || this.child.signalCode !== null) await this.closed;
    const text = this.stdout.join("") + this.stderr.join("");
    if (secret.test(text)) return "withheld, as it contains a secret marker";
    return text.slice(-SHOWN) || "none";
  }

  failure(reason) {
    const { exitCode, signalCode } = this.child;
    const ms = Math.round(performance.now() - this.started);
    this.startupFailure = { reason, exitCode, signalCode, launchError: this.launchError?.code ?? null, ms, ports: this.ports, answer: this.answer };
    return new Error(`workerd startup failed: stage=${this.label} reason=${reason} exit=${exitCode ?? "none"} signal=${signalCode ?? "none"} launch=${this.launchError?.code ?? "ok"} after=${ms}ms http=${this.ports.http ?? "not_listening"} inspector=${this.ports.inspector ?? "not_listening"} answer=${this.answer ?? "none"}; process output is in .harness/runtime.log`);
  }

  record() {
    return { label: this.label, pid: this.child.pid ?? null, exitCode: this.child.exitCode, signalCode: this.child.signalCode,
      startupFailure: this.startupFailure, stdout: this.stdout.join(""), stderr: this.stderr.join("") };
  }
}
