"""PluginRuntime 经 TLS 连接基座的握手测试（openssl 生成自签名证书）。

SDK 侧新增的 tls/tls_insecure 选项（R17）此前只有编译验证——本测试用
语言原生 TLS 服务端验证真实 TLS 握手 + 协议握手帧双向流动。
"""
import os
import socket
import ssl
import subprocess
import tempfile
import threading
import unittest

from agentkit.models import LlmRequest, LlmResponse, Message
from agentkit.protocol import Envelope, Kind, read_frame, write_frame
from agentkit.runtime import PluginRuntime
from agentkit.spi import LlmProvider


class EchoLlm(LlmProvider):
    def name(self) -> str:
        return "tls-py"

    def complete(self, ctx, request: LlmRequest) -> LlmResponse:
        last = request.messages[-1].content if request.messages else ""
        return LlmResponse(message=Message.assistant(f"tls-py: {last}"))


def _gen_self_signed(tmpdir: str) -> tuple:
    cert = os.path.join(tmpdir, "cert.pem")
    key = os.path.join(tmpdir, "key.pem")
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost"],
        check=True, capture_output=True,
    )
    return cert, key


class TlsPluginHandshakeTest(unittest.TestCase):
    def test_plugin_connect_over_tls_completes_handshake(self):
        tmp = tempfile.mkdtemp(prefix="akit-tls-py-")
        cert, key = _gen_self_signed(tmp)
        sctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        sctx.load_cert_chain(cert, key)

        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]
        got: dict = {}
        started = threading.Event()

        def serve() -> None:
            conn, _ = listener.accept()
            tls_conn = sctx.wrap_socket(conn, server_side=True)
            try:
                hs = read_frame(tls_conn)
                got["hello"] = hs.payload
                started.set()
                write_frame(tls_conn, Envelope.hello_ack(
                    hs.id, {"accepted": [{"slot": "llm", "mode": "replace"}], "rejected": []}))
            finally:
                tls_conn.close()

        th = threading.Thread(target=serve, daemon=True)
        th.start()
        try:
            plugin = PluginRuntime("tls-py", llm=EchoLlm())
            plugin.connect("127.0.0.1", port, None, 5.0, tls=True, tls_insecure=True)
            self.assertTrue(started.wait(5), "TLS 服务端应收到握手 hello")
            self.assertEqual(got["hello"]["plugin"], "tls-py")
            self.assertEqual(got["hello"]["role"], "plugin")
        finally:
            listener.close()


    def test_full_llm_call_over_tls(self):
        """握手之后：基座侧发 llm.complete 请求，经 TLS 收到响应——
        插件 serve 线程的完整调用路径（dispatch → 模型层 → 响应帧）。"""
        tmp = tempfile.mkdtemp(prefix="akit-tls-py-call-")
        cert, key = _gen_self_signed(tmp)
        sctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        sctx.load_cert_chain(cert, key)

        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]
        response: dict = {}
        got_response = threading.Event()

        def serve() -> None:
            conn, _ = listener.accept()
            tls_conn = sctx.wrap_socket(conn, server_side=True)
            try:
                hs = read_frame(tls_conn)
                write_frame(tls_conn, Envelope.hello_ack(
                    hs.id, {"accepted": [{"slot": "llm", "mode": "replace"}], "rejected": []}))
                # 基座侧下发一次 llm.complete（全量消息，无增量基准）；
                # 协议没有 request 工厂——直接构造（与内核发出的请求帧同形状）
                write_frame(tls_conn, Envelope(
                    v=1, id="q1", kind=Kind.REQUEST, slot="llm", method="complete",
                    trace_id="", payload={"messages": [{"role": "user", "content": "tls hello"}]},
                    error=None, deadline_ms=None))
                while True:
                    frame = read_frame(tls_conn)
                    if frame is None:
                        break
                    if frame.kind is Kind.RESPONSE and frame.id == "q1":
                        response["payload"] = frame.payload
                        got_response.set()
                        break
            except Exception as e:  # 服务线程异常必须可见，而不是静默吞掉
                response["error"] = repr(e)
                got_response.set()
            finally:
                tls_conn.close()

        th = threading.Thread(target=serve, daemon=True)
        th.start()
        plugin = PluginRuntime("tls-py", llm=EchoLlm())
        try:
            plugin.connect("127.0.0.1", port, None, 5.0, tls=True, tls_insecure=True)
            # 插件服务线程：读请求 → dispatch → 写响应（连接关闭时安静退出）
            worker = threading.Thread(target=plugin.serve, daemon=True)
            worker.start()
            self.assertTrue(got_response.wait(5), "TLS 上应收到 llm.complete 的响应")
            self.assertNotIn("error", response, f"服务线程异常: {response}")
            payload = response["payload"]
            self.assertEqual(payload["message"]["role"], "assistant")
            self.assertEqual(payload["message"]["content"], "tls-py: tls hello")
        finally:
            listener.close()

        # serve 线程随连接关闭退出（连接错误被 runtime 静默吞掉）


if __name__ == "__main__":
    unittest.main()
