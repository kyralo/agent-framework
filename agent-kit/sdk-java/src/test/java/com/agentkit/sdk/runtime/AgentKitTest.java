package com.agentkit.sdk.runtime;

import com.fasterxml.jackson.databind.JsonNode;
import org.junit.jupiter.api.Test;

import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** AgentKit.evaluate 的编排与判分测试（evaluateWith 注入桩 runFn，不拉起基座）。 */
class AgentKitTest {

    @Test
    void evaluateAggregatesPassMetricsWithRuleAndJudge() throws Exception {
        String[] answers = {"echo: hello", "echo: hello", "wrong", "wrong"};
        AtomicInteger idx = new AtomicInteger();
        AgentKit.RunFn stub = (input, profile) -> new RunResult(
                "r", "s", "finished", answers[idx.getAndIncrement()], 2, null, null, null);

        AtomicInteger judgeCalls = new AtomicInteger();
        AgentKit.EvalJudge judge = (criteria, answer) -> {
            judgeCalls.incrementAndGet();
            return answer.equals("echo: hello");
        };

        JsonNode report = AgentKit.evaluateWith(
                stub,
                List.of(
                        Map.of("name", "rule", "input", "hello", "expect", "exact:echo: hello"),
                        Map.of("name", "open", "input", "poem", "expect", "judge:须押韵")),
                2,
                judge);

        assertEquals(0.5, report.path("summary").path("pass_at_k").asDouble(), 1e-9);
        assertEquals(0.5, report.path("summary").path("pass_hat_k").asDouble(), 1e-9);
        assertEquals(2, report.path("summary").path("tasks").asInt());
        assertEquals(4, report.path("summary").path("runs").asInt());
        assertEquals(2, judgeCalls.get());
        assertEquals(1.0, report.path("tasks").get(0).path("pass_hat_k").asDouble(), 1e-9);
        assertEquals(0.0, report.path("tasks").get(1).path("pass_hat_k").asDouble(), 1e-9);
        assertFalse(report.path("tasks").get(1).path("runs").get(1).path("pass").asBoolean());
    }

    @Test
    void evaluateJudgeWithoutCallableFailsThatRun() throws Exception {
        AgentKit.RunFn stub = (input, profile) -> new RunResult(
                "r", "s", "finished", "some answer", 1, null, null, null);
        // judge 任务但未提供回调 → 判失败
        JsonNode report = AgentKit.evaluateWith(
                stub, List.of(Map.of("input", "poem", "expect", "judge:须押韵")), 1, null);
        assertEquals(0.0, report.path("summary").path("pass_at_k").asDouble(), 1e-9);
    }

    @Test
    void evaluateJudgeExceptionFailsOnlyThatRun() throws Exception {
        // judge 回调抛异常 → 只挂当次运行(与 Python/TS 语义一致),
        // 不得中断整个评测批次——此前异常会冲出 runTask,已跑结果全部丢失。
        AtomicInteger calls = new AtomicInteger();
        AgentKit.RunFn stub = (input, profile) -> new RunResult(
                "r", "s", "finished", "echo: ok", 1, null, null, null);
        AgentKit.EvalJudge judge = (criteria, answer) -> {
            calls.incrementAndGet();
            throw new IllegalStateException("judge backend down");
        };
        JsonNode report = AgentKit.evaluateWith(
                stub,
                List.of(
                        Map.of("name", "open", "input", "poem", "expect", "judge:须押韵"),
                        Map.of("name", "rule", "input", "ok", "expect", "exact:echo: ok")),
                1, judge);
        assertEquals(1, calls.get(), "judge 只为 judge 任务调用;异常后批次必须继续跑完第二个任务");
        assertEquals(0, report.path("tasks").get(0).path("runs").get(0).path("pass").asInt());
        assertTrue(report.path("tasks").get(0).path("runs").get(0).path("how").asText().contains("judge error"));
        // 规则判分的任务不受影响;how 与 Python/TS 对齐(前缀名/缺省 contains)
        assertTrue(report.path("tasks").get(1).path("runs").get(0).path("pass").asBoolean());
        assertEquals("exact", report.path("tasks").get(1).path("runs").get(0).path("how").asText());
    }

    @Test
    void evaluateDefaultProfileAppliesToTasksWithoutOwnProfile() throws Exception {
        // 与 Python/TS 的 evaluate(tasks, k, judge, profile) 对齐:任务未声明
        // profile 时用调用方的默认值——评测跑在目标 agent 上而非 default。
        // 空串视同未设置(三语言一致的约定),同样落到默认值。
        java.util.List<String> profiles = new java.util.ArrayList<>();
        AgentKit.RunFn stub = (input, profile) -> {
            profiles.add(profile);
            return new RunResult("r", "s", "finished", "ok", 1, null, null, null);
        };
        AgentKit.evaluateWith(stub,
                List.of(
                        Map.of("input", "a", "expect", "exact:ok"),
                        Map.of("name", "review", "input", "b", "expect", "contains:ok", "profile", "writer"),
                        Map.of("input", "c", "expect", "exact:ok", "profile", "")),
                1, null, "reviewer");
        assertEquals("reviewer", profiles.get(0), "任务未声明 profile 应落到默认 profile");
        assertEquals("writer", profiles.get(1), "任务自带 profile 优先于默认值");
        assertEquals("reviewer", profiles.get(2), "空串 profile 视同未设置,回退默认值");
    }

    @Test
    void evaluateUnknownPrefixReportsContains() throws Exception {
        // how 按**实际匹配**的前缀报告:"foo:bar" 不匹配任何规则前缀,
        // 落到缺省 contains——此前 Java 按第一个冒号截断,伪报 "foo"。
        AgentKit.RunFn stub = (input, profile) -> new RunResult(
                "r", "s", "finished", "say foo:bar", 1, null, null, null);
        JsonNode report = AgentKit.evaluateWith(
                stub, List.of(Map.of("input", "x", "expect", "foo:bar")), 1, null);
        assertTrue(report.path("tasks").get(0).path("runs").get(0).path("pass").asBoolean());
        assertEquals("contains", report.path("tasks").get(0).path("runs").get(0).path("how").asText());
    }

    @Test
    void evaluateWhitespaceSemanticsMatchKernelAndOtherSdks() throws Exception {
        // 内核 exact 只忽略实际输出的首尾空白,期望值按字面比较:
        //   exact:abc vs " abc \n" → pass
        //   exact: abc  vs "abc"    → fail(needle 不 trim)
        // 缺省 contains 同样基于 trim 后的实际输出:
        //   " foo " vs " foo "      → fail(实际输出 trim 后是 "foo")
        String[] answers = {" abc \n", "abc", " foo ", "foo"};
        AtomicInteger idx = new AtomicInteger();
        AgentKit.RunFn stub = (input, profile) -> new RunResult(
                "r", "s", "finished", answers[idx.getAndIncrement()], 1, null, null, null);
        JsonNode report = AgentKit.evaluateWith(
                stub,
                List.of(
                        Map.of("name", "exact-trims-actual", "input", "a", "expect", "exact:abc"),
                        Map.of("name", "exact-keeps-needle", "input", "b", "expect", "exact: abc "),
                        Map.of("name", "default-trims-actual", "input", "c", "expect", " foo "),
                        Map.of("name", "default-contains", "input", "d", "expect", "foo")),
                1, null);
        assertTrue(report.path("tasks").get(0).path("runs").get(0).path("pass").asBoolean());
        assertFalse(report.path("tasks").get(1).path("runs").get(0).path("pass").asBoolean());
        assertFalse(report.path("tasks").get(2).path("runs").get(0).path("pass").asBoolean());
        assertTrue(report.path("tasks").get(3).path("runs").get(0).path("pass").asBoolean());
    }

    @Test
    void evaluatePassesTaskProfileToRun() throws Exception {
        // "subagent 用其他模型"的前提:task.profile 必须透传给 run——
        // 否则评测跑在默认 profile/主模型上,评的不是目标 agent。
        java.util.List<String> profiles = new java.util.ArrayList<>();
        AgentKit.RunFn stub = (input, profile) -> {
            profiles.add(profile);
            return new RunResult("r", "s", "finished", "ok", 1, null, null, null);
        };
        AgentKit.evaluateWith(stub,
                List.of(
                        Map.of("input", "a", "expect", "exact:ok"),
                        Map.of("name", "review", "input", "b", "expect", "contains:ok", "profile", "writer")),
                1,
                null);
        assertNull(profiles.get(0), "未声明 profile 的任务保持 null(默认 profile)");
        assertEquals("writer", profiles.get(1));
    }
}
