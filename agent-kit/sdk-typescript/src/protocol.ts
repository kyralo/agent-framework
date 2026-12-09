/** 消息管线的线上协议：帧编解码与 Envelope，与 Rust 侧 `transport` 一一对应。
 * 帧 = 4 字节大端长度 + UTF-8 JSON。零运行时依赖。 */

export const VERSION = 1;
export const MAX_FRAME = 16 * 1024 * 1024;

export type Kind = "hello" | "hello_ack" | "request" | "response" | "event" | "cancel" | "ping" | "pong";

export interface ErrorBody {
  code: string;
  message: string;
}

/** 线上每一帧的外层结构。字段名与 Rust 侧一致（snake_case）。 */
export interface Envelope {
  v: number;
  id: string;
  kind: Kind;
  slot: string;
  method: string;
  trace_id: string;
  payload: unknown;
  error?: ErrorBody | null;
  deadline_ms?: number | null;
  /** 事件帧的总线单调序号（仅 kind = event）；断线补发去重用。 */
  seq?: number | null;
}

export function helloEnvelope(id: string, payload: unknown): Envelope {
  return { v: VERSION, id, kind: "hello", slot: "", method: "", trace_id: "", payload };
}

export function helloAck(id: string, payload: unknown): Envelope {
  return { v: VERSION, id, kind: "hello_ack", slot: "", method: "", trace_id: "", payload };
}

export function requestEnvelope(id: string, slot: string, method: string, traceId: string, payload: unknown): Envelope {
  return { v: VERSION, id, kind: "request", slot, method, trace_id: traceId, payload };
}

export function responseEnvelope(id: string, traceId: string, payload: unknown): Envelope {
  return { v: VERSION, id, kind: "response", slot: "", method: "", trace_id: traceId, payload };
}

export function failureEnvelope(id: string, traceId: string, code: string, message: string): Envelope {
  return { v: VERSION, id, kind: "response", slot: "", method: "", trace_id: traceId, payload: null, error: { code, message } };
}

/** 取消帧：id 是要取消的请求 id。 */
export function cancelEnvelope(id: string): Envelope {
  return { v: VERSION, id, kind: "cancel", slot: "", method: "", trace_id: "", payload: null };
}

/** 流式增量事件帧：id 是它所属的请求 id。 */
export function eventEnvelope(id: string, method: string, payload: unknown): Envelope {
  return { v: VERSION, id, kind: "event", slot: "", method, trace_id: "", payload };
}

/** 带总线序号的事件帧：客户端按 seq 去重/补发。 */
export function eventSeqEnvelope(id: string, method: string, payload: unknown, seq: number): Envelope {
  return { v: VERSION, id, kind: "event", slot: "", method, trace_id: "", payload, seq };
}

/** 心跳应答：id 与对应 ping 相同。 */
export function pongEnvelope(id: string): Envelope {
  return { v: VERSION, id, kind: "pong", slot: "", method: "", trace_id: "", payload: null };
}

export function encodeFrame(env: Envelope): Buffer {
  const body = Buffer.from(JSON.stringify(env), "utf-8");
  if (body.length > MAX_FRAME) {
    throw new Error(`frame too large: ${body.length} bytes`);
  }
  const head = Buffer.alloc(4);
  head.writeUInt32BE(body.length, 0);
  return Buffer.concat([head, body]);
}

/** 从 TCP 流的 chunk 里切出完整帧；不足一帧的部分留到下一个 chunk。 */
export class FrameReader {
  private buf: Buffer = Buffer.alloc(0);

  push(chunk: Buffer): Envelope[] {
    this.buf = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk]);
    const out: Envelope[] = [];
    while (this.buf.length >= 4) {
      const n = this.buf.readUInt32BE(0);
      if (n > MAX_FRAME) {
        throw new Error(`bad frame length: ${n}`);
      }
      if (this.buf.length < 4 + n) {
        break;
      }
      const body = this.buf.subarray(4, 4 + n);
      this.buf = this.buf.subarray(4 + n);
      out.push(JSON.parse(body.toString("utf-8")) as Envelope);
    }
    return out;
  }
}
