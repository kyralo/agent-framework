package com.agentkit.sdk.spi;

import java.util.List;

/** 长期记忆存取。（长期记忆存取（replace，经管线接通；错误透传）。） */
@Slot(name = "memory", mode = Slot.Mode.REPLACE, wired = true)
public interface MemoryStore {
    void remember(String key, String value);

    List<String> recall(String query);
}
