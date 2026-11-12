/** PluginRuntime 的管线行为测试：握手能力上报、并发执行、取消传播、流式增量。 */
import * as net from "net";
import assert from "node:assert/strict";
import test from "node:test";

import {
  CallContext, DeltaEmitter, Envelope, FrameReader, Hook, LlmProvider, LlmRequest,
  LlmResponse, Message, PluginRuntime, Tool, ToolResult, ToolSpec, Verdict,
  assistant, encodeFrame, toolOk,
} from "../src";

interface FrameSock {
  sock: net.Socket;
  frames: Envelope[];
  waiters: ((e: Envelope) => void)[];
}

function frameSock(sock: net.Socket): FrameSock {
  const fs: FrameSock = { sock, frames: [], waiters: [] };
  const reader = new FrameReader();
  sock.on("data", (chunk: Buffer) => {
    for (const env of reader.push(chunk)) {
      const waiter = fs.waiters.shift();
      if (waiter) {
        waiter(env);
      } else {
        fs.frames.push(env);
      }
    }
  });
  return fs;
}

function nextFrame(fs: FrameSock, timeoutMs = 8000): Promise<Envelope> {
  const pending = fs.frames.shift();
  if (pending) {
    return Promise.resolve(pending);
  }
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("frame timeout")), timeoutMs);
    fs.waiters.push((e) => {
      clearTimeout(timer);
      resolve(e);
    });
  });
}

function send(fs: FrameSock, env: Envelope): void {
  fs.sock.write(encodeFrame(env));
}

function requestFrame(id: string, slot: string, method: string, payload: unknown): Envelope {
  return { v: 1, id, kind: "request", slot, method, trace_id: "t", payload };
}

/** 假基座：接受一条连接，完成 hello/ack（全部接受），把 socket 交给测试逻辑。 */
function withFakeBase(body: (fs: FrameSock, hello: any) => Promise<void>): Promise<{ port: number; hello: () => any; close: () => void }> {
  return new Promise((resolveServer) => {
    const server = net.createServer();
    let helloPayload: any = null;
    server.unref(); // 测试结束不因挂着的监听 socket 阻止进程退出
    server.listen(0, "127.0.0.1", () => {
      const port = (server.address() as net.AddressInfo).port;
      server.once("connection", (sock) => {
        sock.setNoDelay(true);
        const fs = frameSock(sock);
        void (async () => {
          const hello = await nextFrame(fs);
          helloPayload = hello.payload;
          send(fs, {
            v: 1, id: hello.id, kind: "hello_ack", slot: "", method: "", trace_id: "",
            payload: {
              accepted: [{ slot: "*", mode: "add" }],
              rejected: [],
              capabilities: { multiplex: true, cancel: true, streaming: true },
              max_in_flight: 16,
            },
          });
          await body(fs, helloPayload);
        })().catch(() => sock.destroy());
      });
      resolveServer({ port, hello: () => helloPayload, close: () => server.close() });
    });
  });
}

function spec(name: string): ToolSpec {
  return { name, description: "", parameters: { type: "object" }, side_effect: "read", timeout_ms: 30000 };
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

test("handshake declares capabilities and implements", async () => {
  const llm: LlmProvider = {
    name: () => "t",
    complete: () => ({ message: assistant("ok") }),
    streaming: () => true,
  };
  const tool: Tool = { spec: () => spec("x"), invoke: () => toolOk("x") };

  const base = await withFakeBase(async () => {
    await sleep(300);
  });
  const plugin = new PluginRuntime({ name: "t", llm, tools: [tool], maxInFlight: 16 });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  try {
    const hello = base.hello();
    assert.equal(hello.plugin, "t");
    assert.equal(hello.capabilities.multiplex, true);
    assert.equal(hello.capabilities.cancel, true);
    assert.equal(hello.capabilities.streaming, true);
    assert.equal(hello.max_in_flight, 16);
    assert.deepEqual(hello.implements.map((i: any) => i.slot), ["llm", "tools"]);
  } finally {
    plugin.close();
    base.close();
  }
});

test("requests execute concurrently", async () => {
  let inFlight = 0;
  let peak = 0;
  const slow: Tool = {
    spec: () => spec("slow"),
    invoke: async () => {
      inFlight += 1;
      peak = Math.max(peak, inFlight);
      await sleep(300);
      inFlight -= 1;
      return toolOk("done");
    },
  };

  const base = await withFakeBase(async (fs) => {
    send(fs, requestFrame("q1", "tools", "invoke", { name: "slow" }));
    send(fs, requestFrame("q2", "tools", "invoke", { name: "slow" }));
    const ids = new Set<string>();
    while (ids.size < 2) {
      const env = await nextFrame(fs);
      if (env.kind === "response") {
        ids.add(env.id);
      }
    }
  });

  const plugin = new PluginRuntime({ name: "t", tools: [slow] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  plugin.serve();
  await sleep(700);
  plugin.close();
  base.close();
  assert.equal(peak, 2, "300ms 的慢工具应并发执行，而不是排队");
});

test("cancel frame marks the call context", async () => {
  const observed: boolean[] = [];
  const polling: Tool = {
    spec: () => spec("poll"),
    invoke: async (ctx: CallContext) => {
      const deadline = Date.now() + 5000;
      while (!ctx.cancelled() && Date.now() < deadline) {
        await sleep(10);
      }
      observed.push(ctx.cancelled());
      return toolOk(`cancelled=${ctx.cancelled()}`);
    },
  };

  const base = await withFakeBase(async (fs) => {
    send(fs, requestFrame("q1", "tools", "invoke", { name: "poll" }));
    await sleep(150);
    send(fs, { v: 1, id: "q1", kind: "cancel", slot: "", method: "", trace_id: "", payload: null });
    await nextFrame(fs);
  });

  const plugin = new PluginRuntime({ name: "t", tools: [polling] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  plugin.serve();
  await sleep(700);
  plugin.close();
  base.close();
  assert.deepEqual(observed, [true], "工具应观察到取消标志");
});

test("streaming deltas arrive before the response", async () => {
  const streamer: LlmProvider = {
    name: () => "t",
    streaming: () => true,
    complete: () => ({ message: assistant("final") }),
    completeStream: (_ctx, _req, deltas: DeltaEmitter): LlmResponse => {
      deltas.text("alpha");
      deltas.text("beta");
      return { message: assistant("final") };
    },
  };

  const frames: Envelope[] = [];
  const base = await withFakeBase(async (fs) => {
    send(fs, requestFrame("q1", "llm", "complete", { messages: [{ role: "user", content: "hi" }], tools: [] }));
    for (let i = 0; i < 3; i++) {
      frames.push(await nextFrame(fs));
    }
  });

  const plugin = new PluginRuntime({ name: "t", llm: streamer });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  plugin.serve();
  await sleep(500);
  plugin.close();
  base.close();

  assert.equal(frames.length, 3, "两条增量 + 一条响应");
  assert.equal(frames[0].kind, "event");
  assert.equal(frames[0].method, "llm.delta");
  assert.equal(frames[0].id, "q1");
  assert.deepEqual(frames[0].payload, { seq: 0, text: "alpha" });
  assert.deepEqual(frames[1].payload, { seq: 1, text: "beta" });
  assert.equal(frames[2].kind, "response");
  assert.equal((frames[2].payload as any).message.content, "final");
});

test("unknown tool is an error response", async () => {
  let code: string | undefined;
  const base = await withFakeBase(async (fs) => {
    send(fs, requestFrame("q1", "tools", "invoke", { name: "ghost" }));
    const env = await nextFrame(fs);
    code = env.error?.code;
  });

  const tool: Tool = { spec: () => spec("real"), invoke: () => toolOk("x") };
  const plugin = new PluginRuntime({ name: "t", tools: [tool] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  plugin.serve();
  await sleep(300);
  plugin.close();
  base.close();
  assert.equal(code, "unknown_tool");
});

test("incremental history is rebuilt transparently", async () => {
  const providerSaw: Message[][] = [];
  const recorder: LlmProvider = {
    name: () => "t",
    complete: (_ctx, request) => {
      providerSaw.push(request.messages);
      return { message: assistant("ok") };
    },
  };

  const base = await withFakeBase(async (fs) => {
    send(fs, requestFrame("q1", "llm", "complete", {
      history_base: { id: "h1", count: 3, defining: true },
      messages: [
        { role: "system", content: "sys" },
        { role: "user", content: "go" },
        { role: "assistant", content: "hi" },
      ],
      tools: [],
    }));
    await nextFrame(fs); // 内核对 llm 是串行调用：逐个请求-响应
    send(fs, requestFrame("q2", "llm", "complete", {
      history_base: { id: "h1", count: 3 },
      messages: [{ role: "tool", content: "tool said", tool_call_id: "c1" }],
      tools: [],
    }));
    await nextFrame(fs);
    send(fs, requestFrame("q3", "llm", "complete", {
      history_base: { id: "hX", count: 3 },
      messages: [{ role: "user", content: "new" }],
      tools: [],
    }));
    for (let i = 0; i < 3; i++) {
      await nextFrame(fs);
    }
  });

  const plugin = new PluginRuntime({ name: "t", llm: recorder });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  plugin.serve();
  await sleep(500);
  plugin.close();
  base.close();

  assert.equal(providerSaw.length, 2, "history_miss 不应到达模型层");
  assert.equal(providerSaw[0].length, 3, "定义性全量原样到达");
  assert.equal(providerSaw[1].length, 4, "增量后缀拼在缓存基准之后");
  assert.equal(providerSaw[1][3].role, "tool");
});

// ---------------------------------------------------------------- permission / hooks 经管线

test("handshake advertises permission and hooks slots", async () => {
  const permission = { check: () => Verdict.allow() };
  const hook: Hook = { onTool: () => null };
  const base = await withFakeBase(async () => {
    await sleep(200);
  });
  const plugin = new PluginRuntime({ name: "t", permission, hooks: [hook] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  try {
    const slots = base.hello().implements.map((i: any) => i.slot);
    assert.deepEqual(slots, ["permission", "hooks"]);
  } finally {
    plugin.close();
    base.close();
  }
});

test("permission.check dispatch returns the verdict", async () => {
  const permission = {
    check: (_ctx: CallContext, tool: string, sideEffect: string) => {
      assert.equal(tool, "file_write");
      assert.equal(sideEffect, "write");
      return Verdict.ask("needs approval");
    },
  };
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    send(fs, requestFrame("q1", "permission", "check",
      { tool: "file_write", side_effect: "write", args: {}, roles: [] }));
    const reply = (await nextFrame(fs)) as Envelope;
    assert.equal(reply.kind, "response");
    assert.equal((reply.payload as any).decision, "ask");
    assert.equal((reply.payload as any).reason, "needs approval");
  });
  const plugin = new PluginRuntime({ name: "t", permission });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  plugin.close();
  base.close();
});

test("hook before_tool intercepts and after_tool acks", async () => {
  const seen: string[] = [];
  const hook: Hook = {
    onTool: (_ctx: CallContext, phase: "before" | "after", tool: string) => {
      seen.push(`${phase}:${tool}`);
      return phase === "before" ? "blocked by policy" : null;
    },
  };
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    send(fs, requestFrame("q1", "hooks", "on_tool",
      { phase: "before", tool: "shout", call_id: "c1", arguments: {}, is_error: false }));
    const r1 = (await nextFrame(fs)) as Envelope;
    assert.equal((r1.payload as any).intercept, "blocked by policy");
    send(fs, requestFrame("q2", "hooks", "on_tool",
      { phase: "after", tool: "shout", call_id: "c1", content_preview: "hi", is_error: false }));
    const r2 = (await nextFrame(fs)) as Envelope;
    assert.equal((r2.payload as any).ok, true);
  });
  const plugin = new PluginRuntime({ name: "t", hooks: [hook] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  assert.deepEqual(seen, ["before:shout", "after:shout"]);
  plugin.close();
  base.close();
});

test("hook on_run intercepts and on_llm rewrites", async () => {
  const hook: Hook = {
    onTool: () => null,
    onRun: (_ctx: CallContext, phase: "before" | "after", input?: string) => (phase === "before" && input === "bad" ? "quota exceeded" : null),
    onLlm: (_ctx: CallContext, phase: "before" | "after", messages?: unknown) =>
      phase === "before"
        ? { messages: [{ role: "system", content: "[INJECTED]" }, ...(messages as unknown[])] }
        : null,
  };
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    send(fs, requestFrame("q1", "hooks", "on_run",
      { phase: "before", input: "bad" }));
    const r1 = (await nextFrame(fs)) as Envelope;
    assert.equal((r1.payload as any).intercept, "quota exceeded");

    send(fs, requestFrame("q2", "hooks", "on_run",
      { phase: "after", status: "finished", steps: 2, answer_preview: "ok" }));
    const r2 = (await nextFrame(fs)) as Envelope;
    assert.equal((r2.payload as any).ok, true);

    send(fs, requestFrame("q3", "hooks", "on_llm",
      { phase: "before", messages: [{ role: "user", content: "hi" }], tools: [] }));
    const r3 = (await nextFrame(fs)) as Envelope;
    const msgs = (r3.payload as any).messages;
    assert.equal(msgs[0].content, "[INJECTED]");
    assert.equal(msgs.length, 2);
  });
  const plugin = new PluginRuntime({ name: "t", hooks: [hook] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  plugin.close();
  base.close();
});

test("hook on_context / on_memory_* / on_suspend / on_resume dispatch", async () => {
  const calls: string[] = [];
  const hook: Hook = {
    onTool: () => null,
    onContext: (_ctx, messages) => {
      calls.push("context");
      return { messages: [{ role: "system", content: "[CTX]" }, ...(messages as unknown[])] };
    },
    onMemoryWrite: (_ctx, source) => {
      calls.push(`memory_write:${source}`);
      return source === "model" ? "privacy" : null;
    },
    onMemoryRead: (_ctx, _query, results) => {
      calls.push("memory_read");
      return (results ?? []).filter((r) => !String(r).includes("secret"));
    },
    onSuspend: () => calls.push("suspend"),
    onResume: () => calls.push("resume"),
  };
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    send(fs, requestFrame("q1", "hooks", "on_context",
      { phase: "before", messages: [{ role: "user", content: "hi" }], tools: [] }));
    const r1 = (await nextFrame(fs)) as Envelope;
    const m1 = (r1.payload as any).messages;
    assert.equal(m1[0].content, "[CTX]");
    assert.equal(m1.length, 2);

    send(fs, requestFrame("q2", "hooks", "on_memory_write", { source: "model", key: "k", value: "v" }));
    const r2 = (await nextFrame(fs)) as Envelope;
    assert.equal((r2.payload as any).intercept, "privacy");

    send(fs, requestFrame("q3", "hooks", "on_memory_write", { source: "engine", key: "k", value: "v" }));
    const r3 = (await nextFrame(fs)) as Envelope;
    assert.equal((r3.payload as any).ok, true);

    send(fs, requestFrame("q4", "hooks", "on_memory_read", { query: "q", results: ["ok", "secret"] }));
    const r4 = (await nextFrame(fs)) as Envelope;
    assert.deepEqual((r4.payload as any).results, ["ok"]);

    send(fs, requestFrame("q5", "hooks", "on_suspend", { reason: "approval" }));
    const r5 = (await nextFrame(fs)) as Envelope;
    assert.equal((r5.payload as any).ok, true);

    send(fs, requestFrame("q6", "hooks", "on_resume", { approved: true }));
    const r6 = (await nextFrame(fs)) as Envelope;
    assert.equal((r6.payload as any).ok, true);
  });
  const plugin = new PluginRuntime({ name: "t", hooks: [hook] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  assert.deepEqual(calls, ["context", "memory_write:model", "memory_write:engine", "memory_read", "suspend", "resume"]);
  plugin.close();
  base.close();
});

test("seven slot extensions register and dispatch", async () => {
  const calls: string[] = [];
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    send(fs, requestFrame("q1", "planner", "plan", { goal: "build" }));
    const r1 = (await nextFrame(fs)) as Envelope;
    assert.deepEqual((r1.payload as any).steps, ["step one", "step two"]);

    send(fs, requestFrame("q2", "memory", "recall", { query: "email" }));
    const r2 = (await nextFrame(fs)) as Envelope;
    assert.deepEqual((r2.payload as any).notes, ["a@b.c"]);

    send(fs, requestFrame("q3", "evals", "evaluate", { expected: "x", actual: "x" }));
    const r3 = (await nextFrame(fs)) as Envelope;
    assert.equal((r3.payload as any).passed, true);

    send(fs, requestFrame("q4", "sandbox", "exec", { command: "echo hi" }));
    const r4 = (await nextFrame(fs)) as Envelope;
    assert.equal((r4.payload as any).stdout, "hi\n");

    send(fs, requestFrame("q5", "context", "assemble",
      { system: null, messages: [{ role: "user", content: "hi" }], memory_notes: [], budget_chars: 100 }));
    const r5 = (await nextFrame(fs)) as Envelope;
    assert.equal((r5.payload as any).messages[0].content, "[CTX]");

    send(fs, requestFrame("q6", "state_store", "load_run", { run_id: "r-1" }));
    const r6 = (await nextFrame(fs)) as Envelope;
    assert.equal((r6.payload as any).state.run_id, "r-1");

    send(fs, requestFrame("q7", "state_store", "save_run", { state: { run_id: "r-1" } }));
    const r7 = (await nextFrame(fs)) as Envelope;
    assert.equal((r7.payload as any).ok, true);

    send(fs, requestFrame("q8", "tracer", "span", { name: "llm", detail: "d" }));
    const r8 = (await nextFrame(fs)) as Envelope;
    assert.equal((r8.payload as any).ok, true);
  });
  const plugin = new PluginRuntime({
    name: "t",
    planner: { plan: (goal) => { calls.push(`planner:${goal}`); return ["step one", "step two"]; } },
    memory: {
      remember: () => calls.push("memory"),
      recall: () => { calls.push("recall"); return ["a@b.c"]; },
    },
    evaluator: { evaluate: (e, a) => { calls.push("evals"); return { passed: e === a, detail: "match" }; } },
    sandbox: { exec: () => { calls.push("sandbox"); return { stdout: "hi\n", stderr: "", exit_code: 0 }; } },
    context: { assemble: (_s, history) => { calls.push("context"); return [{ role: "system", content: "[CTX]" }, ...(history as unknown[])]; } },
    stateStore: {
      saveRun: () => calls.push("save_run"),
      loadRun: (runId) => ({ run_id: runId }),
      saveScratch: () => calls.push("save_scratch"),
      loadScratch: () => null,
    },
    tracer: { span: (_c, name) => calls.push(`tracer:${name}`) },
  });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  const slots = base.hello().implements.map((i: any) => i.slot);
  for (const expected of ["planner", "memory", "evals", "sandbox", "context", "state_store", "tracer"]) {
    assert.ok(slots.includes(expected), `握手应声明 ${expected}: ${slots}`);
  }
  assert.deepEqual(calls.slice(0, 4), ["planner:build", "recall", "evals", "sandbox"]);
  assert.ok(calls.includes("context") && calls.includes("tracer:llm"));
  plugin.close();
  base.close();
});

test("expired deadline is rejected before dispatch", async () => {
  const base = await withFakeBase(async (fs) => {
    plugin.serve();
    const req = requestFrame("q1", "hooks", "on_tool",
      { phase: "before", tool: "x", call_id: "c" });
    req.deadline_ms = 1;
    send(fs, req);
    const reply = (await nextFrame(fs)) as Envelope;
    assert.equal((reply.error as any)?.code, "deadline_exceeded");
  });
  const plugin = new PluginRuntime({ name: "t", hooks: [{ onTool: () => null }] });
  await plugin.connect("127.0.0.1", base.port, undefined, 3000);
  await sleep(100);
  plugin.close();
  base.close();
});
