#!/usr/bin/env python3
"""本地 OpenAI 兼容 mock server:走真实 HTTP + SSE + function calling 协议。

不是单测假件——它验证的是 adapter 的真实网络路径:
urllib 请求 → HTTP 头 → JSON 序列化 → SSE 流解析 → tool_calls 反序列化。

行为(真实模型风格):
  - 消息含 "审批" 或写工具结果 → 复述完成
  - 消息含 RAG 文档问题("架构"/"分层") → 发 retrieval_search 工具调用
  - 拿到检索结果 → 基于文档内容回答
  - 消息含 "保存" → 发 file_write 工具调用(触发审批挂起)
  - 其他 → 流式回显
"""
import json, time
from http.server import HTTPServer, BaseHTTPRequestHandler

TOOLS_RESULT_SEEN = None

class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        msgs = body.get("messages", [])
        tools = body.get("tools", [])
        last = msgs[-1] if msgs else {}
        content = (last.get("content") or "")
        # 找最后一条非 system 消息(跳过状态栏类注入)
        for m in reversed(msgs):
            if m.get("role") in ("user", "tool", "assistant") and m.get("content"):
                content = m["content"]; last = m; break

        tool_calls = None
        text = None

        if any(m.get("role") == "tool" for m in msgs):
            # 已有工具结果 → 综合作答(真实模型行为:基于观察回答)
            tool_contents = [m["content"] for m in msgs if m.get("role") == "tool"]
            text = f"根据文档: {tool_contents[-1][:120]}"
        elif "架构" in content or "分层" in content:
            if any(t["function"]["name"] == "retrieval_search" for t in tools):
                tool_calls = [{"id": "call_1", "type": "function",
                    "function": {"name": "retrieval_search",
                                 "arguments": json.dumps({"query": "架构 分层", "top_k": 3}, ensure_ascii=False)}}]
            else:
                text = "没有检索工具可用"
        elif "保存" in content or "记录" in content:
            if any(t["function"]["name"] == "file_write" for t in tools):
                tool_calls = [{"id": "call_2", "type": "function",
                    "function": {"name": "file_write",
                                 "arguments": json.dumps({"path": "notes/answer.md",
                                                          "content": f"# 保存的内容\n\n{content}"}, ensure_ascii=False)}}]
            else:
                text = "没有文件工具"
        else:
            text = f"收到: {content}"

        usage = {"prompt_tokens": 100 + len(json.dumps(msgs)) // 4, "completion_tokens": 20, "total_tokens": 120}

        if body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if tool_calls:
                chunks = [
                    {"choices": [{"delta": {"tool_calls": [{"index": 0, **tc} for tc in tool_calls]}}]},
                    {"choices": [{"delta": {}}]},
                ]
            else:
                chunks = [{"choices": [{"delta": {"content": text[i:i+8]}}]}
                          for i in range(0, len(text), 8)] + [{"choices": [{"delta": {}}]}]
            for c in chunks:
                self.wfile.write(b"data: " + json.dumps(c, ensure_ascii=False).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")
        else:
            msg = {"role": "assistant", "content": text or "",
                   **({"tool_calls": tool_calls} if tool_calls else {})}
            resp = {"choices": [{"message": msg}], "usage": usage}
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(resp, ensure_ascii=False).encode())

if __name__ == "__main__":
    import sys
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 18080
    print(f"mock-llm on :{port}", flush=True)
    HTTPServer(("127.0.0.1", port), H).serve_forever()
