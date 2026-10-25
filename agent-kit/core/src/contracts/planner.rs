use crate::error::Result;

pub trait Planner: Send + Sync {
    fn plan(&self, goal: &str) -> Result<Vec<String>>;
}
