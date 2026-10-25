package com.agentkit.sdk.spi;

/** 隔离执行环境。（契约已定义，管线尚未接通） */
@Slot(name = "sandbox", mode = Slot.Mode.REPLACE)
public interface Sandbox {
    record ExecOutput(String stdout, String stderr, int exitCode) {}

    ExecOutput exec(String command) throws Exception;
}
