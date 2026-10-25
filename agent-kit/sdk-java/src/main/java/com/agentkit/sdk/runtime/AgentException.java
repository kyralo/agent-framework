package com.agentkit.sdk.runtime;

import java.io.IOException;

/** 基座返回的错误（`error.code` + `error.message`）。 */
public final class AgentException extends IOException {
    private static final long serialVersionUID = 1L;

    private final String code;

    public AgentException(String code, String message) {
        super(code + ": " + message);
        this.code = code;
    }

    public String code() {
        return code;
    }
}
