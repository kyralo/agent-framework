# CI 与构建

> 工作流：`.github/workflows/ci.yml`（仓库根）。

## Rust job（working-directory: agent-kit/core）

| 步骤 | 命令 | 目的 |
|---|---|---|
| cargo test (all features) | `cargo test --locked --all-features` | 全量用例 + test-hooks 钩子（spawn 失败注入） |
| cargo test (default features) | `cargo test --locked` | 生产默认编译分支（钩子排除）双向门禁 |
| cargo clippy (all features) | `cargo clippy --locked --all-targets --all-features -- -D warnings` | lint 零容忍 |
| cargo clippy (default) | `cargo clippy --locked --all-targets -- -D warnings` | 默认分支 lint |

## 其他 job

- **Python**：setup-python → `python -m unittest discover -s tests`（working-directory: sdk-python）。
- **TypeScript**：`npm ci && npm test`（node:test）。
- **Java**：`mvn test`（JUnit5 + surefire）。

## 本地对齐命令

```bash
cd agent-kit/core && cargo test --all-features     # 与 CI 同款全量
cd agent-kit/core && cargo clippy --all-targets --all-features -- -D warnings
cd agent-kit/sdk-python && python3 -m unittest discover -s tests   # PYTHONPATH=.
cd agent-kit/sdk-typescript && npm ci && npm test
cd agent-kit/sdk-java && mvn test
```

## 约定

- `--locked`：Cargo.lock 必须与 manifest 同步提交。
- 发布/部署产物使用**默认 features** 构建（`test-hooks` 仅测试，见 Cargo.toml 注释）。
- 提交纪律：已推送的 commit 不 amend——追加新提交（历史上有过 amend 导致与 origin 分叉的教训，见[过程记录](../process/audit-log.md)）。
