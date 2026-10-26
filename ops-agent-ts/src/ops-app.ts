/** IT 运维工单 Agent · TypeScript 主入口。
 *
 * 与 Java 版 ops-agent-demo 完全同构:插件带策略(LLM、工具),基座管机制
 * (任务循环、RBAC、审批、检查点、RAG、事件流)。
 *
 * 用法(bun 直接跑 TS,无需编译):
 *   AGENT_KIT_BASE=../agent-kit/core/target/release/agent-kit \
 *   AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \
 *   bun run src/ops-app.ts [--task "任务"] [--deny]
 *
 * 或用 tsc 编译后跑 node:
 *   npm install && npm run build && node dist/ops-agent-ts/src/ops-app.js
 */

import { AgentKit } from "../../agent-kit/sdk-typescript/src/entry";
import { PluginRuntime } from "../../agent-kit/sdk-typescript/src/runtime";
import { OpsLlm } from "./ops-llm";
import { QueryAlertsTool, RunCommandTool } from "./ops-tools";

const JVM_MANUAL = `JVM 调优手册:
1. 堆内存:-Xms 与 -Xmx 设为相同值,避免运行期动态扩容;堆上限一般不超过物理内存的 50%。
2. GC 选型:低延迟服务优先 ZGC(-XX:+UseZGC),通用服务用 G1;大堆低停顿场景 ZGC 收益最明显。
3. 元空间:-XX:MaxMetaspaceSize 默认无上限,建议显式设置,常见值 256m 至 512m。
4. 线程池:CPU 密集型核心线程数约等于核数,IO 密集型约为核数的 2 倍。
5. 故障排查:先用 jstat -gcutil 观察 GC 频率与耗时,再 jmap dump 堆快照,用 MAT 分析大对象与泄漏。`;

const DEFAULT_TASKS = ["JVM 怎么调优?", "当前有什么告警?", "重启应用服务"];

async function runTask(kit: AgentKit, task: string, deny: boolean): Promise<void> {
  let r = await kit.run(task);
  while (r.suspended()) {
    console.log("[审批] 挂起: " + r.suspendedReason);
    const approve = !deny;
    console.log("[审批] " + (approve ? "批准" : "拒绝"));
    r = await kit.resume(r.resumeToken!, approve);
  }
  console.log("[结果] " + r.answer);
  console.log(`[指标] steps=${r.steps} status=${r.status}`);
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  const deny = args.includes("--deny");
  let tasks = DEFAULT_TASKS;
  if (args.includes("--task")) {
    tasks = [args[args.indexOf("--task") + 1]];
  }
  let manifest = "manifest.toml"; // cwd 相对;引擎也兼容 .json(按扩展名分派)
  if (args.includes("--manifest")) {
    manifest = args[args.indexOf("--manifest") + 1];
  }

  const plugin = new PluginRuntime({
    name: "ops-agent-ts",
    version: "0.1.0",
    llm: new OpsLlm(),
    tools: [new QueryAlertsTool(), new RunCommandTool()],
  });

  const kit = await AgentKit.start({
    manifest,
    plugin,
  });
  try {
    console.log("[ops] base pid=" + kit.basePid());
    console.log("[ops] status=" + JSON.stringify(await kit.status()));

    // 引导:先把运维手册灌入知识库,后面的 RAG 任务才有内容可检索。
    // 引擎的 RAG 由 AGENT_KIT_RAG=on 开启,关闭时内置 retrieval_add 不存在,跳过。
    if ((process.env.AGENT_KIT_RAG ?? "").toLowerCase() === "on") {
      console.log("\n=== 引导: 灌入运维知识库 ===");
      await runTask(kit, "写入知识库: " + JVM_MANUAL, false);
    } else {
      console.log("\n[引导] AGENT_KIT_RAG 未开启,跳过知识库灌入");
    }

    for (const task of tasks) {
      console.log("\n=== 任务: " + task + " ===");
      await runTask(kit, task, deny);
    }
  } finally {
    await kit.close();
  }
}

void main();
