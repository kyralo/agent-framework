package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;

/** 模型层。单实现槽位：注册后替换骨架内置模型。 */
@Slot(name = "llm", mode = Slot.Mode.REPLACE, wired = true)
public interface LlmProvider {
    String name();

    LlmResponse complete(CallContext ctx, LlmRequest request) throws Exception;

    /** 是否提供真正的流式增量；为真时内核走 {@link #complete(CallContext, LlmRequest, DeltaEmitter)}。 */
    default boolean streaming() {
        return false;
    }

    /**
     * 流式调用：增量文本经 {@code deltas} 发出，返回值等价于 {@link #complete} 的结果。
     * 默认实现退化为非流式：调用 {@link #complete} 后一次性发出全部文本，
     * 旧实现不改代码就获得统一的"一次增量"事件流。
     */
    default LlmResponse complete(CallContext ctx, LlmRequest request, DeltaEmitter deltas) throws Exception {
        LlmResponse resp = complete(ctx, request);
        if (!resp.message().content().isEmpty()) {
            deltas.text(resp.message().content());
        }
        return resp;
    }
}
