package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.Message;
import java.util.List;

/** 上下文工程：把系统提示、历史与记忆组装成发给模型的消息。（契约已定义，管线尚未接通） */
@Slot(name = "context", mode = Slot.Mode.REPLACE)
public interface ContextAssembler {
    List<Message> assemble(String systemPrompt, List<Message> history, List<String> memoryNotes);
}
