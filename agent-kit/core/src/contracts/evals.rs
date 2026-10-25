#[derive(Debug, Clone)]
pub struct EvalReport {
    pub passed: bool,
    pub detail: String,
}

pub trait Evaluator: Send + Sync {
    fn evaluate(&self, expected: &str, actual: &str) -> EvalReport;
}
