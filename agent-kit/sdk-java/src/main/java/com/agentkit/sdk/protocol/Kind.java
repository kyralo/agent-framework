package com.agentkit.sdk.protocol;

import com.fasterxml.jackson.annotation.JsonCreator;
import com.fasterxml.jackson.annotation.JsonValue;

public enum Kind {
    HELLO("hello"), HELLO_ACK("hello_ack"), REQUEST("request"), RESPONSE("response"), EVENT("event"),
    CANCEL("cancel"), PING("ping"), PONG("pong");

    private final String wire;

    Kind(String wire) {
        this.wire = wire;
    }

    @JsonValue
    public String wire() {
        return wire;
    }

    @JsonCreator
    public static Kind fromWire(String s) {
        for (Kind k : values()) {
            if (k.wire.equals(s)) return k;
        }
        throw new IllegalArgumentException("unknown frame kind: " + s);
    }
}
