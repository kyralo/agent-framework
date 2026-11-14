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
        return LlmResponse(message=Message.assistant("ok"))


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


if __name__ == "__main__":
    unittest.main()
