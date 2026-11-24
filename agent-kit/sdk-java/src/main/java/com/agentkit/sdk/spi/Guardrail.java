package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.fasterxml.jackson.databind.JsonNode;

/**
 * 内容策略（add 槽位，经管线）：fail-closed——实现抛异常/未知 verdict 由内核按拒绝处理。
 *
 * <p>阶段：{@code input}、{@code llm_output}、{@code tool_args}、{@code tool_result}。
 * 同一插件的多条策略可在实现内部聚合；内核负责跨插件并行。
 */
@Slot(name = "guardrails", mode = Slot.Mode.ADD, wired = true)
public interface Guardrail {
    Verdict check(CallContext ctx, String stage, JsonNode payload);

    /** check 的返回值；只允许 allow/block 两种。 */
    record Verdict(String verdict, String reason) {
        public static Verdict allow() {
            return new Verdict("allow", "");
        }

        public static Verdict block(String reason) {
            return new Verdict("block", reason);
        }
    }
}
