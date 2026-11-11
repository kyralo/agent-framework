package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.fasterxml.jackson.databind.JsonNode;

/** 拦截 hooks（intercept，经管线接通：fail-open——实现抛异常=引擎跳过该 hook）。
 *
 * 内核转发六类挂点；onRun/onLlm 为 default 方法（缺省 = 不参与该挂点，旧实现零改动）。 */
@Slot(name = "hooks", mode = Slot.Mode.INTERCEPT, wired = true)
public interface Hook {
    /**
     * @param phase "before" 或 "after"
     * @return before 阶段返回非 null 字符串 = 拦截本次调用（返回值为原因）；其余返回 null 放行
     */
    String onTool(CallContext ctx, String phase, String tool, String callId,
                  JsonNode arguments, String resultPreview, boolean isError);

    /**
     * run 级挂点（任务配额/黑名单/内容准入 + 终态审计）。
     *
     * @param phase "before" 或 "after"
     * @param input before 阶段的任务输入；after 阶段为空串
     * @param status after 阶段的终态（finished/failed）；before 阶段为空串
     * @param steps after 阶段的步数；before 阶段为 0
     * @return before 阶段返回非 null 字符串 = 拦截整个任务；其余返回 null 放行
     */
    default String onRun(CallContext ctx, String phase, String input,
                         String status, int steps, String answerPreview) {
        return null;
    }

    /**
     * LLM 级挂点（出站审计/请求改写）。
     *
     * @param phase "before" 或 "after"
     * @param messages before 阶段为组装后的完整消息数组；after 阶段为 null
     * @param responsePreview after 阶段的回答预览；before 阶段为空串
     * @return before 阶段：返回 String = 拦截本次调用；返回含 "messages" 字段的
     *         ObjectNode = 用改写后的请求替换原文；返回 null 放行。after 阶段返回值被忽略。
     */
    default Object onLlm(CallContext ctx, String phase, JsonNode messages, JsonNode tools,
                         String responsePreview) {
        return null;
    }

    /**
     * 上下文级挂点（组装后、发送前：合规声明注入 / 出站脱敏）。
     *
     * @return before 阶段：返回 String = 拦截本次模型调用；返回含 "messages" 字段的
     *         ObjectNode = 整体替换上下文（只应改 system 头/追加尾部——前缀稳定）；null 放行。
     */
    default Object onContext(CallContext ctx, JsonNode messages, JsonNode tools, String statusBar) {
        return null;
    }

    /**
     * 记忆写入挂点（三条来源 model/engine/experience 全部经过）。
     *
     * @return 非 null 字符串 = 拒绝本次写入（reason）；null 放行。
     */
    default String onMemoryWrite(CallContext ctx, String source, String key, String value) {
        return null;
    }

    /**
     * 记忆读取出站过滤（脱敏/租户过滤）。
     *
     * @return 过滤后的列表（可直接返回入参引用）；null 表示原样放行。
     */
    default java.util.List<String> onMemoryRead(CallContext ctx, String query, java.util.List<String> results) {
        return results;
    }

    /** 运行挂起通知（审批流）。仅观察。 */
    default void onSuspend(CallContext ctx, String reason) {
    }

    /** 运行恢复通知。仅观察。 */
    default void onResume(CallContext ctx, boolean approved) {
    }
}
