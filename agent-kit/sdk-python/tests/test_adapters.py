"""Anthropic / Gemini 原生适配器的消息映射与响应解析（不联网）。"""
import unittest

from agentkit.adapters import AnthropicAdapter, GeminiAdapter
from agentkit.models import Message, Role, ToolCall, ToolSpec


def history():
    return [
        Message.system("be precise"),
        Message.user("find it"),
        Message.assistant_tool_calls([ToolCall(id="t1", name="search", arguments={"q": "x"})]),
        Message.tool_result("t1", "42"),
    ]


class AnthropicAdapterTest(unittest.TestCase):
    def test_maps_system_tool_use_and_tool_result_blocks(self):
        a = AnthropicAdapter(api_key="k")
        system, messages = a._to_anthropic_messages(history())
        self.assertEqual(system, "be precise")
        self.assertEqual([m["role"] for m in messages], ["user", "assistant", "user"])
        assistant = messages[1]["content"]
        self.assertEqual(assistant[0]["type"], "tool_use")
        self.assertEqual(assistant[0]["id"], "t1")
        self.assertEqual(assistant[0]["name"], "search")
        self.assertEqual(assistant[0]["input"], {"q": "x"})
        result = messages[2]["content"][0]
        self.assertEqual(result["type"], "tool_result")
        self.assertEqual(result["tool_use_id"], "t1")
        self.assertEqual(result["content"], "42")

    def test_tool_schema_uses_input_schema_and_response_parses(self):
        a = AnthropicAdapter(api_key="k")
        tools = a._to_anthropic_tools([ToolSpec(name="search", description="d",
                                               parameters={"type": "object"})])
        self.assertIn("input_schema", tools[0])
        resp = a._parse_response({
            "content": [
                {"type": "text", "text": "thinking"},
                {"type": "tool_use", "id": "u1", "name": "search", "input": {"q": "y"}},
            ],
            "usage": {"input_tokens": 3, "output_tokens": 5},
        })
        self.assertEqual(resp.message.content, "thinking")
        self.assertEqual(resp.message.tool_calls[0].name, "search")
        self.assertEqual(resp.message.tool_calls[0].arguments, {"q": "y"})
        self.assertEqual(a.total_tokens, 8)


class GeminiAdapterTest(unittest.TestCase):
    def test_maps_system_function_call_and_response_name(self):
        g = GeminiAdapter(api_key="k")
        system, contents = g._to_gemini(history())
        self.assertEqual(system, "be precise")
        self.assertEqual([c["role"] for c in contents], ["user", "model", "user"])
        self.assertEqual(contents[1]["parts"][0]["functionCall"]["name"], "search")
        self.assertEqual(contents[1]["parts"][0]["functionCall"]["args"], {"q": "x"})
        # functionResponse 按工具名关联（Gemini 没有 call id）
        self.assertEqual(contents[2]["parts"][0]["functionResponse"]["name"], "search")
        self.assertEqual(contents[2]["parts"][0]["functionResponse"]["response"]["content"], "42")

    def test_payload_tools_and_response_parses(self):
        g = GeminiAdapter(api_key="k")
        req = type("Req", (), {"messages": history(),
                               "tools": [ToolSpec(name="search", description="d")]})()
        payload = g._payload(req, False)
        decl = payload["tools"][0]["functionDeclarations"][0]
        self.assertEqual(decl["name"], "search")
        resp = g._parse_response({
            "candidates": [{"content": {"parts": [
                {"text": "answer"},
                {"functionCall": {"name": "search", "args": {"q": "z"}}},
            ]}}],
            "usageMetadata": {"totalTokenCount": 9},
        })
        self.assertEqual(resp.message.content, "answer")
        self.assertEqual(resp.message.tool_calls[0].name, "search")
        self.assertEqual(resp.message.tool_calls[0].arguments, {"q": "z"})
        self.assertEqual(g.total_tokens, 9)


if __name__ == "__main__":
    unittest.main()
