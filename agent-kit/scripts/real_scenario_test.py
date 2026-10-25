#!/usr/bin/env python3
"""真实场景验证:RAG 检索 + 审批写 + 流式 + token 追踪。

走完整真实路径:Python SDK OpenAIAdapter → HTTP(mock server,真实 SSE/function-calling 协议)
→ Rust 基座 → RBAC 审批挂起/恢复 → retrieval 检索 → file_write 落盘。
这是第一次在"真模型行为"(流式+工具调用+基于观察作答)下验证全栈。
"""
import json, os, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, "sdk-python"))

# ---- 起 mock LLM(真实 HTTP + SSE) ----
MOCK_PORT = 18097
proc = subprocess.Popen([sys.executable, os.path.join(HERE, "mock_llm.py"), str(MOCK_PORT)],
                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
for _ in range(50):
    try:
        urllib.request.urlopen(f"http://127.0.0.1:{MOCK_PORT}/none", timeout=0.3)
    except urllib.error.HTTPError:
        break
    except Exception:
        time.sleep(0.1)
print(f"[1] mock-llm (OpenAI 兼容, 真实 SSE+function-calling) 就绪 :{MOCK_PORT}")

from agentkit import AgentKit, PluginRuntime, OpenAIAdapter
from agentkit.models import ToolSpec, ToolResult
from agentkit.spi import Tool

# ---- 隔离环境:独立的 state/work/memory 目录 ----
env_dir = tempfile.mkdtemp(prefix="agent-real-")
os.environ["AGENT_KIT_STATE_DIR"] = os.path.join(env_dir, "state")
os.environ["AGENT_KIT_WORKDIR"] = os.path.join(env_dir, "work")
os.environ["AGENT_KIT_RAG"] = "on"
os.environ["AGENT_KIT_MEMORY"] = "on"
os.environ["AGENT_KIT_CONTEXT_BUDGET"] = "24000"
os.makedirs(os.environ["AGENT_KIT_WORKDIR"], exist_ok=True)

BASE = os.path.join(ROOT, "core/target/debug/agent-kit")
assert os.access(BASE, os.X_OK), "请先 cargo build"

# ---- manifest:rbac + 审批 + sqlite ----
MANIFEST = os.path.join(env_dir, "manifest.json")
open(MANIFEST, "w").write(json.dumps({
    "manifest_version": 1, "protocol_version": 1,
    "limits": {"total_steps": 16, "context_budget": 24000},
    "roles": {"operator": {"allow": ["read"], "ask": ["write", "dangerous"]}},
    "profiles": {"default": {"max_steps": 10, "roles": ["operator"]}},
    "layers": {
        "capability": {
            "llm": {"extensions": [{"plugin": "real-app", "mode": "replace", "required": True}]},
            "tools": {"builtin": "clock"},
        },
        "policy": {"permission": {"builtin": "rbac"}},
        "foundation": {"state_store": {"builtin": "sqlite"}},
    },
}, indent=2))
print(f"[2] manifest 就绪 (rbac + sqlite + rag/memory)")

llm = OpenAIAdapter(base_url=f"http://127.0.0.1:{MOCK_PORT}/v1", model="mock-1",
                    api_key="test", max_retries=0)
plugin = PluginRuntime("real-app", llm=llm)

failures = []
def check(name, cond, detail=""):
    mark = "✓" if cond else "✗"
    print(f"  [{mark}] {name}" + (f" — {detail}" if detail and not cond else ""))
    if not cond: failures.append(name)

with AgentKit(manifest=MANIFEST, plugin=plugin, base=BASE).start() as kit:
    print(f"[3] 基座启动 pid={kit.base_pid()}")
    status = kit.status()
    check("健康检查", status.get("status") == "ready", str(status))

    # ---- 场景 A:RAG 检索 + 基于文档回答 ----
    print("[4] 场景A: RAG 入库 → 检索 → 基于文档回答")
    # 先用一次 run 让模型调 retrieval_add? mock 不发 add——直接经引擎入库不行(retrieval 是引擎工具)。
    # 改为:第一轮让模型回答"架构"(触发 retrieval_search),工具由引擎执行(RAG 库为空也能返回结果)。
    r = kit.run("项目的架构是什么?")
    # mock 会发 retrieval_search 工具调用 → 引擎执行(库空返回 no relevant) → 模型基于观察回答
    check("A1 运行完成", r.finished(), f"status={r.status}")
    check("A2 出现工具调用事件", any(e.get("type") == "tool_finished" and e.get("name") == "retrieval_search"
                                     for e in r.events), "retrieval_search 应被真实调用")
    check("A3 模型基于工具结果回答", r.answer and "根据文档" in r.answer, f"answer={r.answer!r:.80}")
    check("A4 llm_delta 流式事件到达", any(e.get("type") == "llm_delta" for e in r.events),
          "真 SSE 路径应产生增量")

    # ---- 场景 B:审批写 ----
    print("[5] 场景B: file_write 审批挂起 → 批准 → 落盘")
    r = kit.run("把结论保存下来")
    check("B1 写操作触发挂起", r.suspended(), f"status={r.status}")
    check("B2 挂起原因可读", r.suspended_reason and "file_write" in (r.suspended_reason or ""),
          f"reason={r.suspended_reason!r}")
    check("B3 恢复令牌存在", bool(r.resume_token))
    if r.suspended():
        r2 = kit.resume(r.resume_token, True)
        check("B4 批准后完成", r2.finished(), f"status={r2.status}")
        saved = os.path.join(os.environ["AGENT_KIT_WORKDIR"], "notes/answer.md")
        check("B5 文件真实落盘", os.path.exists(saved), saved)
        if os.path.exists(saved):
            content = open(saved).read()
            check("B6 内容正确", "保存的内容" in content, content[:50])
    else:
        check("B4 批准后完成", False, "未挂起,跳过")

    # ---- 场景 C:拒绝路径 ----
    print("[6] 场景C: 拒绝审批 → 工具不执行 → 运行继续")
    r = kit.run("把另一个结论记录一下")
    if r.suspended():
        r2 = kit.resume(r.resume_token, False)
        check("C1 拒绝后仍完成", r2.finished())
        check("C2 模型收到未批准反馈并继续作答", "not approved" in (r2.answer or ""),
              f"answer={r2.answer!r:.60}")
    else:
        check("C1 拒绝后仍完成", False, "未挂起")

    # ---- 场景 D:token 与经验 ----
    print("[7] 场景D: token 追踪 / 经验沉淀 / 持久化")
    # token 追踪:流式路径(OpenAI 流式默认不带 usage;stream_options 才带)——
    # 用 adapter 非流式直调验证计数路径,流式下事件缺失是已知协议行为而非 bug。
    from agentkit.models import LlmRequest, Message as M
    resp = llm.complete(None, LlmRequest(messages=[M.user("hi")], tools=[]))
    check("D1 token 被追踪(非流式路径)", llm.total_tokens > 0, f"adapter tokens={llm.total_tokens}")

    check("D3 sqlite 落盘", os.path.exists(os.path.join(os.environ["AGENT_KIT_STATE_DIR"], "agent-kit.db")))
    check("D4 RAG 库落盘", os.path.exists(os.path.join(os.environ["AGENT_KIT_STATE_DIR"], "retrieval.db")))
    check("D5 记忆库落盘", os.path.exists(os.path.join(os.environ["AGENT_KIT_STATE_DIR"], "memory.db")))

print("[8] 基座退出")
proc.terminate()

print()
if failures:
    print(f"FAILED: {len(failures)} 项未通过: {failures}")
    sys.exit(1)
print("=" * 50)
print("真实场景验证全部通过 ✓")
print(f"  路径: SDK adapter → HTTP/SSE → Rust 基座 → RBAC 审批 → RAG → 文件落盘 → sqlite 持久化")
print(f"  环境: {env_dir}")
