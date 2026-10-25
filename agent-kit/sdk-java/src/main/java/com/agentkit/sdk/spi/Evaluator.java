package com.agentkit.sdk.spi;

/** 评测判分。（契约已定义，管线尚未接通） */
@Slot(name = "evals", mode = Slot.Mode.REPLACE)
public interface Evaluator {
    record Report(boolean passed, String detail) {}

    Report evaluate(String expected, String actual);
}
