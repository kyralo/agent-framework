#!/usr/bin/env python3
"""本地 OpenAI 兼容 mock server:走真实 HTTP + SSE + function calling 协议。

不是单测假件——它验证的是 adapter 的真实网络路径:
urllib 请求 → HTTP 头 → JSON 序列化 → SSE 流解析 → tool_calls 反序列化。

行为(真实模型风格):
  - 消息含 "审批" 或写工具结果 → 复述完成
  - 消息含 RAG 文档问题("架构"/"分层"/"JVM"/"调优") → 发 retrieval_search
  - 消息含 "写入知识库" → 发 retrieval_add
  - 消息含 "告警"/"状态" → 发 query_alerts（ops 场景）
  - 消息含 "重启"/"清理" → 发 run_command（ops 场景，触发审批挂起）
  - 拿到工具结果 → 基于观察回答
  - 消息含 "保存" → 发 file_write 工具调用(触发审批挂起)
  - 其他 → 流式回显
"""
import json
from http.server import HTTPServer, BaseHTTPRequestHandler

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
        available = {t["function"]["name"] for t in tools}

        def call(name, args):
            return [{"id": "call_" + name, "type": "function",
                     "function": {"name": name,
                                  "arguments": json.dumps(args, ensure_ascii=False)}}]

        tool_msgs = [m for m in msgs if m.get("role") == "tool"]
        coding = any("calc.py" in (m.get("content") or "") for m in msgs) and "file_edit" in available

        if coding:
            # coding 烟测的三步：读文件 → 精确替换 → 跑测试。按 tool 结果条数推进。
            if len(tool_msgs) == 0:
                tool_calls = call("file_read", {"path": "calc.py"})
            elif len(tool_msgs) == 1:
                tool_calls = call("file_edit", {
                    "path": "calc.py",
                    "old_string": "return a - b",
                    "new_string": "return a + b",
                })
            elif len(tool_msgs) == 2:
                tool_calls = call("run_command", {"command": "python3 test_calc.py"})
            else:
                text = "fixed calc.py and verified with test_calc.py"
        elif tool_msgs:
            # 已有工具结果 → 综合作答(真实模型行为:基于观察回答)
            tool_contents = [m["content"] for m in tool_msgs]
            text = f"根据工具结果: {tool_contents[-1][:160]}"
        elif "写入知识库" in content and "retrieval_add" in available:
            tool_calls = call("retrieval_add", {"content": content, "source": "mock-manual"})
        elif ("JVM" in content or "调优" in content) and "retrieval_search" in available:
            tool_calls = call("retrieval_search", {"query": "JVM 调优", "top_k": 3})
        elif ("告警" in content or "状态" in content) and "query_alerts" in available:
            tool_calls = call("query_alerts", {"scope": "all"})
        elif ("重启" in content or "清理" in content) and "run_command" in available:
            tool_calls = call("run_command", {"command": "systemctl restart app"})
        elif "架构" in content or "分层" in content:
            if "retrieval_search" in available:
                tool_calls = call("retrieval_search", {"query": "架构 分层", "top_k": 3})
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
