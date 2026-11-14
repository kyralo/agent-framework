/** PluginRuntime 经 TLS 连接基座的握手测试（openssl 生成自签名证书）。
 *  SDK 侧 tls/tlsInsecure 选项（R17）此前只有编译验证——本测试用 node 原生
 *  TLS 服务端验证真实 TLS 握手 + 协议握手帧双向流动。 */
import { spawnSync } from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import * as tlsLib from "tls";
import assert from "node:assert/strict";
import test from "node:test";

import {
  FrameReader, LlmProvider, LlmRequest, LlmResponse,
  PluginRuntime, assistant, encodeFrame, helloAck,
} from "../src";

function genSelfSigned(dir: string): { cert: string; key: string } {
  const cert = path.join(dir, "cert.pem");
  const key = path.join(dir, "key.pem");
  const r = spawnSync("openssl", [
    "req", "-x509", "-newkey", "rsa:2048", "-nodes",
    "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost",
  ], { stdio: "pipe" });
  assert.equal(r.status, 0, `openssl 生成证书失败: ${r.stderr?.toString()}`);
  return { cert, key };
}

class EchoLlm implements LlmProvider {
  name(): string { return "tls-ts"; }
  complete(_ctx: unknown, req: LlmRequest): LlmResponse {
    const last = req.messages.length ? req.messages[req.messages.length - 1] : null;
    return { message: assistant(last ? last.content : "ok") };
  }
}

test("plugin connect over TLS completes handshake", { timeout: 15000 }, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "akit-tls-ts-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { cert, key } = genSelfSigned(dir);

  const got: { hello?: any } = {};
  const server = tlsLib.createServer(
    { cert: fs.readFileSync(cert), key: fs.readFileSync(key) },
    (sock) => {
      const reader = new FrameReader();
      sock.on("data", (chunk: Buffer) => {
        for (const frame of reader.push(chunk)) {
          if (frame.kind === "hello") {
            got.hello = frame.payload;
            sock.write(encodeFrame(helloAck(frame.id, {
              accepted: [{ slot: "llm", mode: "replace" }],
              rejected: [],
            })));
          }
        }
      });
    },
  );

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const addr = server.address();
  const port = typeof addr === "object" && addr ? addr.port : 0;

  const plugin = new PluginRuntime({ name: "tls-ts", llm: new EchoLlm() });
  t.after(() => plugin.close());
  await plugin.connect("127.0.0.1", port, undefined, 5000, true, true);
  assert.ok(got.hello, "TLS 服务端应收到握手 hello");
  assert.equal(got.hello.plugin, "tls-ts");
  assert.equal(got.hello.role, "plugin");
  server.close();
});
