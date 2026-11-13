# typed channels 设计

> 代码：`core/src/engine/channels.rs`。工具：`channel_write` / `channel_read`。
> 与黑板的关系：team_note 是便签（无 schema 字符串板），通道是"大状态"——JSON 值 + schema 校验 + 合并语义。

## 存储

- 会话草稿区命名空间 `__channel:<name>`（随检查点持久化；会话内跨运行共享）。
- 文档结构：`{ value, schema }`——schema 首写声明后固定。

## 写入语义

| merge | 行为 |
|---|---|
| `replace`（默认） | 整值替换 |
| `append` | 整体数组拼接；对象则按键拼接（同为数组追加，否则替换） |
| `merge` | 对象浅合并（新键覆盖/插入） |

校验对象是**合并后**的值——append/merge 的部分写入只含增量。

## schema（最小子集）

`type`（object/array/string/number/integer/boolean/null）、`properties`（递归）、`required`、`items`、`enum`。
violation 以 `schema violation: <path>: <原因>` 错误返回给模型（可自修正）。

## 并发

写入经 per-Runtime 互斥锁串行化（草稿区 RMW 非原子）；读/写共享同一把锁——读到的一定是某次完整写入之后的值。

## 测试

`typed_channels_validate_schema_and_share_across_runs`：schema 声明、跨运行 append、类型违例、required 违例、自由通道。
