package com.agentkit.sdk.spi;

/** 评测判分。（评测判分（replace，经管线接通；fail-closed——实现失败按 FAIL 处理）。） */
@Slot(name = "evals", mode = Slot.Mode.REPLACE, wired = true)
public interface Evaluator {
    record Report(boolean passed, String detail) {}

    Report evaluate(String expected, String actual);
}
