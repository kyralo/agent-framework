package com.agentkit.sdk.protocol;

import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;

/** 线上每一帧的外层结构，与 Rust 侧 `pipeline::Envelope` 一一对应。 */
public record Envelope(
        int v,
        String id,
        Kind kind,
        String slot,
        String method,
        @JsonProperty("trace_id") String traceId,
        JsonNode payload,
        ErrorBody error,
        @JsonProperty("deadline_ms") Long deadlineMs,
        @JsonProperty("seq") Long seq) {

    public static final int VERSION = 1;

    public Envelope {
        if (slot == null) slot = "";
        if (method == null) method = "";
        if (traceId == null) traceId = "";
    }

    public static Envelope hello(String id, JsonNode payload) {
        return new Envelope(VERSION, id, Kind.HELLO, "", "", "", payload, null, null, null);
    }

    /** 对 hello 的应答（假基座与测试用它，真实基座在 Rust 侧）。 */
    public static Envelope helloAck(String id, JsonNode payload) {
        return new Envelope(VERSION, id, Kind.HELLO_ACK, "", "", "", payload, null, null, null);
    }

    public static Envelope response(String id, String traceId, JsonNode payload) {
        return new Envelope(VERSION, id, Kind.RESPONSE, "", "", traceId, payload, null, null, null);
    }

    public static Envelope failure(String id, String traceId, String code, String message) {
        return new Envelope(VERSION, id, Kind.RESPONSE, "", "", traceId, null, new ErrorBody(code, message), null, null);
    }

    /** 取消帧：id 是要取消的请求 id。 */
    public static Envelope cancel(String id) {
        return new Envelope(VERSION, id, Kind.CANCEL, "", "", "", null, null, null, null);
    }

    /** 心跳应答：id 与对应 ping 相同。 */
    public static Envelope pong(String id) {
        return new Envelope(VERSION, id, Kind.PONG, "", "", "", null, null, null, null);
    }

    /** 流式增量事件帧：id 是它所属的请求 id；调用仍以一个完整的 response 收尾。 */
    public static Envelope event(String id, String method, JsonNode payload) {
        return new Envelope(VERSION, id, Kind.EVENT, "", method, "", payload, null, null, null);
    }

    /** 带总线序号的事件帧：客户端按 seq 去重/补发。 */
    public static Envelope eventSeq(String id, String method, JsonNode payload, long seq) {
        return new Envelope(VERSION, id, Kind.EVENT, "", method, "", payload, null, null, seq);
    }
}
