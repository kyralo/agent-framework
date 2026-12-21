# Agent Kit 基座：多阶段构建（Rust 编译 → 精简运行时镜像）
#
# docker build -t agent-kit .
# docker run -p 7878:7878 -v $(pwd)/manifest.json:/app/manifest.json agent-kit

# ---- 阶段 1：编译 Rust 基座 ----
FROM rust:1.89-slim AS builder

# ring（rustls）与 rusqlite bundled 都要编译 C 代码——slim 镜像的工具链不保证
# 完整，显式安装（幂等；缺 cc/perl 是 Docker 构建最常见的失败原因）
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential perl pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
# core/ 内含 Cargo.toml/Cargo.lock——整体拷入（.dockerignore 排除 target 等）
COPY core/ ./
RUN cargo build --release --locked

# ---- 阶段 2：运行时 ----
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# 非 root 用户
RUN useradd -m -u 1000 agentkit
USER agentkit

WORKDIR /app
COPY --from=builder /build/target/release/agent-kit /usr/local/bin/agent-kit
RUN ln -s /usr/local/bin/agent-kit /app/agent-kit

# 默认清单（可被 volume 覆盖）
COPY manifest.minimal.json /app/manifest.json

# 健康检查：探 /healthz（基座真实在服务），而不是只校验清单文件。
# 注意：/healthz 与 /metrics 同端口——容器部署必须保留 AGENT_KIT_METRICS_PORT
#（本文件与 docker-compose 均已设 9090）；需完全解耦时由部署层加独立探针兜底。
HEALTHCHECK --interval=30s --timeout=3s --retries=3 \
    CMD curl -sf http://127.0.0.1:${AGENT_KIT_METRICS_PORT:-9090}/healthz || exit 1

# 指标端口（可选）
ENV AGENT_KIT_METRICS_PORT=9090
EXPOSE 7878 9090

# 启动
ENTRYPOINT ["agent-kit"]
CMD ["serve", "--manifest", "/app/manifest.json", "--listen", "0.0.0.0:7878"]
