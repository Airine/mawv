import { posix as path } from "node:path";
import { pathToFileURL } from "node:url";
import { Worker } from "node:worker_threads";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";

type Pending = { resolve: (value: any) => void; reject: (error: Error) => void };
type Running = { chunks: Buffer[]; resolve: (code: number | null) => void; reject: (error: Error) => void };

type BridgeEvent = { data?: unknown; code?: number; reason?: string };

class BridgeSocket {
  readyState = 0;
  private listeners = new Map<string, Array<(event: BridgeEvent) => void>>();
  private worker: Worker;

  constructor(url: string) {
    this.worker = new Worker(`
      const { parentPort, workerData } = require("node:worker_threads");
      const socket = new WebSocket(workerData.url);
      socket.addEventListener("open", () => parentPort.postMessage({ type: "open" }));
      socket.addEventListener("message", async (event) => {
        let data = event.data;
        if (typeof data !== "string") {
          if (data instanceof ArrayBuffer) data = Buffer.from(data).toString("utf8");
          else if (ArrayBuffer.isView(data)) data = Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("utf8");
          else if (data && typeof data.text === "function") data = await data.text();
          else data = String(data);
        }
        parentPort.postMessage({ type: "message", data });
      });
      socket.addEventListener("error", () => parentPort.postMessage({ type: "error" }));
      socket.addEventListener("close", (event) => parentPort.postMessage({ type: "close", code: event.code, reason: event.reason }));
      parentPort.on("message", (message) => {
        if (message.type === "send") socket.send(message.data);
        if (message.type === "close") socket.close(message.code, message.reason);
      });
    `, { eval: true, workerData: { url } });
    this.worker.on("message", (message) => {
      if (message.type === "open") this.readyState = 1;
      if (message.type === "close") this.readyState = 3;
      this.dispatch(message.type, message);
      if (message.type === "close") void this.worker.terminate();
    });
    this.worker.on("error", () => this.dispatch("error", {}));
    this.worker.on("exit", () => {
      if (this.readyState !== 3) {
        this.readyState = 3;
        this.dispatch("close", { code: 1006, reason: "bridge worker exited" });
      }
    });
  }

  addEventListener(type: string, listener: (event: BridgeEvent) => void) {
    const listeners = this.listeners.get(type) ?? [];
    listeners.push(listener);
    this.listeners.set(type, listeners);
  }

  send(data: string) { this.worker.postMessage({ type: "send", data }); }
  close(code?: number, reason?: string) { this.worker.postMessage({ type: "close", code, reason }); }
  dispose() { void this.worker.terminate(); }
  private dispatch(type: string, event: BridgeEvent) {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
}

class ExecutorClient {
  private socket?: BridgeSocket;
  private connecting?: Promise<void>;
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private running = new Map<string, Running>();

  private async connect() {
    if (this.socket?.readyState === 1) return;
    if (this.connecting) return this.connecting;
    const url = process.env.MAWV_EXECUTOR_URL;
    if (!url) throw new Error("session_disconnected: MAWV_EXECUTOR_URL is missing");
    this.connecting = this.connectWithRetry(url).finally(() => { this.connecting = undefined; });
    return this.connecting;
  }

  private async connectWithRetry(url: string) {
    let lastError: unknown;
    for (let attempt = 0; attempt < 25; attempt++) {
      try { await this.open(url); return; }
      catch (error) {
        lastError = error;
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
    }
    throw lastError instanceof Error ? lastError : new Error("session_disconnected: executor websocket failed");
  }

  private open(url: string) {
    return new Promise<void>((resolve, reject) => {
      const socket = new BridgeSocket(url);
      if (process.env.MAWV_EXECUTOR_DEBUG) console.error(`[mawv-executor] opening ${url}`);
      let opened = false;
      socket.addEventListener("message", (event) => {
        void this.onMessage(event.data).catch((error) => {
          if (process.env.MAWV_EXECUTOR_DEBUG) console.error(`[mawv-executor] decode ${error}`);
          socket.close(1002, "invalid executor message");
        });
      });
      socket.addEventListener("error", () => {
        if (!opened) reject(new Error("session_disconnected: executor websocket failed"));
      });
      socket.addEventListener("close", (event) => {
        if (process.env.MAWV_EXECUTOR_DEBUG) console.error(`[mawv-executor] close ${event.code} ${event.reason}`);
        this.socket = undefined;
        const detail = event.code || event.reason
          ? ` (code=${event.code}, reason=${event.reason || "none"})`
          : "";
        const error = new Error(`session_disconnected: executor websocket closed${detail}`);
        for (const item of this.pending.values()) item.reject(error);
        for (const item of this.running.values()) item.reject(error);
        this.pending.clear(); this.running.clear();
      });
      socket.addEventListener("open", async () => {
        if (process.env.MAWV_EXECUTOR_DEBUG) console.error("[mawv-executor] open");
        opened = true;
        this.socket = socket;
        try {
          // OrbStack's loopback tunnel can signal WebSocket open one event-loop
          // turn before the upgraded VM stream is ready to accept the first
          // JSON-RPC frame. A short bounded delay avoids a 1006 close without
          // weakening disconnect handling or retrying on the host.
          await new Promise((resolve) => setTimeout(resolve, 50));
          await this.callRaw("initialize", { clientName: "mawv-pi-adapter/1" });
          socket.send(JSON.stringify({ method: "initialized", params: {} }));
          resolve();
        } catch (error) { reject(error); }
      });
    });
  }

  private async onMessage(data: unknown) {
    let text: string;
    if (typeof data === "string") text = data;
    else if (data instanceof ArrayBuffer) text = Buffer.from(data).toString("utf8");
    else if (ArrayBuffer.isView(data)) {
      text = Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("utf8");
    } else if (data && typeof (data as { text?: unknown }).text === "function") {
      text = await (data as { text: () => Promise<string> }).text();
    } else text = String(data);
    const message = JSON.parse(text);
    if (process.env.MAWV_EXECUTOR_DEBUG) console.error(`[mawv-executor] recv ${message.id ?? message.method}`);
    if (typeof message.id === "number") {
      const item = this.pending.get(message.id);
      if (!item) return;
      this.pending.delete(message.id);
      message.error ? item.reject(new Error(message.error.message ?? JSON.stringify(message.error))) : item.resolve(message.result);
      return;
    }
    const processId = message.params?.processId;
    const item = typeof processId === "string" ? this.running.get(processId) : undefined;
    if (!item) return;
    if (message.method === "process/output") item.chunks.push(Buffer.from(message.params.chunk, "base64"));
    if (message.method === "process/exited") {
      this.running.delete(processId);
      item.resolve(message.params.exitCode ?? null);
    }
  }

  private callRaw(method: string, params: any): Promise<any> {
    if (!this.socket || this.socket.readyState !== 1) return Promise.reject(new Error("session_disconnected"));
    const id = this.nextId++;
    if (process.env.MAWV_EXECUTOR_DEBUG) console.error(`[mawv-executor] send ${id} ${method}`);
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.socket!.send(JSON.stringify({ id, method, params }));
    });
  }

  async call(method: string, params: any) { await this.connect(); return this.callRaw(method, params); }

  close() {
    this.socket?.dispose();
    this.socket = undefined;
    const error = new Error("session_disconnected: Pi session ended");
    for (const item of this.pending.values()) item.reject(error);
    for (const item of this.running.values()) item.reject(error);
    this.pending.clear();
    this.running.clear();
  }

  async command(command: string, signal?: AbortSignal, timeoutSeconds?: number) {
    await this.connect();
    const processId = `pi-${Date.now()}-${Math.random().toString(16).slice(2)}`;
    const chunks: Buffer[] = [];
    const exited = new Promise<number | null>((resolve, reject) => this.running.set(processId, { chunks, resolve, reject }));
    await this.callRaw("process/start", { processId, argv: ["bash", "-lc", command], cwd: "file:///workspace", env: { PATH: "/usr/local/bin:/usr/bin:/bin" }, tty: false, pipeStdin: false, arg0: null });
    const terminate = () => { void this.call("process/terminate", { processId }).catch(() => {}); };
    signal?.addEventListener("abort", terminate, { once: true });
    const timer = timeoutSeconds ? setTimeout(terminate, timeoutSeconds * 1000) : undefined;
    try { return { text: Buffer.concat(chunks).toString("utf8"), exitCode: await exited }; }
    finally { if (timer) clearTimeout(timer); signal?.removeEventListener("abort", terminate); }
  }
}

const client = new ExecutorClient();
const workspacePath = (input: string) => {
  const value = path.resolve("/workspace", input || ".");
  if (value !== "/workspace" && !value.startsWith("/workspace/")) throw new Error("permission_denied: path escapes /workspace");
  return value;
};
const uri = (input: string) => pathToFileURL(workspacePath(input)).href;
const result = (text: string, details: any = {}) => ({ content: [{ type: "text" as const, text }], details });
const quote = (value: string) => `'${value.replaceAll("'", `'\\''`)}'`;

export default function (pi: ExtensionAPI) {
  pi.registerTool({ name: "read", label: "Read", description: "Read a file from isolated Linux /workspace.",
    parameters: Type.Object({ path: Type.String(), offset: Type.Optional(Type.Number()), limit: Type.Optional(Type.Number()) }),
    async execute(_id, p) {
      const value = await client.call("fs/readFile", { path: uri(p.path), followSymlinks: true, sandbox: null });
      const lines = Buffer.from(value.dataBase64, "base64").toString("utf8").split("\n");
      const offset = Math.max(0, (p.offset ?? 1) - 1);
      return result(lines.slice(offset, p.limit ? offset + p.limit : undefined).join("\n"));
    } });
  pi.registerTool({ name: "write", label: "Write", description: "Write a file inside isolated Linux /workspace.",
    parameters: Type.Object({ path: Type.String(), content: Type.String() }),
    async execute(_id, p) {
      const target = workspacePath(p.path);
      await client.call("fs/createDirectory", { path: pathToFileURL(path.dirname(target)).href, recursive: true, followSymlinks: true, sandbox: null });
      await client.call("fs/writeFile", { path: pathToFileURL(target).href, dataBase64: Buffer.from(p.content).toString("base64"), followSymlinks: true, sandbox: null });
      return result(`Wrote ${p.path}`);
    } });
  pi.registerTool({ name: "edit", label: "Edit", description: "Replace one exact text occurrence inside isolated Linux /workspace.",
    parameters: Type.Object({ path: Type.String(), oldText: Type.String(), newText: Type.String() }),
    async execute(_id, p) {
      const target = workspacePath(p.path);
      const value = await client.call("fs/readFile", { path: pathToFileURL(target).href, followSymlinks: true, sandbox: null });
      const old = Buffer.from(value.dataBase64, "base64").toString("utf8");
      const at = old.indexOf(p.oldText);
      if (at < 0) throw new Error("oldText was not found");
      if (old.indexOf(p.oldText, at + p.oldText.length) >= 0) throw new Error("oldText is not unique");
      const updated = old.slice(0, at) + p.newText + old.slice(at + p.oldText.length);
      await client.call("fs/writeFile", { path: pathToFileURL(target).href, dataBase64: Buffer.from(updated).toString("base64"), followSymlinks: true, sandbox: null });
      return result(`Edited ${p.path}`);
    } });
  pi.registerTool({ name: "bash", label: "Bash", description: "Execute a command inside isolated Linux /workspace.",
    parameters: Type.Object({ command: Type.String(), timeout: Type.Optional(Type.Number()) }),
    async execute(_id, p, signal) { const value = await client.command(p.command, signal, p.timeout); return result(value.text || `(exit ${value.exitCode})`, { exitCode: value.exitCode }); } });

  const searches: Array<{ name: string; description: string; parameters: any; command: (p: any) => string }> = [
    { name: "grep", description: "Search contents in Linux /workspace.", parameters: Type.Object({ pattern: Type.String(), path: Type.Optional(Type.String()), glob: Type.Optional(Type.String()), ignoreCase: Type.Optional(Type.Boolean()), literal: Type.Optional(Type.Boolean()), context: Type.Optional(Type.Number()), limit: Type.Optional(Type.Number()) }), command: (p) => `rg --line-number ${p.ignoreCase ? "-i " : ""}${p.literal ? "-F " : ""}${p.context ? `-C ${Number(p.context)} ` : ""}${p.glob ? `-g ${quote(p.glob)} ` : ""}-- ${quote(p.pattern)} ${quote(workspacePath(p.path ?? "."))} | head -n ${Number(p.limit ?? 100)}` },
    { name: "find", description: "Find files in Linux /workspace.", parameters: Type.Object({ pattern: Type.String(), path: Type.Optional(Type.String()), limit: Type.Optional(Type.Number()) }), command: (p) => `cd ${quote(workspacePath(p.path ?? "."))} && rg --files -g ${quote(p.pattern)} | head -n ${Number(p.limit ?? 100)}` },
    { name: "ls", description: "List a directory in Linux /workspace.", parameters: Type.Object({ path: Type.Optional(Type.String()), limit: Type.Optional(Type.Number()) }), command: (p) => `ls -la -- ${quote(workspacePath(p.path ?? "."))} | head -n ${Number(p.limit ?? 200)}` },
  ];
  for (const tool of searches) pi.registerTool({ name: tool.name, label: tool.name.toUpperCase(), description: tool.description, parameters: tool.parameters,
    async execute(_id: string, p: any, signal: AbortSignal | undefined) { const value = await client.command(tool.command(p), signal); return result(value.text || `(exit ${value.exitCode})`, { exitCode: value.exitCode }); } } as any);
  pi.on("user_bash", () => ({ result: { output: "permission_denied: use the MAWV bash tool", exitCode: 126, cancelled: false, truncated: false } as any }));
  pi.on("before_agent_start", (event) => ({ systemPrompt: `${event.systemPrompt}\n\nAll tools use mawv.executor.v1 and execute only in Linux /workspace. Never claim host access.` }));
  pi.on("session_shutdown", () => client.close());
}
