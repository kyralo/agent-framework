package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.Message;
import java.util.List;

/** 上下文工程：把系统提示、历史与记忆组装成发给模型的消息（replace，经管线接通）。
 *
 * <p>组装是每步热路径：内核侧 fail-open——实现抛异常/返回 null 时回退内置组装器。
 * 返回的第一条消息应为 system（或与传入 history 的首条一致——保持前缀稳定）。 */
@Slot(name = "context", mode = Slot.Mode.REPLACE, wired = true)
public interface ContextAssembler {
    List<Message> assemble(String systemPrompt, List<Message> history, List<String> memoryNotes, long budgetChars);
}
