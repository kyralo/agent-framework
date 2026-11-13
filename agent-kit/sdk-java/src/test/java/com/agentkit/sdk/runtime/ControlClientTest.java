package com.agentkit.sdk.runtime;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.agentkit.sdk.protocol.Envelope;
import com.fasterxml.jackson.databind.JsonNode;
import com.agentkit.sdk.protocol.FrameCodec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.protocol.Kind;
import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;

/** 控制连接的请求形状与响应解析，用一个进程内的假基座驱动。 */
class ControlClientTest {

    @Test
    void listRunsReturnsPayloadFromAgentListRuns() throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            AtomicReference<Envelope> req = new AtomicReference<>();
            Thread base = new Thread(() -> {
                try (Socket s = ss.accept()) {
                    s.setSoTimeout(15_000);
                    Envelope hello = FrameCodec.read(s.getInputStream());
                    FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hello.id(),
                            Json.MAPPER.createObjectNode().putArray("accepted").addObject()
                                    .put("slot", "agent").put("mode", "control")));
                    req.set(FrameCodec.read(s.getInputStream()));
                    com.fasterxml.jackson.databind.node.ObjectNode payload = Json.MAPPER.createObjectNode();
                    var runs = payload.putArray("runs").addObject();
                    runs.put("run_id", "r-1").put("profile", "default").put("depth", 0)
                            .putNull("parent_run_id").put("session_id", "s-1")
                            .put("status", "running").put("steps", 3);
                    FrameCodec.write(s.getOutputStream(), Envelope.response(req.get().id(), "", payload));
                    while (FrameCodec.read(s.getInputStream()) != null) {
                        break;
                    }
                } catch (Exception ignored) {
                }
            });
            base.setDaemon(true);
            base.start();

            try (ControlClient client = ControlClient.connect("127.0.0.1", ss.getLocalPort(), null)) {
                JsonNode runs = client.listRuns();
                assertEquals("agent", req.get().slot());
                assertEquals("list_runs", req.get().method());
                assertEquals("r-1", runs.path("runs").get(0).path("run_id").asText());
                assertEquals("running", runs.path("runs").get(0).path("status").asText());
            }
        }
    }

    @Test
    void runSendsInputProfileAndSessionAndParsesTheResult() throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            AtomicReference<Envelope> runReq = new AtomicReference<>();
            Thread base = new Thread(() -> {
                try (Socket s = ss.accept()) {
                    s.setSoTimeout(15_000);
                    Envelope hello = FrameCodec.read(s.getInputStream());
                    FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hello.id(),
                            Json.MAPPER.createObjectNode().putArray("accepted").addObject()
                                    .put("slot", "agent").put("mode", "control")));
                    runReq.set(FrameCodec.read(s.getInputStream()));
                    com.fasterxml.jackson.databind.node.ObjectNode result = Json.MAPPER.createObjectNode()
                            .put("run_id", "r-1").put("session_id", "s-1")
                            .put("status", "finished").put("answer", "hello back")
                            .put("steps", 2)
                            .putNull("resume_token").putNull("suspended_reason");
                    result.set("events", Json.MAPPER.createArrayNode()
                            .add(Json.MAPPER.createObjectNode().put("type", "run_started").put("run_id", "r-1")));
                    FrameCodec.write(s.getOutputStream(), Envelope.response(runReq.get().id(), "", result));
                    // 等关闭；期间可能收到 shutdown
                    while (FrameCodec.read(s.getInputStream()) != null) {
                        break;
                    }
                } catch (Exception ignored) {
                    // 测试结束后连接关闭
                }
            });
            base.setDaemon(true);
            base.start();

            try (ControlClient client = ControlClient.connect("127.0.0.1", ss.getLocalPort(), null)) {
                RunResult r = client.run("hello", new RunOptions("worker", "s-9", java.util.List.of("operator")));
                assertEquals("agent", runReq.get().slot());
                assertEquals("run", runReq.get().method());
                assertEquals("hello", runReq.get().payload().path("input").asText());
                assertEquals("worker", runReq.get().payload().path("profile").asText());
                assertEquals("s-9", runReq.get().payload().path("session_id").asText());

                assertTrue(r.finished());
                assertEquals("hello back", r.answer());
                assertEquals("r-1", r.runId());
                assertEquals("s-1", r.sessionId());
                assertEquals(2, r.steps());
                assertEquals(1, r.events().size());
                assertEquals("run_started", r.events().get(0).path("type").asText());
                assertNull(r.resumeToken());
            }
        }
    }

    @Test
    void errorResponsesBecomeAgentException() throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            Thread base = new Thread(() -> {
                try (Socket s = ss.accept()) {
                    s.setSoTimeout(15_000);
                    Envelope hello = FrameCodec.read(s.getInputStream());
                    FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hello.id(), Json.MAPPER.createObjectNode()));
                    Envelope req = FrameCodec.read(s.getInputStream());
                    FrameCodec.write(s.getOutputStream(),
                            Envelope.failure(req.id(), "", "bad_request", "payload.input (string) is required"));
                    while (FrameCodec.read(s.getInputStream()) != null) {
                        break;
                    }
                } catch (Exception ignored) {
                }
            });
            base.setDaemon(true);
            base.start();

            try (ControlClient client = ControlClient.connect("127.0.0.1", ss.getLocalPort(), null)) {
                AgentException e = assertThrows(AgentException.class, () -> client.run("x", RunOptions.none()));
                assertEquals("bad_request", e.code());
            }
        }
    }

    @Test
    void ioErrorSurfacesWhenBaseClosesEarly() throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            Thread base = new Thread(() -> {
                try (Socket s = ss.accept()) {
                    Envelope hello = FrameCodec.read(s.getInputStream());
                    FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hello.id(), Json.MAPPER.createObjectNode()));
                    FrameCodec.read(s.getInputStream());
                    // 直接关闭连接
                } catch (Exception ignored) {
                }
            });
            base.setDaemon(true);
            base.start();

            try (ControlClient client = ControlClient.connect("127.0.0.1", ss.getLocalPort(), null)) {
                assertThrows(IOException.class, () -> client.run("x", RunOptions.none()));
            }
        }
    }
}
