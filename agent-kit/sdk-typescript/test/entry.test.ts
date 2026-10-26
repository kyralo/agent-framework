/** ControlClient 的请求形状与响应解析测试（进程内假基座）。 */
import * as net from "net";
import assert from "node:assert/strict";
import test from "node:test";

import { AgentException, ControlClient, RunResult } from "../src/entry";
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

test("suspended helpers on RunResult", () => {
  const r = new RunResult({
    run_id: "r", session_id: "s", status: "suspended", answer: null, steps: 1,
    events: [], resume_token: "r:n", suspended_reason: "save_note wants to write",
  });
  assert.equal(r.suspended(), true);
  assert.equal(r.finished(), false);
  assert.equal(r.resumeToken, "r:n");
});
