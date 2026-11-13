/** ControlClient 的请求形状与响应解析测试（进程内假基座）。 */
import * as net from "net";
import assert from "node:assert/strict";
import test from "node:test";

import { AgentException, AgentKit, ControlClient, RunResult } from "../src/entry";
import { Envelope, FrameReader, encodeFrame, failureEnvelope, helloAck, responseEnvelope } from "../src/protocol";

function requestFrame(id: string, method: string, payload: unknown): Envelope {
  return { v: 1, id, kind: "request", slot: "agent", method, trace_id: "", payload };
}

interface FakeControl {
  port: number;
  requests: Envelope[];
}

function fakeControlBase(onRequest: (req: Envelope) => Envelope | null): Promise<FakeControl> {
  return new Promise((resolveServer) => {
    const server = net.createServer();
    const requests: Envelope[] = [];
    server.unref(); // 测试结束不因挂着的监听 socket 阻止进程退出
    server.listen(0, "127.0.0.1", () => {
      const port = (server.address() as net.AddressInfo).port;
      server.on("connection", (sock) => {
        sock.setNoDelay(true);
        const reader = new FrameReader();
        sock.on("data", (chunk: Buffer) => {
          for (const env of reader.push(chunk)) {
            if (env.kind === "hello") {
              sock.write(encodeFrame(helloAck(env.id, { accepted: [] })));
              continue;
            }
            if (env.kind !== "request") {
              continue;
            }
            requests.push(env);
            const reply = onRequest(env);
            if (reply) {
              sock.write(encodeFrame(reply));
            }
            if (env.method === "shutdown") {
              sock.end();
            }
          }
        });
      });
      resolveServer({ port, requests });
    });
  });
}

test("run sends input/profile/session and parses the result", async () => {
  const base = await fakeControlBase((req) =>
    responseEnvelope(req.id, "", {
      run_id: "r-1",
      session_id: "s-1",
      status: "finished",
      answer: "hello back",
      steps: 2,
      events: [{ type: "run_started", run_id: "r-1" }],
      resume_token: null,
      suspended_reason: null,
    }));

  const client = await ControlClient.connect("127.0.0.1", base.port);
  try {
    const r: RunResult = await client.run("hello", { profile: "worker", sessionId: "s-9", roles: ["operator"] });
    const req = base.requests[0];
    const payload = req.payload as any;
    assert.equal(req.slot, "agent");
    assert.equal(req.method, "run");
    assert.equal(payload.input, "hello");
    assert.equal(payload.profile, "worker");
    assert.equal(payload.session_id, "s-9");
    assert.deepEqual(payload.roles, ["operator"], "roles 应进入 run 请求");

    assert.equal(r.finished(), true);
    assert.equal(r.answer, "hello back");
    assert.equal(r.runId, "r-1");
    assert.equal(r.steps, 2);
    assert.equal(r.events.length, 1);
    assert.equal(r.resumeToken, null);
  } finally {
    await client.shutdown();
    client.close();
  }
});

test("error responses map to AgentException", async () => {
  const base = await fakeControlBase((req) => failureEnvelope(req.id, "", "bad_request", "input is required"));
  const client = await ControlClient.connect("127.0.0.1", base.port);
  try {
    await assert.rejects(() => client.run("x"), (e: unknown) => e instanceof AgentException && e.code === "bad_request");
  } finally {
    client.close();
  }
});

test("listRuns returns payload from agent.list_runs", async () => {
  const base = await fakeControlBase((req) => {
    assert.equal(req.method, "list_runs");
    return responseEnvelope(req.id, "", {
      runs: [{ run_id: "r-1", profile: "default", depth: 0,
               parent_run_id: null, session_id: "s-1", status: "running", steps: 3 }],
    });
  });
  const client = await ControlClient.connect("127.0.0.1", base.port);
  try {
    const payload = await client.listRuns();
    assert.equal(payload.runs[0].run_id, "r-1");
    assert.equal(payload.runs[0].status, "running");
  } finally {
    client.close();
  }
});

test("suspended helpers on RunResult", () => {
  const r = new RunResult({
    run_id: "r", session_id: "s", status: "suspended", answer: null, steps: 1,
    events: [], resume_token: "r:n", suspended_reason: "save_note wants to write",
  });
  assert.equal(r.suspended(), true);
  assert.equal(r.finished(), false);
  assert.equal(r.resumeToken, "r:n");
});

test("AgentKit.evaluate aggregates pass metrics with rule and judge", async () => {
  const answers = ["echo: hello", "echo: hello", "wrong", "wrong"];
  // profile 透传是"评的是目标 agent"的前提——历史缺陷正是 profile 被丢掉
  const seenProfiles: (string | undefined)[] = [];
  const stub = { run: (_input: string, options?: { profile?: string }) => {
    seenProfiles.push(options?.profile);
    return Promise.resolve(new RunResult({
      run_id: "r", session_id: "s", status: "finished",
      answer: answers.shift() ?? "", steps: 2, events: [], resume_token: null,
    }));
  } };
  const judgeCalls: string[] = [];
  const report = await (AgentKit.prototype as any).evaluate.call(
    stub,
    [
      { name: "rule", input: "hello", expect: "exact:echo: hello", profile: "" },
      { name: "open", input: "poem", expect: "judge:须押韵", profile: "writer" },
    ],
    2,
    (criteria: string, answer: string) => { judgeCalls.push(criteria); return answer === "echo: hello"; },
  );
  assert.equal(report.summary.pass_at_k, 0.5);
  assert.equal(report.summary.pass_hat_k, 0.5);
  assert.equal(report.summary.tasks, 2);
  assert.equal(report.summary.runs, 4);
  assert.equal(judgeCalls.length, 2);
  // profile 透传:空串视同未设置(回退调用方默认 undefined),声明了的用任务自己的
  assert.deepEqual(seenProfiles, [undefined, undefined, "writer", "writer"]);
  assert.equal(report.tasks[0].pass_hat_k, 1.0);
  assert.equal(report.tasks[1].pass_hat_k, 0.0);
});

test("AgentKit.evaluate rule matching trims actual output but not expected", async () => {
  // 三语言 + 内核一致语义:exact 只忽略实际输出首尾空白,期望值按字面比较;
  // 缺省 contains 也基于 trim 后的实际输出。
  const answers = [" abc \n", "abc", " foo ", "foo"];
  const stub = { run: () => Promise.resolve(new RunResult({
    run_id: "r", session_id: "s", status: "finished",
    answer: answers.shift() ?? "", steps: 1, events: [], resume_token: null,
  })) };
  const report = await (AgentKit.prototype as any).evaluate.call(
    stub,
    [
      { name: "exact-trims-actual", input: "a", expect: "exact:abc" },
      { name: "exact-keeps-needle", input: "b", expect: "exact: abc " },
      { name: "default-trims-actual", input: "c", expect: " foo " },
      { name: "default-contains", input: "d", expect: "foo" },
    ],
    1,
  );
  assert.equal(report.tasks[0].runs[0].pass, true);
  assert.equal(report.tasks[1].runs[0].pass, false);
  assert.equal(report.tasks[2].runs[0].pass, false);
  assert.equal(report.tasks[3].runs[0].pass, true);
});
