package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.Checkpoint;
import java.util.Optional;

/** 检查点存取。（契约已定义，管线尚未接通） */
@Slot(name = "state_store", mode = Slot.Mode.REPLACE)
public interface StateStore {
    void save(Checkpoint checkpoint);

    Optional<Checkpoint> loadLatest(String sessionId);
}
