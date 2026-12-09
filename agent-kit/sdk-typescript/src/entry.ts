/** 应用入口：Node 进程拉起 Rust 基座，注册扩展实现，并经控制连接下发任务。
 *
 * 生命周期：start() 拉起基座子进程（带随机口令）→ 读到 AGENT_KIT_READY 行拿到端口
 * → 扩展连入 → 控制连接连入。close() 请求基座退出并回收子进程；
 * Node 进程被强杀时，基座因 stdin 管道关闭而自行退出。 */

import { ChildProcess, spawn } from "child_process";
import * as crypto from "crypto";
import * as net from "net";
import * as tlsLib from "tls";
import { createInterface } from "readline";

import { PluginRuntime } from "./runtime";
import { Envelope, FrameReader, encodeFrame, helloEnvelope, requestEnvelope } from "./protocol";

export class AgentException extends Error {
  constructor(readonly code: string, message: string) {
    super(`${code}: ${message}`);
  }
}

/** 一次运行（或恢复）的结果。 */
export class RunResult {
  constructor(private readonly raw: any) {}

  get runId(): string { return this.raw.run_id ?? ""; }
  get sessionId(): string { return this.raw.session_id ?? ""; }
  get status(): string { return this.raw.status ?? ""; }
  get answer(): string | null { return this.raw.answer ?? null; }
  get steps(): number { return this.raw.steps ?? 0; }
  get events(): any[] { return this.raw.events ?? []; }
  get resumeToken(): string | null { return this.raw.resume_token ?? null; }
  get suspendedReason(): string | null { return this.raw.suspended_reason ?? null; }

  suspended(): boolean { return this.status === "suspended"; }
  finished(): boolean { return this.status === "finished"; }
}

export interface RunOptions {
  profile?: string;
  sessionId?: string;
  /** 主体角色（RBAC），进入 run 请求并与 profile 指派取并集。 */
  roles?: string[];
  /** 跨 run 续接会话历史（需 state_store 支持 session；默认 false）。 */
  continueSession?: boolean;
}

class CallTimeout extends Error {}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function backoffMs(attempt: number): number {
  return Math.min(100 * 2 ** Math.min(attempt, 6), 5000);
}

/** 控制连接：应用入口经它向基座下发任务。
 *
 * 断线恢复：hello 带稳定 `session_id`；连接失败后按指数退避重连，并用
 * 原请求 id + 原 payload 重放。基座按请求幂等表返回原结果（运行中则等待），
 * 不会重复启动 run。旧基座回执没有 `resumable` 时保持旧语义：连接断了直接失败。 */
export class ControlClient {
  private sock?: net.Socket;
  private pending = new Map<string, {
    resolve: (e: Envelope) => void;
    reject: (e: Error) => void;
    generation: number;
  }>();
  private seq = 0;
  private host = "127.0.0.1";
  private port = 0;
  private token?: string;
  private tls = false;
  private tlsInsecure = false;
  private sessionId = "";
  private generation = 0;
  private connecting: Promise<void> | null = null;
  private closing = false;
  private serverInfoValue: unknown = null;
  private resumableValue = false;

  static async connect(host: string, port: number, token?: string, tls = false, tlsInsecure = false): Promise<ControlClient> {
    const client = new ControlClient();
    client.host = host;
    client.port = port;
    client.token = token;
    client.tls = tls;
    client.tlsInsecure = tlsInsecure;
    client.sessionId = `s-${crypto.randomUUID().replace(/-/g, "")}`;
    await client.open();
    return client;
  }

  /** hello_ack 的 server 块（version/protocol/features）；旧基座为 null。 */
  serverInfo(): unknown {
    return this.serverInfoValue;
  }

  resumable(): boolean {
    return this.resumableValue;
  }

  sessionIdValue(): string {
    return this.sessionId;
  }

  private createSocket(): Promise<net.Socket> {
    return new Promise<net.Socket>((resolve, reject) => {
      // tls=true 时用 node 原生 TLS 包裹（自签名证书可开 tlsInsecure）
      const make = this.tls
        ? (insecure: boolean) => tlsLib.connect({ host: this.host, port: this.port, rejectUnauthorized: !insecure })
        : null;
      const s = this.tls ? make!(this.tlsInsecure) : net.connect({ host: this.host, port: this.port });
      const timer = setTimeout(() => {
        s.destroy();
        reject(new Error("control connect timeout"));
      }, 3000);
      s.once("connect", () => {
        clearTimeout(timer);
        s.setNoDelay(true);
        resolve(s);
      });
      s.once("error", (e) => {
        clearTimeout(timer);
        reject(e);
      });
    });
  }

  /** 建立一条新连接并完成 control 握手。 */
  private async open(): Promise<void> {
    const s = await this.createSocket();
    const old = this.sock;
    const generation = ++this.generation;
    this.sock = s;
    const reader = new FrameReader();
    this.startReading(s, reader, generation);
    if (old && old !== s) {
      old.destroy();
    }
    try {
      const hello: any = {
        protocol: 1, role: "control", plugin: "entry", session_id: this.sessionId,
      };
      if (this.token !== undefined) {
        hello.token = this.token;
      }
      // 基座在回 hello_ack 前会等清单声明的插件到齐（connect_timeout_ms，缺省 15s，
      // 可选插件缺失会等满）——超时必须大于基座侧等待窗口。
      const ack = await this.callOnce(helloEnvelope("hello-control", hello), 30000);
      const payload = (ack.payload ?? {}) as any;
      if (payload.error) {
        throw new AgentException("handshake_failed", `base refused control connection: ${payload.error}`);
      }
      if (this.closing) {
        throw new Error("control connection closed");
      }
      this.serverInfoValue = payload.server ?? null;
      this.resumableValue = Boolean(payload.resumable);
    } catch (e) {
      if (this.sock === s) {
        this.sock = undefined;
      }
      s.destroy();
      throw e;
    }
  }

  private startReading(sock: net.Socket, reader: FrameReader, generation: number): void {
    sock.on("data", (chunk: Buffer) => {
      let frames: Envelope[];
      try {
        frames = reader.push(chunk);
      } catch {
        sock.destroy();
        return;
      }
      for (const env of frames) {
        const entry = this.pending.get(env.id);
        if (entry && entry.generation === generation) {
          this.pending.delete(env.id);
          if (env.error) {
            entry.reject(new AgentException(env.error.code, env.error.message));
          } else {
            entry.resolve(env);
          }
        }
      }
    });
    sock.on("close", () => {
      this.failPendingIfCurrent(generation, new Error("base closed the control connection"));
    });
    sock.on("error", (e) => {
      this.failPendingIfCurrent(generation, e);
    });
  }

  private failPendingIfCurrent(generation: number, error: Error): void {
    if (generation !== this.generation) {
      return; // 旧连接晚于新连接关闭：不能清掉新连接上的等待者
    }
    for (const [id, entry] of this.pending) {
      if (entry.generation !== generation) {
        continue;
      }
      this.pending.delete(id);
      entry.reject(error);
    }
  }

  private async ensureConnected(): Promise<void> {
    if (this.closing) {
      throw new Error("control connection closed");
    }
    if (this.sock && !this.sock.destroyed) {
      return;
    }
    if (!this.connecting) {
      this.connecting = this.open().finally(() => {
        this.connecting = null;
      });
    }
    await this.connecting;
  }

  private async reconnect(generation: number): Promise<void> {
    if (this.generation !== generation) {
      return; // 别的调用已经重连
    }
    if (!this.connecting) {
      this.connecting = this.open().finally(() => {
        this.connecting = null;
      });
    }
    await this.connecting;
  }

  private callOnce(env: Envelope, timeoutMs: number): Promise<Envelope> {
    return new Promise((resolve, reject) => {
      const generation = this.generation;
      const timer = setTimeout(() => {
        this.pending.delete(env.id);
        reject(new CallTimeout(`control call timeout: ${env.method}`));
      }, timeoutMs);
      this.pending.set(env.id, {
        generation,
        resolve: (e) => {
          clearTimeout(timer);
          resolve(e);
        },
        reject: (e) => {
          clearTimeout(timer);
          reject(e);
        },
      });
      this.write(env).catch((e) => {
        clearTimeout(timer);
        this.pending.delete(env.id);
        reject(e);
      });
    });
  }

  private write(env: Envelope): Promise<void> {
    return new Promise((resolve, reject) => {
      const sock = this.sock;
      if (!sock || sock.destroyed) {
        reject(new Error("control connection closed"));
        return;
      }
      sock.write(encodeFrame(env), () => resolve());
    });
  }

  private call(env: Envelope, timeoutMs = 120000): Promise<Envelope> {
    return this.callWithAttempts(env, timeoutMs, 10);
  }

  private async callWithAttempts(env: Envelope, timeoutMs: number, attempts: number): Promise<Envelope> {
    let last: Error | null = null;
    for (let attempt = 0; attempt < attempts; attempt++) {
      if (this.closing) {
        throw new Error("control connection closed");
      }
      try {
        await this.ensureConnected();
      } catch (e) {
        last = e as Error;
        if (e instanceof AgentException || !this.resumableValue || attempt + 1 >= attempts) {
          throw last;
        }
        await sleep(backoffMs(attempt));
        continue;
      }
      const generation = this.generation;
      try {
        return await this.callOnce(env, timeoutMs);
      } catch (e) {
        // 服务端错误/本地超时不重试；连接类错误才重连重放（同一 env.id + payload）。
        if (e instanceof AgentException || e instanceof CallTimeout) {
          throw e;
        }
        last = e as Error;
        if (!this.resumableValue || attempt + 1 >= attempts) {
          throw last;
        }
        try {
          await this.reconnect(generation);
        } catch {
          // 下一轮 ensureConnected 会再试
        }
        await sleep(backoffMs(attempt));
      }
    }
    throw last ?? new Error("control call failed after retries");
  }

  async run(input: string, options?: RunOptions): Promise<RunResult> {
    const payload: any = { input };
    if (options?.profile) {
      payload.profile = options.profile;
    }
    if (options?.sessionId) {
      payload.session_id = options.sessionId;
    }
    if (options?.roles && options.roles.length > 0) {
      payload.roles = options.roles;
    }
    if (options?.continueSession) {
      payload.continue_session = true;
    }
    this.seq += 1;
    const resp = await this.call(requestEnvelope(`r${this.seq}`, "agent", "run", "", payload));
    return new RunResult(resp.payload);
  }

  /** 批准或拒绝一个挂起的运行，并让它继续。令牌只能用一次。 */
  async resume(resumeToken: string, approve: boolean): Promise<RunResult> {
    this.seq += 1;
    const resp = await this.call(
      requestEnvelope(`r${this.seq}`, "agent", "resume", "", { resume_token: resumeToken, approve }));
    return new RunResult(resp.payload);
  }

  async scratchPut(sessionId: string, namespace: string, value: unknown): Promise<void> {
    this.seq += 1;
    await this.call(requestEnvelope(`r${this.seq}`, "agent", "scratch_put", "",
      { session_id: sessionId, namespace, value }));
  }

  async scratchGet(sessionId: string, namespace: string): Promise<unknown> {
    this.seq += 1;
    const resp = await this.call(requestEnvelope(`r${this.seq}`, "agent", "scratch_get", "",
      { session_id: sessionId, namespace }));
    return (resp.payload as any)?.value ?? null;
  }

  /** 健康检查：返回基座状态。 */
  async status(): Promise<any> {
    this.seq += 1;
    const resp = await this.call(requestEnvelope(`r${this.seq}`, "agent", "status", "", {}));
    return resp.payload;
  }

  /** 列举基座内全部活跃运行（running/suspended）。 */
  async listRuns(): Promise<any> {
    this.seq += 1;
    const resp = await this.call(requestEnvelope(`r${this.seq}`, "agent", "list_runs", "", {}));
    return resp.payload;
  }

  /** 取消一个活跃运行（协作式：下一步边界生效）。 */
  async cancel(runId: string): Promise<boolean> {
    this.seq += 1;
    const resp = await this.call(requestEnvelope(`r${this.seq}`, "agent", "cancel", "", { run_id: runId }));
    return Boolean((resp.payload as any)?.cancelled);
  }

  async shutdown(): Promise<void> {
    try {
      this.seq += 1;
      // shutdown 不重试：基座可能已经退出，重放没有意义。
      await this.callWithAttempts(
        requestEnvelope(`r${this.seq}`, "agent", "shutdown", "", {}), 3000, 1);
    } catch {
      // 基座可能已退出
    }
  }

  close(): void {
    this.closing = true;
    const sock = this.sock;
    this.sock = undefined;
    sock?.destroy();
    const error = new Error("control connection closed");
    for (const [id, entry] of this.pending) {
      this.pending.delete(id);
      entry.reject(error);
    }
  }
}

export interface AgentKitOptions {
  manifest: string;
  plugin?: PluginRuntime;
  /** Rust 基座可执行文件；缺省读环境变量 AGENT_KIT_BASE。 */
  base?: string;
  startupTimeoutMs?: number;
  tls?: boolean;
  tlsInsecure?: boolean;
}

export class AgentKit {
  private child?: ChildProcess;
  private control?: ControlClient;

  private constructor(private readonly plugin?: PluginRuntime) {}

  /** close() 后停止插件重连循环。 */
  private closing = false;

  static async start(opts: AgentKitOptions): Promise<AgentKit> {
    const base = opts.base ?? process.env.AGENT_KIT_BASE;
    if (!base) {
      throw new Error("Rust base binary not configured: use base or AGENT_KIT_BASE");
    }
    const kit = new AgentKit(opts.plugin);
    const token = crypto.randomUUID();
    // stdin 保持打开：进程消失（含被强杀）时管道关闭，基座自行退出。
    kit.child = spawn(base, [
      "serve", "--manifest", opts.manifest, "--listen", "127.0.0.1:0", "--exit-on-stdin-eof",
    ], {
      env: { ...process.env, AGENT_KIT_TOKEN: token },
      stdio: ["pipe", "pipe", "inherit"],
    });
    try {
      const addr = await kit.awaitReady(opts.startupTimeoutMs ?? 15000);
      const colon = addr.lastIndexOf(":");
      const host = addr.slice(0, colon);
      const port = Number(addr.slice(colon + 1));

      if (opts.plugin) {
        await opts.plugin.connect(host, port, token, 5000, opts.tls === true, opts.tlsInsecure === true);
        opts.plugin.serve();
        void kit.maintainPlugin(opts.plugin, host, port, token, opts);
      }
      kit.control = await ControlClient.connect(host, port, token, opts.tls === true, opts.tlsInsecure === true);
      return kit;
    } catch (e) {
      kit.child.kill("SIGKILL");
      throw e;
    }
  }

  private awaitReady(timeoutMs: number): Promise<string> {
    const child = this.child!;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`base did not become ready within ${timeoutMs}ms`)), timeoutMs);
      const lines = createInterface({ input: child.stdout! });
      lines.on("line", (line: string) => {
        if (line.startsWith("AGENT_KIT_READY ")) {
          clearTimeout(timer);
          resolve(line.slice("AGENT_KIT_READY ".length).trim());
        } else {
          process.stderr.write(`[base stdout] ${line}\n`);
        }
      });
      child.once("exit", () => {
        clearTimeout(timer);
        reject(new Error("base exited before it was ready"));
      });
    });
  }

  async run(input: string, options?: RunOptions): Promise<RunResult> {
    return this.control!.run(input, options);
  }
  /** 入口侧批量评测：对每个任务跑 k 次，按 expect 判分并聚合 Pass@k / Pass^k。
   *  expect 前缀：contains(缺省)/exact:/starts:/ends:；judge:<标准> 走 judge 回调。
   *  任务 profile 为空串视同未设置（三语言一致的约定，回退本方法参数/默认）。
   *  注意：只调用 run()，不会自动 resume；含审批任务时请在 run 外层自动批准，
   *  否则 suspended 会以空 answer 参与判分（见 docs/operations/real-model-validation.md）。 */
  async evaluate(
    tasks: { name?: string; input: string; expect: string; profile?: string }[],
    k = 1,
    judge?: (criteria: string, answer: string) => boolean | Promise<boolean>,
    profile?: string,
  ): Promise<{
    summary: { tasks: number; runs: number; pass_at_k: number; pass_hat_k: number };
    tasks: { name?: string; input: string; expect: string; runs: { pass: boolean; steps: number; status: string; how: string }[]; pass_at_k: number; pass_hat_k: number }[];
  }> {
    if (k < 1) throw new Error("k must be >= 1");
    // 规则判分（judge: 由下方 judgeVerify 先行分流，这里只处理规则前缀）。
    // 与内核/Python/Java 同语义：只忽略**实际输出**的首尾空白，期望值按字面比较。
    const verify = (expect: string, answer: string): [boolean, string] => {
      const a = answer.trim();
      for (const [prefix, fn] of [
        ["exact:", (x: string, y: string) => x === y],
        ["starts:", (x: string, y: string) => y.startsWith(x)],
        ["ends:", (x: string, y: string) => y.endsWith(x)],
        ["contains:", (x: string, y: string) => y.includes(x)],
      ] as const) {
        if (expect.startsWith(prefix)) return [fn(expect.slice(prefix.length), a), prefix.slice(0, -1)];
      }
      return [a.includes(expect), "contains"];
    };
    const judgeVerify = async (expect: string, answer: string): Promise<[boolean, string]> => {
      if (!expect.startsWith("judge:")) return verify(expect, answer);
      if (!judge) return [false, "judge requested but no judge callable provided"];
      try {
        const r = await judge(expect.slice("judge:".length).trim(), answer);
        return [Boolean(r), "judge"];
      } catch (e) {
        return [false, `judge error: ${String(e)}`];
      }
    };
    const taskReports: any[] = [];
    let anyPass = 0;
    let allPass = 0;
    let totalRuns = 0;
    for (const task of tasks) {
      const runs: { pass: boolean; steps: number; status: string; how: string }[] = [];
      for (let i = 0; i < k; i += 1) {
        // 空串视同未设置(与 Python 的 or / Java 的 isEmpty 对齐),回退调用方默认
        const rr = await this.run(task.input, { profile: task.profile || profile });
        const answer = rr.answer ?? "";
        const [passed, how] = await judgeVerify(task.expect, answer);
        runs.push({ pass: passed, steps: rr.steps, status: rr.status, how });
        totalRuns += 1;
      }
      const pak = runs.some((r) => r.pass) ? 1.0 : 0.0;
      const phk = runs.every((r) => r.pass) ? 1.0 : 0.0;
      anyPass += pak > 0 ? 1 : 0;
      allPass += phk > 0 ? 1 : 0;
      taskReports.push({ name: task.name, input: task.input, expect: task.expect, runs, pass_at_k: pak, pass_hat_k: phk });
    }
    const n = tasks.length || 1;
    return {
      summary: { tasks: tasks.length, runs: totalRuns, pass_at_k: anyPass / n, pass_hat_k: allPass / n },
      tasks: taskReports,
    };
  }


  async resume(resumeToken: string, approve: boolean): Promise<RunResult> {
    return this.control!.resume(resumeToken, approve);
  }

  async scratchPut(sessionId: string, namespace: string, value: unknown): Promise<void> {
    await this.control!.scratchPut(sessionId, namespace, value);
  }

  async scratchGet(sessionId: string, namespace: string): Promise<unknown> {
    return this.control!.scratchGet(sessionId, namespace);
  }

  /** 健康检查。 */
  /** 列举基座内全部活跃运行（running/suspended）——多 Agent 寻址入口。 */
  async listRuns(): Promise<any> {
    return this.control!.listRuns();
  }

  /** 取消一个活跃运行（协作式：下一步边界生效）。 */
  async cancel(runId: string): Promise<boolean> {
    return this.control!.cancel(runId);
  }

  async status(): Promise<any> {
    return this.control!.status();
  }

  /** 基座子进程的 pid，便于排查。 */
  basePid(): number {
    return this.child!.pid!;
  }

  /** 插件连接断了就指数退避重连并重新握手；close() 或基座退出时结束。 */
  private async maintainPlugin(plugin: PluginRuntime, host: string, port: number, token: string,
                               opts: AgentKitOptions): Promise<void> {
    let backoffMs = 100;
    while (!this.closing) {
      await plugin.untilClosed();
      if (this.closing || (this.child && this.child.exitCode !== null)) {
        return;
      }
      await new Promise((r) => setTimeout(r, backoffMs));
      if (this.closing) {
        return;
      }
      try {
        await plugin.connect(host, port, token, 500, opts.tls === true, opts.tlsInsecure === true);
        plugin.serve();
        backoffMs = 100;
      } catch {
        backoffMs = Math.min(backoffMs * 2, 5000);
      }
    }
  }

  async close(): Promise<void> {
    this.closing = true;
    await this.control?.shutdown();
    this.control?.close();
    this.plugin?.close();
    const child = this.child;
    if (child) {
      child.stdin?.end();
      await new Promise<void>((resolve) => {
        const timer = setTimeout(() => {
          child.kill("SIGKILL");
          setTimeout(resolve, 500);
        }, 3000);
        child.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
      this.child = undefined;
    }
  }
}
