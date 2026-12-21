/** 插件连接的运行时：把业务实现的抽象接口，经消息管线挂到骨架对应槽位上。
 *
 * 调用是多路复用的：读循环只收帧，请求异步并发分发（上限 max_in_flight 只是上报值，
 * Node 单线程内由异步 I/O 自然并发），写出经 promise 链串行化。
 * 内核超时后发 cancel 帧，对应的 CallContext 被标记为已取消。
 * 声明 streaming() 的模型层可经 DeltaEmitter 发流式增量。 */

import * as net from "net";
import * as tlsLib from "tls";

import { CallContext, Message, parseLlmRequest } from "./model";
import {
  Envelope, encodeFrame, eventEnvelope, failureEnvelope,
  FrameReader, helloEnvelope, pongEnvelope, responseEnvelope,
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
  context?: import("./spi").ContextAssembler;
  planner?: import("./spi").Planner;
  tracer?: import("./spi").Tracer;
  evaluator?: import("./spi").Evaluator;
  guardrail?: import("./spi").Guardrail;
  memory?: import("./spi").MemoryStore;
  sandbox?: import("./spi").Sandbox;
  stateStore?: import("./spi").StateStore;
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
  readonly context?: import("./spi").ContextAssembler;
  readonly planner?: import("./spi").Planner;
  readonly tracer?: import("./spi").Tracer;
  readonly evaluator?: import("./spi").Evaluator;
  readonly guardrail?: import("./spi").Guardrail;
  readonly memory?: import("./spi").MemoryStore;
  readonly sandbox?: import("./spi").Sandbox;
  readonly stateStore?: import("./spi").StateStore;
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
    this.context = opts.context;
    this.planner = opts.planner;
    this.tracer = opts.tracer;
    this.evaluator = opts.evaluator;
    this.guardrail = opts.guardrail;
    this.memory = opts.memory;
    this.sandbox = opts.sandbox;
    this.stateStore = opts.stateStore;
    for (const t of opts.tools ?? []) {
      const name = t.spec().name;
      if (this.tools.has(name)) {
        throw new Error(`duplicate tool name: ${name}`);
      }
      this.tools.set(name, t);
    }
    if (!this.llm && this.tools.size === 0 && !this.permission && this.hooks.length === 0
        && !this.context && !this.planner && !this.tracer && !this.evaluator
        && !this.guardrail && !this.memory && !this.sandbox && !this.stateStore) {
      throw new Error("nothing to register: set llm, tools, permission, hooks or any slot extension");
    }
  }

  async connect(host: string, port: number, token?: string, retryForMs = 5000,
                tls = false, tlsInsecure = false): Promise<void> {
    const deadline = Date.now() + retryForMs;
    for (;;) {
      try {
        this.sock = await new Promise<net.Socket>((resolve, reject) => {
          // tls=true 时用 node 原生 TLS 包裹（自签名证书可开 tlsInsecure）
          const s = tls
            ? tlsLib.connect({ host, port, rejectUnauthorized: !tlsInsecure })
            : net.connect({ host, port });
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
    // 重连：丢弃上一条连接残留的半帧/队列与 closed 标记。
    this.reader = new FrameReader();
    this.incoming.length = 0;
    this.closed = false;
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
          this.onFrame(env, sock);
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

  private write(env: Envelope, target?: net.Socket): Promise<void> {
    const sock = target ?? this.sock;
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
    if (this.permission) {
      implementsArr.push({ slot: "permission", mode: "replace" });
    }
    if (this.hooks.length > 0) {
      implementsArr.push({ slot: "hooks", mode: "intercept" });
    }
    if (this.context) implementsArr.push({ slot: "context", mode: "replace" });
    if (this.planner) implementsArr.push({ slot: "planner", mode: "replace" });
    if (this.tracer) implementsArr.push({ slot: "tracer", mode: "replace" });
    if (this.evaluator) implementsArr.push({ slot: "evals", mode: "replace" });
    if (this.guardrail) implementsArr.push({ slot: "guardrails", mode: "add" });
    if (this.memory) implementsArr.push({ slot: "memory", mode: "replace" });
    if (this.sandbox) implementsArr.push({ slot: "sandbox", mode: "replace" });
    if (this.stateStore) implementsArr.push({ slot: "state_store", mode: "replace" });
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
        heartbeat: true,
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

  private onFrame(env: Envelope, sock?: net.Socket): void {
    if (env.kind === "request") {
      // 请求与它所属的连接绑定：重连后旧请求的响应只写旧 socket（已销毁则丢弃）。
      void this.handle(env, sock).catch(() => undefined);
    } else if (env.kind === "cancel") {
      this.active.get(env.id)?.markCancelled();
    } else if (env.kind === "ping") {
      void this.write(pongEnvelope(env.id), sock).catch(() => undefined);
    }
  }

  private async handle(env: Envelope, sock?: net.Socket): Promise<void> {
    const payload = (env.payload ?? {}) as any;
    const ctx = new CallContext(env.trace_id, payload.run_id ?? "", payload.idempotency_key ?? "", payload.roles ?? []);
    this.active.set(env.id, ctx);
    let reply: Envelope;
    try {
      reply = await this.dispatch(env, ctx, sock);
    } catch (e) {
      reply = failureEnvelope(env.id, env.trace_id, "plugin_error", String(e));
    } finally {
      this.active.delete(env.id);
    }
    await this.write(reply, sock);
  }

  /**
   * 增量历史传输：带 history_base 时 messages 只是基准之后的新增后缀，
   * 用缓存重建全量再交给模型层（业务实现零感知）。定义性全量发送建立基准；
   * 缓存未命中抛错（消息里含 history_miss），内核会全量重发。
   */
  private rebuildMessages(payload: any, sent: Message[]): Message[] {
    const base = payload?.history_base;
    if (!base || typeof base.id !== "string") {
      return sent;
    }
    const cached = this.historyCache.get(base.id);
    let full: Message[];
    if (base.defining === true) {
      full = sent; // 定义性全量：messages 即基准
    } else if (cached && cached.length === base.count) {
      full = [...cached, ...sent];
    } else {
      throw new Error(`history_miss: unknown history base ${base.id}`);
    }
    this.historyCache.delete(base.id);
    this.historyCache.set(base.id, full); // LRU：重置插入序
    while (this.historyCache.size > 8) {
      this.historyCache.delete(this.historyCache.keys().next().value as string);
    }
    return full;
  }

  private rebuildHistory(payload: any): import("./model").LlmRequest {
    const sent = parseLlmRequest(payload);
    const full = this.rebuildMessages(payload, sent.messages);
    // status_bar/params/response_format 不进历史缓存：它们是每步独立字段，重建时原样带上。
    return {
      messages: full,
      tools: sent.tools,
      status_bar: sent.status_bar,
      params: sent.params,
      response_format: sent.response_format,
    };
  }

  private async dispatch(env: Envelope, ctx: CallContext, sock?: net.Socket): Promise<Envelope> {
    const payload = (env.payload ?? {}) as any;
    // 内核在请求帧上带绝对 deadline_ms：已过期直接拒绝，不开始工作。
    if (typeof env.deadline_ms === "number" && Date.now() > env.deadline_ms) {
      return failureEnvelope(env.id, env.trace_id, "deadline_exceeded", "request deadline passed before dispatch");
    }
    if (env.slot === "llm" && env.method === "complete" && this.llm) {
      const request = this.rebuildHistory(payload);
      if (supportsStreaming(this.llm)) {
        let seq = 0;
        const send = (payload: any) => {
          void this.write(eventEnvelope(env.id, "llm.delta", { seq: seq++, ...payload }), sock);
        };
        const deltas = {
          text: (delta: string) => send({ text: delta }),
          reasoning: (delta: string) => send({ reasoning: delta }),
          toolCall: (delta: unknown) => send({ tool_call: delta }),
        };
        const resp = await completeWith(this.llm, ctx, request, deltas);
        return responseEnvelope(env.id, env.trace_id, {
          message: resp.message,
          total_tokens: resp.total_tokens ?? 0,
          usage: resp.usage ?? null,
          finish_reason: resp.finish_reason ?? null,
          structured: resp.structured ?? null,
        });
      }
      const resp = await completeWith(this.llm, ctx, request);
      return responseEnvelope(env.id, env.trace_id, {
        message: resp.message,
        total_tokens: resp.total_tokens ?? 0,
        usage: resp.usage ?? null,
        finish_reason: resp.finish_reason ?? null,
        structured: resp.structured ?? null,
      });
    }
    if (env.slot === "tools" && env.method === "invoke") {
      const tool = this.tools.get(payload.name ?? "");
      if (!tool) {
        return failureEnvelope(env.id, env.trace_id, "unknown_tool", `no such tool: ${payload.name}`);
      }
      const result = await tool.invoke(ctx, payload.arguments);
      return responseEnvelope(env.id, env.trace_id, {
        content: result.content,
        is_error: result.is_error,
        ...(result.parts && result.parts.length ? { parts: result.parts } : {}),
      });
    }
    if (env.slot === "context" && env.method === "assemble" && this.context) {
      const history = this.rebuildMessages(payload, payload.messages ?? []);
      const messages = await this.context.assemble(
        payload.system ?? null, history, payload.memory_notes ?? [],
        Number(payload.budget_chars ?? 0));
      return responseEnvelope(env.id, env.trace_id, { messages });
    }
    if (env.slot === "planner" && env.method === "plan" && this.planner) {
      return responseEnvelope(env.id, env.trace_id, { steps: await this.planner.plan(payload.goal ?? "") });
    }
    if (env.slot === "tracer" && env.method === "span" && this.tracer) {
      await this.tracer.span(ctx, payload.name ?? "", payload.detail ?? "");
      return responseEnvelope(env.id, env.trace_id, { ok: true });
    }
    if (env.slot === "guardrails" && env.method === "check" && this.guardrail) {
      const r = await this.guardrail.check(ctx, payload.stage ?? "", payload.payload);
      if (!r || (r.verdict !== "allow" && r.verdict !== "block")) {
        return failureEnvelope(env.id, env.trace_id, "bad_verdict",
          "guardrail must return {verdict: allow|block}");
      }
      return responseEnvelope(env.id, env.trace_id, { verdict: r.verdict, reason: r.reason ?? "" });
    }
    if (env.slot === "evals" && env.method === "evaluate" && this.evaluator) {
      const r = await this.evaluator.evaluate(payload.expected ?? "", payload.actual ?? "");
      return responseEnvelope(env.id, env.trace_id, { passed: Boolean(r.passed), detail: r.detail ?? "" });
    }
    if (env.slot === "memory" && this.memory) {
      if (env.method === "remember") {
        await this.memory.remember(payload.key ?? "", payload.value ?? "");
        return responseEnvelope(env.id, env.trace_id, { ok: true });
      }
      if (env.method === "recall") {
        return responseEnvelope(env.id, env.trace_id, { notes: await this.memory.recall(payload.query ?? "") });
      }
    }
    if (env.slot === "sandbox" && env.method === "exec" && this.sandbox) {
      const out = await this.sandbox.exec(payload.command ?? "");
      return responseEnvelope(env.id, env.trace_id, {
        stdout: out.stdout ?? "", stderr: out.stderr ?? "", exit_code: Number(out.exit_code ?? -1),
      });
    }
    if (env.slot === "state_store" && this.stateStore) {
      if (env.method === "save_run") {
        await this.stateStore.saveRun(payload.state ?? {});
        return responseEnvelope(env.id, env.trace_id, { ok: true });
      }
      if (env.method === "load_run") {
        const state = await this.stateStore.loadRun(payload.run_id ?? "");
        const resp: any = {};
        if (state !== null && state !== undefined) resp.state = state;
        return responseEnvelope(env.id, env.trace_id, resp);
      }
      if (env.method === "save_scratch") {
        await this.stateStore.saveScratch(payload.session_id ?? "", payload.scratch ?? {});
        return responseEnvelope(env.id, env.trace_id, { ok: true });
      }
      if (env.method === "load_scratch") {
        const scratch = await this.stateStore.loadScratch(payload.session_id ?? "");
        const resp: any = {};
        if (scratch !== null && scratch !== undefined) resp.scratch = scratch;
        return responseEnvelope(env.id, env.trace_id, resp);
      }
    }
    if (env.slot === "permission" && env.method === "check" && this.permission) {
      const verdict = await this.permission.check(ctx, payload.tool ?? "", payload.side_effect ?? "read", payload.args);
      return responseEnvelope(env.id, env.trace_id, { decision: verdict.decision, reason: verdict.reason });
    }
    if (env.slot === "hooks") {
      const phase = payload.phase ?? "before";
      if (env.method === "on_memory_read") {
        // 顺序串联全部 hooks 的过滤结果，最后统一返回（修复旧实现首个 hook 即 return 的漏调缺陷）。
        let results = payload.results ?? [];
        for (const h of this.hooks) {
          const r = await h.onMemoryRead?.(ctx, payload.query ?? "", results);
          if (Array.isArray(r)) {
            results = r;
          }
        }
        return responseEnvelope(env.id, env.trace_id, { results });
      }
      for (const h of this.hooks) {
        if (env.method === "on_run") {
          const r = await h.onRun?.(ctx, phase, payload.input ?? "", payload.status ?? "",
            Number(payload.steps ?? 0), payload.answer_preview ?? "");
          if (r && phase === "before") {
            return responseEnvelope(env.id, env.trace_id, { intercept: String(r) });
          }
        } else if (env.method === "on_llm") {
          const r = await h.onLlm?.(ctx, phase, payload.messages, payload.tools, payload.response_preview ?? "");
          if (phase === "before") {
            if (typeof r === "string") {
              return responseEnvelope(env.id, env.trace_id, { intercept: r });
            }
            if (r && typeof r === "object" && "messages" in r) {
              return responseEnvelope(env.id, env.trace_id, r);
            }
          }
        } else if (env.method === "on_tool") {
          const r = await h.onTool(ctx, phase, payload.tool ?? "", payload.call_id ?? "",
            payload.arguments, payload.content_preview ?? "", Boolean(payload.is_error));
          if (r && phase === "before") {
            return responseEnvelope(env.id, env.trace_id, { intercept: String(r) });
          }
        } else if (env.method === "on_context") {
          const r = await h.onContext?.(ctx, payload.messages, payload.tools, payload.status_bar ?? null);
          if (typeof r === "string" && phase === "before") {
            return responseEnvelope(env.id, env.trace_id, { intercept: r });
          }
          if (r && typeof r === "object" && "messages" in r) {
            return responseEnvelope(env.id, env.trace_id, r);
          }
        } else if (env.method === "on_memory_write") {
          const r = await h.onMemoryWrite?.(ctx, payload.source ?? "", payload.key ?? "", payload.value ?? "");
          if (r) {
            return responseEnvelope(env.id, env.trace_id, { intercept: String(r) });
          }
        } else if (env.method === "on_suspend") {
          await h.onSuspend?.(ctx, payload.reason ?? "");
        } else if (env.method === "on_resume") {
          await h.onResume?.(ctx, Boolean(payload.approved));
        }
      }
      return responseEnvelope(env.id, env.trace_id, { ok: true });
    }
    return failureEnvelope(env.id, env.trace_id, "unsupported", `${env.slot}.${env.method}`);
  }

  close(): void {
    this.sock?.destroy();
    this.sock = undefined;
  }
}
