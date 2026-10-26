/** 协议层测试：线上形状与帧切分。 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  Envelope, FrameReader, cancelEnvelope, encodeFrame, eventEnvelope,
  failureEnvelope, requestEnvelope,
} from "../src/protocol";

test("request serializes trace_id and deadline_ms", () => {
  const env = requestEnvelope("c7", "llm", "complete", "t-1", { a: 1 });
  env.deadline_ms = 12345;
  const d = JSON.parse(JSON.stringify(env));
  assert.equal(d.trace_id, "t-1");
  assert.equal(d.deadline_ms, 12345);
  assert.equal(d.kind, "request");
  assert.equal(d.slot, "llm");
});

test("undefined fields stay out of the wire form", () => {
  const env = requestEnvelope("r1", "agent", "run", "", {});
  const d = JSON.parse(JSON.stringify(env));
  assert.ok(!("deadline_ms" in d));
  assert.ok(!("error" in d));
});

test("cancel and event factories", () => {
  assert.deepEqual(cancelEnvelope("c9"), { v: 1, id: "c9", kind: "cancel", slot: "", method: "", trace_id: "", payload: null });
  const delta = eventEnvelope("c9", "llm.delta", { seq: 0 });
  assert.equal(delta.kind, "event");
  assert.equal(delta.method, "llm.delta");
});

test("failure envelope roundtrip", () => {
  const env = failureEnvelope("r2", "t", "bad_request", "input is required");
  const d = JSON.parse(JSON.stringify(env));
  assert.deepEqual(d.error, { code: "bad_request", message: "input is required" });
});

test("frame reader splits frames across chunks", () => {
  const reader = new FrameReader();
  const a = encodeFrame(requestEnvelope("q1", "tools", "invoke", "t", { text: "你好" }));
  const b = encodeFrame({ v: 1, id: "q2", kind: "response", slot: "", method: "", trace_id: "", payload: {} });
  const joined = Buffer.concat([a, b]);
  // 按奇数边界切两半，验证半帧缓存
  const frames: Envelope[] = [
    ...reader.push(joined.subarray(0, 7)),
    ...reader.push(joined.subarray(7)),
  ];
  assert.equal(frames.length, 2);
  assert.equal(frames[0].id, "q1");
  assert.deepEqual(frames[0].payload, { text: "你好" });
  assert.equal(frames[1].id, "q2");
});

test("oversized frame is rejected", () => {
  const reader = new FrameReader();
  const head = Buffer.alloc(4);
  head.writeUInt32BE(17 * 1024 * 1024, 0);
  assert.throws(() => reader.push(head));
  assert.throws(() => encodeFrame({ v: 1, id: "x", kind: "response", slot: "", method: "", trace_id: "", payload: "y".repeat(17 * 1024 * 1024) }));
});
