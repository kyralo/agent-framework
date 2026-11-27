package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.ToolCallDelta;
import java.io.IOException;

/**
 * 流式输出的出口：模型层把文本/推理/工具调用分片经它发给基座，
 * 基座发布成 {@code llm.delta} 事件。只有声明了 streaming 能力时才会被传入。
 */
public interface DeltaEmitter {

    /** 发一段文本增量。实现保证按调用顺序到达订阅方。 */
    void text(String delta) throws IOException;

    /** 推理/thinking 增量（v2；旧实现可忽略）。 */
    default void reasoning(String delta) throws IOException {}

    /** 工具调用分片（v2；旧实现可忽略）。 */
    default void toolCall(ToolCallDelta delta) throws IOException {}
}
