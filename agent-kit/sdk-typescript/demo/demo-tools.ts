/** 演示工具：一个只读的问候和一个需要审批的写操作。 */

import { CallContext, Tool, ToolResult, ToolSpec, toolError, toolOk } from "../src";

export class GreetTool implements Tool {
  spec(): ToolSpec {
    return {
      name: "greet",
      description: "Greet someone by name (implemented in TypeScript).",
      parameters: {
        type: "object",
        properties: { name: { type: "string" } },
        required: ["name"],
      },
      side_effect: "read",
      timeout_ms: 2000,
    };
  }

  invoke(_ctx: CallContext, args: any): ToolResult {
    const name = String(args?.name ?? "");
    if (!name.trim()) {
      return toolError("missing required argument: name");
    }
    return toolOk(`Hello, ${name}! (from TypeScript)`);
  }
}

export class NoteTool implements Tool {
  spec(): ToolSpec {
    return {
      name: "save_note",
      description: "Save a note (write, needs approval).",
      parameters: {
        type: "object",
        properties: { text: { type: "string" } },
        required: ["text"],
      },
      side_effect: "write",
      timeout_ms: 5000,
    };
  }

  invoke(ctx: CallContext, args: any): ToolResult {
    const text = String(args?.text ?? "");
    // 幂等键由基座透传：有副作用的工具用它避免恢复后重复执行。
    return toolOk(`saved note: ${text} (key=${ctx.idempotencyKey})`);
  }
}
