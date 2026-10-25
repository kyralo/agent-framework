/**
 * 四范式流水线入口：Planning → Tool Use → Multi-agent → Reflection。
 *
 * AGENT_KIT_BASE=../core/target/debug/agent-kit \
 * node dist/demo/paradigm-app.js --manifest ../manifest.paradigm-ts.json
 */

import { AgentKit, PluginRuntime } from "../src";
import { ParadigmLlm, FetchDataTool } from "./paradigm";

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  let manifest = "manifest.paradigm-ts.json";
  for (let i = 0; i < args.length - 1; i++) {
    if (args[i] === "--manifest") manifest = args[i + 1];
  }

  const plugin = new PluginRuntime({
    name: "ts-demo",
    version: "0.1.0",
    llm: new ParadigmLlm(),
    tools: [new FetchDataTool()],
  });

  const kit = await AgentKit.start({ manifest, plugin });
  try {
    console.log(`BASE_PID=${kit.basePid()}`);
    let r = await kit.run("write a spec", { profile: "writer" });
    while (r.suspended()) {
      console.log(`SUSPENDED: ${r.suspendedReason}`);
      r = await kit.resume(r.resumeToken!, true);
    }
    for (const e of r.events) {
      const type = (e as any).type ?? "";
      if (type === "todo_updated") {
        console.log(`PIPELINE_PLAN: pending=${(e as any).pending} in_progress=${(e as any).in_progress} done=${(e as any).done}`);
      } else if (type === "run_started" && (e as any).parent_run_id) {
        console.log(`PIPELINE_DELEGATE: child=${(e as any).run_id} profile=${(e as any).profile}`);
      } else if (type === "review_looped") {
        console.log(`PIPELINE_REVIEW: revision=${(e as any).revision} passed=${(e as any).passed}`);
      } else if (type === "tool_finished" && (e as any).name === "team_note_write") {
        console.log("PIPELINE_TEAM_NOTE: checker shared its finding");
      }
    }
    console.log(`ANSWER: ${r.answer}`);
  } finally {
    await kit.close();
  }
}

main().catch((e) => { console.error(e); process.exit(1); });
