package com.agentkit.sdk.spi;

import java.util.List;

/** 任务规划。（契约已定义，管线尚未接通） */
@Slot(name = "planner", mode = Slot.Mode.REPLACE)
public interface Planner {
    List<String> plan(String goal);
}
