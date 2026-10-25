/** 插件连接的运行时：把业务实现的抽象接口，经消息管线挂到骨架对应槽位上。
 *
 * 调用是多路复用的：读循环只收帧，请求异步并发分发（上限 max_in_flight 只是上报值，
 * Node 单线程内由异步 I/O 自然并发），写出经 promise 链串行化。
 * 内核超时后发 cancel 帧，对应的 CallContext 被标记为已取消。
 * 声明 streaming() 的模型层可经 DeltaEmitter 发流式增量。 */

import * as net from "net";

import { CallContext, Message, parseLlmRequest } from "./model";
import {
  Envelope, encodeFrame, eventEnvelope, failureEnvelope,
  FrameReader, helloEnvelope, responseEnvelope,
} from "./protocol";
import { completeWith, supportsStreaming, Tool, LlmProvider } from "./spi";

export interface PluginOptions {
  name: string;
  version?: string;
  llm?: LlmProvider;
  tools?: Tool[];
  /** 权限策略(replace,fail-closed)。 */
  permission?: import("./spi").PermissionPolicy;
  /** 拦截 hooks(intercept,fail-open)。 */
  hooks?: import("./spi").Hook[];
  /** 上报给内核的并发上限（内核据此限流）。 */
  maxInFlight?: number;
}

export class PluginRuntime {
  readonly name: string;
  readonly version: string;
  readonly maxInFlight: number;
  readonly llm?: LlmProvider;
  readonly permission?: import("./spi").PermissionPolicy;
  readonly hooks: import("./spi").Hook[] = [];
  readonly tools = new Map<string, Tool>();

  private sock?: net.Socket;
  private reader = new FrameReader();
  private writeChain: Promise<void> = Promise.resolve();
  private active = new Map<string, CallContext>();
  private closed = false;
  /** 从连接建立起缓存所有入站帧：握手期间到达的请求也不会丢。 */
  private incoming: Envelope[] = [];
  private incomingWaiters: ((e: Envelope) => void)[] = [];
  private serving = false;
  /** 增量历史的基准缓存：基准 id -> 完整消息列表（最多 8 条基准线）。 */
  private historyCache = new Map<string, Message[]>();

  constructor(opts: PluginOptions) {
    this.name = opts.name;
    this.version = opts.version ?? "0.0.0";
    this.maxInFlight = Math.max(1, opts.maxInFlight ?? 16);
    this.llm = opts.llm;
    this.permission = opts.permission;
    this.hooks.push(...(opts.hooks ?? []));
    for (const t of opts.tools ?? []) {
      const name = t.spec().name;
      if (this.tools.has(name)) {
        throw new Error(`duplicate tool name: ${name}`);
      }
      this.tools.set(name, t);
    }
    if (!this.llm && this.tools.size === 0 && !this.permission && this.hooks.length === 0) {
      throw new Error("nothing to register: set llm, tools, permission or hooks");
    }
  }

  async connect(host: string, port: number, token?: string, retryForMs = 5000): Promise<void> {
    const deadline = Date.now() + retryForMs;
    for (;;) {
      try {
        this.sock = await new Promise<net.Socket>((resolve, reject) => {
          const s = net.connect({ host, port });
          s.once("connect", () => resolve(s));
          s.once("error", reject);
        });
        this.sock.setNoDelay(true);
        break;
      } catch (e) {
        if (Date.now() >= deadline) {
          throw e;
        }
        await new Promise((r) => setTimeout(r, 100));
      }
    }
    this.wireSocket();
    await this.handshake(token);
  }

  /** 唯一的数据入口：一个 reader 贯穿握手与服务，帧要么交给等待者要么进队列。 */
  private wireSocket(): void {
    const sock = this.sock!;
    sock.on("data", (chunk: Buffer) => {
      let frames: Envelope[];
      try {
        frames = this.reader.push(chunk);
      } catch {
        sock.destroy();
        return;
      }
      for (const env of frames) {
        const waiter = this.incomingWaiters.shift();
        if (waiter) {
          waiter(env);
        } else if (this.serving) {
          this.onFrame(env);
        } else {
          this.incoming.push(env);
        }
      }
    });
    sock.on("close", () => {
      this.closed = true;
    });
  }

  private nextIncoming(timeoutMs = 8000): Promise<Envelope> {
    const pending = this.incoming.shift();
    if (pending) {
      return Promise.resolve(pending);
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const i = this.incomingWaiters.indexOf(waiter);
        if (i >= 0) {
          this.incomingWaiters.splice(i, 1);
        }
        reject(new Error("handshake timeout"));
      }, timeoutMs);
      const waiter = (e: Envelope) => {
        clearTimeout(timer);
        resolve(e);
      };
      this.incomingWaiters.push(waiter);
    });
  }

  private write(env: Envelope): Promise<void> {
    const sock = this.sock;
    this.writeChain = this.writeChain.then(
      () =>
        new Promise<void>((resolve) => {
          if (!sock || sock.destroyed) {
            resolve();
            return;
          }
          sock.write(encodeFrame(env), () => resolve());
        }),
    );
    return this.writeChain;
  }

  private async handshake(token?: string): Promise<void> {
    const implementsArr: any[] = [];
    if (this.llm) {
      implementsArr.push({ slot: "llm", mode: "replace" });
    }
    if (this.tools.size > 0) {
      const specs = [...this.tools.values()].map((t) => t.spec());
      implementsArr.push({ slot: "tools", mode: "add", tools: specs });
    }
    const hello: any = {
      protocol: 1,
      role: "plugin",
      plugin: this.name,
      version: this.version,
      capabilities: {
        multiplex: true,
        cancel: true,
        streaming: this.llm !== undefined && supportsStreaming(this.llm),
        incremental_history: true,
      },
      max_in_flight: this.maxInFlight,
      implements: implementsArr,
    };
    if (token !== undefined) {
      hello.token = token;
    }
    await this.write(helloEnvelope("hello-1", hello));
    const ack = await this.nextIncoming(8000);
    if (ack.kind !== "hello_ack") {
      throw new Error("handshake failed: expected hello_ack");
    }
    const payload = (ack.payload ?? {}) as any;
    if (payload.error) {
      throw new Error(`handshake refused: ${payload.error}`);
    }
    for (const r of payload.rejected ?? []) {
      process.stderr.write(`[plugin ${this.name}] slot rejected: ${r.slot} - ${r.reason}\n`);
    }
    if (!payload.accepted || payload.accepted.length === 0) {
      throw new Error("handshake failed: no slot accepted (check manifest.json)");
    }
  }

  /** 处理内核发来的请求，直到连接关闭。非阻塞：把缓存的帧也一并处理。 */
  serve(): void {
    if (!this.sock) {
      throw new Error("not connected");
    }
    this.serving = true;
    for (const env of this.incoming.splice(0)) {
      this.onFrame(env);
    }
  }

  untilClosed(): Promise<void> {
    return new Promise((resolve) => {
      if (this.closed) {
        resolve();
        return;
      }
      this.sock?.once("close", () => resolve());
    });
  }

  private onFrame(env: Envelope): void {
    if (env.kind === "request") {
      void this.handle(env).catch(() => undefined);
    } else if (env.kind === "cancel") {
      this.active.get(env.id)?.markCancelled();
    }
  }

  private async handle(env: Envelope): Promise<void> {
    const payload = (env.payload ?? {}) as any;
    const ctx = new CallContext(env.trace_id, payload.run_id ?? "", payload.idempotency_key ?? "", payload.roles ?? []);
    this.active.set(env.id, ctx);
    let reply: Envelope;
    try {
      reply = await this.dispatch(env, ctx);
    } catch (e) {
      reply = failureEnvelope(env.id, env.trace_id, "plugin_error", String(e));
    } finally {
      this.active.delete(env.id);
    }
    await this.write(reply);
  }

  /**
   * 增量历史传输：带 history_base 时 messages 只是基准之后的新增后缀，
   * 用缓存重建全量再交给模型层（业务实现零感知）。定义性全量发送建立基准；
   * 缓存未命中抛错（消息里含 history_miss），内核会全量重发。
   */
  private rebuildHistory(payload: any): import("./model").LlmRequest {
    const sent = parseLlmRequest(payload);
    const base = payload?.history_base;
    if (!base || typeof base.id !== "string") {
      return sent;
    }
    const cached = this.historyCache.get(base.id);
    let full: Message[];
    if (base.defining === true) {
      full = sent.messages; // 定义性全量：messages 即基准
    } else if (cached && cached.length === base.count) {
      full = [...cached, ...sent.messages];
    } else {
      throw new Error(`history_miss: unknown history base ${base.id}`);
    }
    this.historyCache.delete(base.id);
    this.historyCache.set(base.id, full); // LRU：重置插入序
    while (this.historyCache.size > 8) {
      this.historyCache.delete(this.historyCache.keys().next().value as string);
    }
    return { messages: full, tools: sent.tools };
  }

  private async dispatch(env: Envelope, ctx: CallContext): Promise<Envelope> {
    const payload = (env.payload ?? {}) as any;
    if (env.slot === "llm" && env.method === "complete" && this.llm) {
      const request = this.rebuildHistory(payload);
      if (supportsStreaming(this.llm)) {
        let seq = 0;
        const deltas = {
          text: (delta: string) => {
            void this.write(eventEnvelope(env.id, "llm.delta", { seq: seq++, text: delta }));
          },
        };
        const resp = await completeWith(this.llm, ctx, request, deltas);
        return responseEnvelope(env.id, env.trace_id, { message: resp.message });
      }
      const resp = await completeWith(this.llm, ctx, request);
      return responseEnvelope(env.id, env.trace_id, { message: resp.message });
    }
    if (env.slot === "tools" && env.method === "invoke") {
      const tool = this.tools.get(payload.name ?? "");
      if (!tool) {
        return failureEnvelope(env.id, env.trace_id, "unknown_tool", `no such tool: ${payload.name}`);
      }
      const result = await tool.invoke(ctx, payload.arguments);
      return responseEnvelope(env.id, env.trace_id, { content: result.content, is_error: result.is_error });
    }
    return failureEnvelope(env.id, env.trace_id, "unsupported", `${env.slot}.${env.method}`);
  }

  close(): void {
    this.sock?.destroy();
    this.sock = undefined;
  }
}
