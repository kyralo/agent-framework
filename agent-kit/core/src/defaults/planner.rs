use crate::contracts::Planner;
use crate::error::Result;

/// 不拆解，目标即唯一一步。
pub struct NoopPlanner;

impl Planner for NoopPlanner {
    fn plan(&self, goal: &str) -> Result<Vec<String>> {
        Ok(vec![goal.to_string()])
    }
}
