package com.agentkit.sdk.spi;

import java.util.List;

/** 任务规划。（任务规划（replace，经管线接通；错误透传——规划失败会使 run 失败）。） */
@Slot(name = "planner", mode = Slot.Mode.REPLACE, wired = true)
public interface Planner {
    List<String> plan(String goal);
}
