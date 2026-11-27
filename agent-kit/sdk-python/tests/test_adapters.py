"""Anthropic / Gemini 原生适配器的消息映射与响应解析（不联网）。"""
import unittest

from agentkit.adapters import (AnthropicAdapter, GeminiAdapter, OpenAIAdapter,
                               _apply_openai_params, _apply_openai_response_format)
from agentkit.models import ContentPart, Message, ModelParams, ResponseFormat, Role, ToolCall, ToolSpec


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
        self.assertEqual(resp.total_tokens, 8, "usage 应回传给引擎")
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
        self.assertEqual(resp.total_tokens, 9, "usage 应回传给引擎")
        self.assertEqual(g.total_tokens, 9)


class ContentBlockMappingTest(unittest.TestCase):
    def test_anthropic_maps_image_and_thinking_blocks(self):
        a = AnthropicAdapter(api_key="k")
        history = [Message(role=Role.USER, content="", parts=[
            ContentPart.text_part("look"),
            ContentPart.image("image/png", "aGVsbG8="),
        ])]
        _system, messages = a._to_anthropic_messages(history)
        blocks = messages[0]["content"]
        self.assertEqual(blocks[0], {"type": "text", "text": "look"})
        self.assertEqual(blocks[1]["type"], "image")
        self.assertEqual(blocks[1]["source"]["media_type"], "image/png")
        self.assertEqual(blocks[1]["source"]["data"], "aGVsbG8=")

        resp = a._parse_response({"content": [
            {"type": "thinking", "thinking": "consider", "signature": "sig"},
            {"type": "text", "text": "done"},
        ]})
        types = [p.type for p in resp.message.parts]
        self.assertEqual(types, ["reasoning", "text"])
        self.assertEqual(resp.message.parts[0].signature, "sig")
        self.assertEqual(resp.message.content, "done")

    def test_openai_maps_image_part_to_image_url(self):
        o = OpenAIAdapter(api_key="k")
        messages = o._to_openai_messages([Message(role=Role.USER, content="", parts=[
            ContentPart.image("image/jpeg", "aGVsbG8=", detail="low"),
        ])], [])
        block = messages[0]["content"][0]
        self.assertEqual(block["type"], "image_url")
        self.assertTrue(block["image_url"]["url"].startswith("data:image/jpeg;base64,"))
        self.assertEqual(block["image_url"]["detail"], "low")


class OpenAIMappingTest(unittest.TestCase):
    def test_params_and_response_format_map_to_payload(self):
        payload = {}
        params = ModelParams(temperature=0.2, top_p=0.9, max_tokens=64, stop=["\n"],
                             tool_choice="search", reasoning_effort="low",
                             parallel_tool_calls=False)
        _apply_openai_params(payload, params)
        self.assertEqual(payload["temperature"], 0.2)
        self.assertEqual(payload["top_p"], 0.9)
        self.assertEqual(payload["max_tokens"], 64)
        self.assertEqual(payload["stop"], ["\n"])
        self.assertEqual(payload["tool_choice"],
                         {"type": "function", "function": {"name": "search"}})
        self.assertEqual(payload["reasoning_effort"], "low")
        self.assertFalse(payload["parallel_tool_calls"])

        _apply_openai_response_format(payload, ResponseFormat(
            name="ticket", schema={"type": "object"}, strict=True))
        self.assertEqual(payload["response_format"]["type"], "json_schema")
        self.assertEqual(payload["response_format"]["json_schema"]["name"], "ticket")
        self.assertTrue(payload["response_format"]["json_schema"]["strict"])

    def test_response_usage_breakdown_and_finish_reason(self):
        a = OpenAIAdapter(api_key="k")
        resp = a._parse_response({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5,
                      "prompt_tokens_details": {"cached_tokens": 1}},
        })
        self.assertEqual(resp.message.content, "hi")
        self.assertEqual(resp.finish_reason, "stop")
        self.assertIsNotNone(resp.usage)
        self.assertEqual((resp.usage.prompt_tokens, resp.usage.completion_tokens,
                          resp.usage.total_tokens, resp.usage.cached_tokens), (3, 2, 5, 1))
        self.assertEqual(resp.total_tokens, 5)


if __name__ == "__main__":
    unittest.main()
