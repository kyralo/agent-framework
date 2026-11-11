package com.agentkit.sdk.spi;

/** 隔离执行环境。（隔离执行环境（replace，经管线接通；内核注册 run_command 工具，超时/输出上限由实现负责）。） */
@Slot(name = "sandbox", mode = Slot.Mode.REPLACE, wired = true)
public interface Sandbox {
    record ExecOutput(String stdout, String stderr, int exitCode) {}

    ExecOutput exec(String command) throws Exception;
}
