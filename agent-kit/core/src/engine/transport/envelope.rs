use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Hello,
    HelloAck,
    Request,
    Response,
    Event,
    /// 请求内核放弃某个在途请求：`id` 指明要取消的请求 id。
    Cancel,
    /// 心跳探测（`id` 用于匹配 pong；payload 不承载语义）。
    Ping,
    /// 心跳应答（`id` 与对应 ping 相同）。
    Pong,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// 线上每一帧的外层结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u32,
    pub id: String,
    pub kind: Kind,
    #[serde(default)]
    pub slot: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub trace_id: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    /// 请求的绝对截止时间（Unix 纪元毫秒）。内核按调用类型设置，插件据此提前放弃长任务。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// 事件帧的总线单调序号（仅 `kind = event`）。客户端断线重连后用它做补发去重；
    /// 非事件帧缺省不序列化，旧客户端忽略未知字段即可。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl Envelope {
    pub fn request(id: &str, slot: &str, method: &str, trace_id: &str, payload: Value) -> Self {
        Envelope {
            v: 1,
            id: id.to_string(),
            kind: Kind::Request,
            slot: slot.to_string(),
            method: method.to_string(),
            trace_id: trace_id.to_string(),
            payload,
            error: None,
            deadline_ms: None,
            seq: None,
        }
    }

    /// 给请求标注绝对截止时间（Unix 纪元毫秒）。
    pub fn with_deadline(mut self, deadline_ms: u64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    /// 取消帧：`id` 是要取消的请求 id。
    pub fn cancel(id: &str) -> Self {
        Envelope {
            kind: Kind::Cancel,
            ..Self::request(id, "", "", "", Value::Null)
        }
    }

    /// 心跳探测帧：`id` 由探测方递增生成，pong 原样回填。
    pub fn ping(id: &str) -> Self {
        Envelope {
            kind: Kind::Ping,
            ..Self::request(id, "", "", "", Value::Null)
        }
    }

    /// 心跳应答帧。
    pub fn pong(id: &str) -> Self {
        Envelope {
            kind: Kind::Pong,
            ..Self::request(id, "", "", "", Value::Null)
        }
    }

    /// 流式增量事件帧：`id` 是它所属的请求 id，调用仍以一个完整的 response 收尾。
    pub fn llm_delta(id: &str, seq: u64, text: &str) -> Self {
        Envelope {
            kind: Kind::Event,
            method: "llm.delta".to_string(),
            payload: serde_json::json!({ "seq": seq, "text": text }),
            ..Self::response(id, Value::Null)
        }
    }

    /// 通用事件帧（控制连接实时推送用）：`payload` 即事件本身。
    pub fn event(id: &str, method: &str, payload: Value) -> Self {
        Envelope {
            kind: Kind::Event,
            method: method.to_string(),
            payload,
            ..Self::response(id, Value::Null)
        }
    }

    /// 带总线序号的事件帧：客户端按 `seq` 去重/补发。
    pub fn event_seq(id: &str, method: &str, payload: Value, seq: u64) -> Self {
        Envelope { seq: Some(seq), ..Self::event(id, method, payload) }
    }

    pub fn response(id: &str, payload: Value) -> Self {
        Envelope {
            v: 1,
            id: id.to_string(),
            kind: Kind::Response,
            slot: String::new(),
            method: String::new(),
            trace_id: String::new(),
            payload,
            error: None,
            deadline_ms: None,
            seq: None,
        }
    }

    pub fn failure(id: &str, code: &str, message: &str) -> Self {
        Envelope {
            error: Some(ErrorBody { code: code.to_string(), message: message.to_string() }),
            ..Self::response(id, Value::Null)
        }
    }

    pub fn hello_ack(id: &str, payload: Value) -> Self {
        Envelope { kind: Kind::HelloAck, ..Self::response(id, payload) }
    }
}
