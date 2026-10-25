use crate::contracts::{EvalReport, Evaluator};

/// 规则判分（内置名 `contains`，沿用槽位默认）。期望值支持操作前缀：
///
/// | 写法 | 判定 |
/// | --- | --- |
/// | `文本` 或 `contains:文本` | 实际输出包含该子串 |
/// | `exact:文本` | 完全相等（忽略首尾空白） |
/// | `starts:文本` | 以该子串开头 |
/// | `ends:文本` | 以该子串结尾 |
///
/// 未知前缀按字面的 `contains` 处理，兼容旧清单。
pub struct ContainsEvaluator;

fn check(expected: &str, actual: &str) -> (&'static str, String, String, bool) {
    let (op, needle) = match expected.split_once(':') {
        Some(("exact", rest)) => ("exact", rest.to_string()),
        Some(("contains", rest)) => ("contains", rest.to_string()),
        Some(("starts", rest)) => ("starts", rest.to_string()),
        Some(("ends", rest)) => ("ends", rest.to_string()),
        _ => ("contains", expected.to_string()),
    };
    let actual_trim = actual.trim();
    let needle = needle.as_str();
    let passed = match op {
        "exact" => actual_trim == needle,
        "starts" => actual_trim.starts_with(needle),
        "ends" => actual_trim.ends_with(needle),
        _ => actual_trim.contains(needle),
    };
    (op, needle.to_string(), actual_trim.to_string(), passed)
}

impl Evaluator for ContainsEvaluator {
    fn evaluate(&self, expected: &str, actual: &str) -> EvalReport {
        let (op, needle, actual, passed) = check(expected, actual);
        let detail = if passed {
            format!("{op} {needle:?} matched")
        } else {
            format!("{op} {needle:?} not matched; got {actual:?}")
        };
        EvalReport { passed, detail }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_by_default() {
        assert!(ContainsEvaluator.evaluate("b", "abc").passed);
        assert!(!ContainsEvaluator.evaluate("z", "abc").passed);
    }

    #[test]
    fn rule_prefixes() {
        assert!(ContainsEvaluator.evaluate("exact:abc", " abc \n").passed, "exact 忽略首尾空白");
        assert!(!ContainsEvaluator.evaluate("exact:abc", "abcd").passed);
        assert!(ContainsEvaluator.evaluate("starts:ab", "abcd").passed);
        assert!(!ContainsEvaluator.evaluate("starts:bc", "abcd").passed);
        assert!(ContainsEvaluator.evaluate("ends:cd", "abcd").passed);
        assert!(!ContainsEvaluator.evaluate("ends:bc", "abcd").passed);
    }

    #[test]
    fn unknown_prefix_falls_back_to_contains() {
        // "http:x" 不是已知操作，整个字符串按字面 contains 处理
        assert!(ContainsEvaluator.evaluate("http:x", "see http:x here").passed);
        assert!(!ContainsEvaluator.evaluate("http:x", "see http://x here").passed);
    }
}
