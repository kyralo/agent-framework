package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.fasterxml.jackson.databind.JsonNode;

/** 工具。多实现槽位：与内置工具及其他插件的工具并存，名字不能冲突。 */
@Slot(name = "tools", mode = Slot.Mode.ADD, wired = true)
public interface Tool {
    ToolSpec spec();

    ToolResult invoke(CallContext ctx, JsonNode arguments) throws Exception;
}
