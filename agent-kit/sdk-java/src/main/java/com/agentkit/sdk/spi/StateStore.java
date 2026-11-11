package com.agentkit.sdk.spi;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Optional;

/** 检查点/草稿区存取（replace，经管线接通）。
 *
 * <p>状态以不透明 JSON 透传（字段即内核 RunState 序列化形状，实现无需解析）。
 * 错误透传：保存失败会使该 run 以 Failed 收场——实现须自行保证可用性与容灾。
 * 事件流持久化与 blob 回收仅内核 sqlite 内置后端提供，远端实现自行取舍。 */
@Slot(name = "state_store", mode = Slot.Mode.REPLACE, wired = true)
public interface StateStore {
    /** 保存整份运行状态（内核每次状态机迁移调用一次）。 */
    void saveRun(JsonNode state);

    /** 取回运行状态；无检查点返回 {@link Optional#empty()}。 */
    Optional<JsonNode> loadRun(String runId);

    /** 保存会话草稿区：{@code scratch = {namespace: value}}（内核限制每命名空间 64KiB、每会话 32 个）。 */
    void saveScratch(String sessionId, JsonNode scratch);

    /** 读取会话草稿区；无数据返回 null 或空对象。 */
    JsonNode loadScratch(String sessionId);
}
