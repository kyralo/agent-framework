use crate::contracts::model::CallCtx;

pub trait Tracer: Send + Sync {
    fn span(&self, ctx: &CallCtx, name: &str, detail: &str);
}
