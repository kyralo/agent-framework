package com.agentkit.sdk.spi;

import java.io.IOException;

/**
 * 流式输出的出口：模型层把文本增量经它发给基座，基座发布成 {@code llm.delta} 事件。
 * 只有声明了 streaming 能力（{@link LlmProvider#streaming()} 为真）时才会被传入。
 */
public interface DeltaEmitter {

    /** 发一段文本增量。实现保证按调用顺序到达订阅方。 */
    void text(String delta) throws IOException;
}
