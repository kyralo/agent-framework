package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonCreator;
import com.fasterxml.jackson.annotation.JsonValue;

/** 工具的副作用等级，骨架的权限策略据此决定放行、询问还是拒绝。 */
public enum SideEffect {
    READ("read"), WRITE("write"), DANGEROUS("dangerous");

    private final String wire;

    SideEffect(String wire) {
        this.wire = wire;
    }

    @JsonValue
    public String wire() {
        return wire;
    }

    @JsonCreator
    public static SideEffect fromWire(String s) {
        for (SideEffect e : values()) {
            if (e.wire.equals(s)) return e;
        }
        throw new IllegalArgumentException("unknown side effect: " + s);
    }
}
