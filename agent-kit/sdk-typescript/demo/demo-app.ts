/** 演示应用入口：Node 拉起 Rust 基座，用 TypeScript 实现替换模型层并新增工具。
 *
 * 用法：
 *   AGENT_KIT_BASE=../core/target/debug/agent-kit \
 *   node dist/demo/demo-app.js --manifest ../manifest.ts.json "greet Alice" "save hello"
 *
 * 遇到需要审批的工具时，应用自己决定批准还是拒绝：默认批准，加 --deny 则拒绝。
 */

import { AgentKit, PluginRuntime } from "../src";
import { DemoLlm } from "./demo-llm";
import { GreetTool, NoteTool } from "./demo-tools";

async function main(): Promise<void> {
  const prompts: string[] = [];
  let manifest = "manifest.ts.json";
  let deny = false;
  const args = process.argv.slice(2);
  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--manifest") {
      manifest = args[++i];
    } else if (args[i] === "--deny") {
      deny = true;
    } else {
      prompts.push(args[i]);
    }
  }

  const plugin = new PluginRuntime({
    name: "ts-demo",
    version: "0.1.0",
    llm: new DemoLlm(),
    tools: [new GreetTool(), new NoteTool()],
  });

  const kit = await AgentKit.start({ manifest, plugin });
  try {
    console.log(`BASE_PID=${kit.basePid()}`);
    for (const prompt of prompts) {
      let r = await kit.run(prompt);
      while (r.suspended()) {
        console.log(`SUSPENDED: ${r.suspendedReason}`);
        r = await kit.resume(r.resumeToken!, !deny);
      }
      const deltas = r.events.filter((e: any) => e.type === "llm_delta").map((e: any) => e.text);
      if (deltas.length > 0) {
        console.log(`DELTAS=${deltas.join("|")}`);
      }
      console.log(r.answer);
    }
  } finally {
    await kit.close();
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
