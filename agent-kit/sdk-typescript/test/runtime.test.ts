/** PluginRuntime 的管线行为测试：握手能力上报、并发执行、取消传播、流式增量。 */
import * as net from "net";
import assert from "node:assert/strict";
import test from "node:test";

import {
  CallContext, DeltaEmitter, Envelope, FrameReader, LlmProvider, LlmRequest,
  LlmResponse, Message, PluginRuntime, Tool, ToolResult, ToolSpec,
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
