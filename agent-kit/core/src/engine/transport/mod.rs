//! 消息管线：对外扩展层与骨架各层之间的统一通信通道。
//!
//! - 传输：TCP，长度前缀帧（4 字节大端长度 + UTF-8 JSON）。
//! - 语义：`hello` 握手 -> `hello_ack`；之后内核发 `request`，插件回 `response`；
//!   声明 `multiplex` 能力的插件支持同连接多个在途请求，内核超时后发 `cancel`，
//!   声明 `streaming` 的模型层可在 `response` 之前发 `llm.delta` 事件帧。
//! - 协议规范见仓库根目录 `docs/protocol.md`。

pub mod codec;
pub mod tls;
#[cfg(unix)]
pub mod tls_split;
pub mod envelope;
pub mod server;

pub use envelope::{Envelope, ErrorBody, Kind};
pub use server::{AcceptedSlot, Capabilities, PipelineServer, PluginConn};
