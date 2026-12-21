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
  const json = JSON.stringify(env);
  const bodyLen = Buffer.byteLength(json, "utf-8");
  if (bodyLen > MAX_FRAME) {
    throw new Error(`frame too large: ${bodyLen} bytes`);
  }
  const frame = Buffer.allocUnsafe(4 + bodyLen);
  frame.writeUInt32BE(bodyLen, 0);
  frame.write(json, 4, bodyLen, "utf-8");
  return frame;
}

/** 从 TCP 流的 chunk 里切出完整帧（O(N) 分块队列，避免大帧跨包时 Buffer.concat 的 O(N²) 拷贝）。 */
export class FrameReader {
  private chunks: Buffer[] = [];
  private offset = 0;
  private totalBytes = 0;

  private peekUInt32BE(): number {
    const first = this.chunks[0];
    if (first.length - this.offset >= 4) {
      return first.readUInt32BE(this.offset);
    }
    const tmp = Buffer.allocUnsafe(4);
    let copied = 0;
    let idx = 0;
    let off = this.offset;
    while (copied < 4) {
      const c = this.chunks[idx];
      const avail = Math.min(4 - copied, c.length - off);
      c.copy(tmp, copied, off, off + avail);
      copied += avail;
      idx += 1;
      off = 0;
    }
    return tmp.readUInt32BE(0);
  }

  private skipBytes(n: number): void {
    let rem = n;
    this.totalBytes -= n;
    while (rem > 0) {
      const first = this.chunks[0];
      const avail = first.length - this.offset;
      if (avail > rem) {
        this.offset += rem;
        return;
      }
      rem -= avail;
      this.chunks.shift();
      this.offset = 0;
    }
  }

  private takeBytes(n: number): Buffer {
    if (n === 0) {
      return Buffer.alloc(0);
    }
    const first = this.chunks[0];
    const avail = first.length - this.offset;
    if (avail >= n) {
      const slice = first.subarray(this.offset, this.offset + n);
      this.offset += n;
      this.totalBytes -= n;
      if (this.offset === first.length) {
        this.chunks.shift();
        this.offset = 0;
      }
      return slice;
    }
    const out = Buffer.allocUnsafe(n);
    let copied = 0;
    this.totalBytes -= n;
    while (copied < n) {
      const head = this.chunks[0];
      const take = Math.min(n - copied, head.length - this.offset);
      head.copy(out, copied, this.offset, this.offset + take);
      copied += take;
      this.offset += take;
      if (this.offset === head.length) {
        this.chunks.shift();
        this.offset = 0;
      }
    }
    return out;
  }

  push(chunk: Buffer): Envelope[] {
    if (chunk.length > 0) {
      this.chunks.push(chunk);
      this.totalBytes += chunk.length;
    }
    const out: Envelope[] = [];
    while (this.totalBytes >= 4) {
      const n = this.peekUInt32BE();
      if (n > MAX_FRAME) {
        throw new Error(`bad frame length: ${n}`);
      }
      if (this.totalBytes < 4 + n) {
        break;
      }
      this.skipBytes(4);
      const body = this.takeBytes(n);
      out.push(JSON.parse(body.toString("utf-8")) as Envelope);
    }
    return out;
  }
}
