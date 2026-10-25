use crate::contracts::events::EventSource;

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub run_id: String,
    pub tool: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Granted,
    Denied,
    /// 现在无法决定：运行挂起，等入口稍后用恢复令牌回复。
    Pending,
}

/// 接入层的前端抽象（CLI / 控制连接 / HTTP 的共同部分）。
pub trait Frontend: Send + Sync {
    fn name(&self) -> &str;
    /// 订阅事件，把事件呈现给用户。
    fn attach(&self, source: &dyn EventSource);
    fn approve(&self, req: &ApprovalRequest) -> Approval;
}
