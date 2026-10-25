package com.agentkit.sdk.model;

import java.util.concurrent.CancellationException;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * 基座随每次调用透传的上下文。
 *
 * <p>内核超时后会发 cancel 帧：运行时把对应的调用标记为已取消，长任务应轮询
 * {@link #cancelled()} 或在合适的间隙调用 {@link #checkCancelled()} 提前退出。
 *
 * @param traceId        跨进程的追踪 id（同一会话内相同）
 * @param runId          发起这次调用的运行；工具调用时有值
 * @param idempotencyKey 由 runId 与调用 id 组成；有副作用的工具用它避免恢复后重复执行
 */
public final class CallContext {
    private final String traceId;
    private final String runId;
    private final String idempotencyKey;
    /** 主体的角色（RBAC），由基座随调用透传。 */
    private final java.util.List<String> roles;
    private final AtomicBoolean cancelled = new AtomicBoolean(false);

    public CallContext(String traceId, String runId, String idempotencyKey) {
        this(traceId, runId, idempotencyKey, java.util.List.of());
    }

    public CallContext(String traceId, String runId, String idempotencyKey, java.util.List<String> roles) {
        this.traceId = traceId == null ? "" : traceId;
        this.runId = runId == null ? "" : runId;
        this.idempotencyKey = idempotencyKey == null ? "" : idempotencyKey;
        this.roles = roles == null ? java.util.List.of() : java.util.List.copyOf(roles);
    }

    public String traceId() {
        return traceId;
    }

    public String runId() {
        return runId;
    }

    public String idempotencyKey() {
        return idempotencyKey;
    }

    public java.util.List<String> roles() {
        return roles;
    }

    /** 内核是否已取消这次调用。 */
    public boolean cancelled() {
        return cancelled.get();
    }

    /** 内核已取消这次调用时抛出 {@link CancellationException}。 */
    public void checkCancelled() {
        if (cancelled.get()) {
            throw new CancellationException("call cancelled by the engine");
        }
    }

    /** 由运行时在收到 cancel 帧时调用；业务实现不需要。 */
    public void markCancelled() {
        cancelled.set(true);
    }
}
