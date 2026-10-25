package com.example.opsagent;

import com.agentkit.sdk.runtime.AgentKit;
import com.agentkit.sdk.runtime.PluginRuntime;
import com.agentkit.sdk.runtime.RunResult;

import java.nio.file.Path;

/**
 * IT 运维工单 Agent · 主入口。
 *
 * <p>场景演示四种引擎能力的组合使用:
 * <ol>
 *   <li><b>RAG</b> — 运维知识库检索(引擎内置 retrieval_search,AGENT_KIT_RAG=on)</li>
 *   <li><b>工具</b> — query_alerts(只读并行)/ run_command(危险→审批)</li>
 *   <li><b>审批</b> — 危险命令自动挂起,人工批准/拒绝(一次性令牌)</li>
 *   <li><b>RBAC</b> — operator 角色可读可写,危险命令需确认</li>
 * </ol>
 *
 * <pre>
 * mvn -q compile
 * AGENT_KIT_BASE=../agent-kit/core/target/debug/agent-kit \
 * AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \
 * java -cp "target/classes:../agent-kit/sdk-java/target/agent-kit-sdk-0.1.0.jar:&lt;jackson jars&gt;" \
 *   com.example.opsagent.OpsApp
 * </pre>
 * 完整运行说明见 README.md。
 */
public final class OpsApp {
    public static void main(String[] args) throws Exception {
        String manifest = arg(args, "--manifest", "manifest.json");
        boolean deny = has(args, "--deny");   // 演示拒绝路径

        PluginRuntime plugin = PluginRuntime.builder("ops-agent")
                .llm(new OpsLlm())
                .tool(new QueryAlertsTool())
                .tool(new RunCommandTool())
                .build();

        try (AgentKit kit = AgentKit.builder()
                .manifest(java.nio.file.Path.of(manifest))
                .plugin(plugin)
                .base(java.nio.file.Path.of(resolveBase()))
                .start()) {

            System.out.println("[ops] base pid=" + kit.basePid());
            System.out.println("[ops] status=" + kit.status());

            // 引导:先把运维手册灌入知识库,后面的 RAG 任务才有内容可检索。
            // 引擎的 RAG 由 AGENT_KIT_RAG=on 开启,关闭时内置 retrieval_add 不存在,跳过。
            if ("on".equalsIgnoreCase(System.getenv().getOrDefault("AGENT_KIT_RAG", ""))) {
                System.out.println("\n=== 引导: 灌入运维知识库 ===");
                run(kit, "写入知识库: " + JVM_MANUAL, false);
            } else {
                System.out.println("\n[引导] AGENT_KIT_RAG 未开启,跳过知识库灌入");
            }

            for (String task : tasks(args)) {
                System.out.println("\n=== 任务: " + task + " ===");
                run(kit, task, deny);
            }
        }
    }

    private static final String JVM_MANUAL = """
            JVM 调优手册:
            1. 堆内存:-Xms 与 -Xmx 设为相同值,避免运行期动态扩容;堆上限一般不超过物理内存的 50%。
            2. GC 选型:低延迟服务优先 ZGC(-XX:+UseZGC),通用服务用 G1;大堆低停顿场景 ZGC 收益最明显。
            3. 元空间:-XX:MaxMetaspaceSize 默认无上限,建议显式设置,常见值 256m 至 512m。
            4. 线程池:CPU 密集型核心线程数约等于核数,IO 密集型约为核数的 2 倍。
            5. 故障排查:先用 jstat -gcutil 观察 GC 频率与耗时,再 jmap dump 堆快照,用 MAT 分析大对象与泄漏。
            """;

    private static void run(AgentKit kit, String task, boolean deny) throws Exception {
        RunResult r = kit.run(task);
        while (r.suspended()) {
            System.out.println("[审批] 挂起: " + r.suspendedReason());
            boolean approve = !deny;
            System.out.println("[审批] " + (approve ? "批准" : "拒绝"));
            r = kit.resume(r.resumeToken(), approve);
        }
        System.out.println("[结果] " + r.answer());
        System.out.println("[指标] steps=" + r.steps() + " status=" + r.status());
    }

    private static String[] tasks(String[] args) {
        // 默认跑三个代表性任务:知识问答(→RAG) / 状态查询(→只读工具) / 危险操作(→审批)
        String t = arg(args, "--task", null);
        if (t != null) return new String[]{t};
        return new String[]{
                "JVM 怎么调优?",
                "当前有什么告警?",
                "重启应用服务",
        };
    }

    private static String arg(String[] args, String name, String def) {
        for (int i = 0; i < args.length - 1; i++) {
            if (name.equals(args[i])) return args[i + 1];
        }
        return def;
    }

    private static boolean has(String[] args, String name) {
        for (String a : args) if (name.equals(a)) return true;
        return false;
    }

    private static String resolveBase() {
        String b = System.getenv("AGENT_KIT_BASE");
        if (b == null) throw new IllegalStateException("set AGENT_KIT_BASE=<agent-kit binary>");
        return b;
    }
}
