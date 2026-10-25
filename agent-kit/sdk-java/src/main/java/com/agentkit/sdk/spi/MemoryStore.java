package com.agentkit.sdk.spi;

import java.util.List;

/** 长期记忆存取。（契约已定义，管线尚未接通） */
@Slot(name = "memory", mode = Slot.Mode.REPLACE)
public interface MemoryStore {
    void remember(String key, String value);

    List<String> recall(String query);
}
