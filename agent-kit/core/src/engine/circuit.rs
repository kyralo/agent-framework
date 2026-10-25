//! 断路器：滑动窗口内的失败率超过阈值后打开，拒绝后续调用；
//! 冷却期后进入半开状态，放一个探测请求——成功则关闭（恢复），失败则重新打开。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,   // 正常（失败率未达阈值）
    Open,     // 打开（拒绝所有调用）
    HalfOpen, // 半开（放一个探测请求）
}

pub struct CircuitBreaker {
    /// 滑动窗口大小（最近 N 次调用）。
    window: u64,
    /// 失败率阈值（0.0 ~ 1.0）。
    failure_threshold: f64,
    /// 打开后的冷却期。
    cooldown: Duration,
    /// 状态转换时间戳（epoch ms）。
    state_changed_at: AtomicU64,
    state: std::sync::atomic::AtomicU8, // 0=Closed, 1=Open, 2=HalfOpen
    /// 滑动窗口的位图（1=成功, 0=失败），用循环移位实现。
    results: AtomicU64,
    count: AtomicU64,
}

impl CircuitBreaker {
    pub fn new(window: u64, failure_threshold: f64, cooldown: Duration) -> Self {
        CircuitBreaker {
            window,
            failure_threshold,
            cooldown,
            state_changed_at: AtomicU64::new(0),
            state: std::sync::atomic::AtomicU8::new(0),
            results: AtomicU64::new(u64::MAX), // 初始全 1（全成功）
            count: AtomicU64::new(0),
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn state(&self) -> CircuitState {
        match self.state.load(Ordering::SeqCst) {
            0 => CircuitState::Closed,
            1 => {
                // 检查冷却期是否已过
                let opened_at = self.state_changed_at.load(Ordering::SeqCst);
                if Self::now_ms().saturating_sub(opened_at) >= self.cooldown.as_millis() as u64 {
                    self.state.store(2, Ordering::SeqCst);
                    self.state_changed_at.store(Self::now_ms(), Ordering::SeqCst);
                    CircuitState::HalfOpen
                } else {
                    CircuitState::Open
                }
            }
            _ => CircuitState::HalfOpen,
        }
    }

    /// 调用前检查：返回 false 表示断路器打开，应快速失败。
    pub fn allow(&self) -> bool {
        match self.state() {
            CircuitState::Closed => true,
            CircuitState::HalfOpen => true, // 半开放一个探测
            CircuitState::Open => false,
        }
    }

    /// 调用后记录结果。
    pub fn record(&self, success: bool) {
        let n = self.count.fetch_add(1, Ordering::SeqCst);
        let results = self.results.load(Ordering::SeqCst);
        let new_results = if success {
            (results << 1) | 1
        } else {
            results << 1
        };
        self.results.store(new_results, Ordering::SeqCst);

        // 半开状态：一个请求就决定开关
        if self.state.load(Ordering::SeqCst) == 2 {
            if success {
                self.state.store(0, Ordering::SeqCst); // 关闭
                self.state_changed_at.store(Self::now_ms(), Ordering::SeqCst);
                // 重置窗口
                self.results.store(u64::MAX, Ordering::SeqCst);
                self.count.store(0, Ordering::SeqCst);
            } else {
                self.state.store(1, Ordering::SeqCst); // 重新打开
                self.state_changed_at.store(Self::now_ms(), Ordering::SeqCst);
            }
            return;
        }

        // 关闭状态：检查滑动窗口失败率
        if n + 1 >= self.window {
            let failures = (0..self.window.min(64)).filter(|i| {
                (new_results >> i) & 1 == 0
            }).count();
            let rate = failures as f64 / self.window.min(64) as f64;
            if rate >= self.failure_threshold {
                self.state.store(1, Ordering::SeqCst);
                self.state_changed_at.store(Self::now_ms(), Ordering::SeqCst);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_consecutive_failures_and_recovers() {
        let cb = CircuitBreaker::new(5, 0.6, Duration::from_millis(100));
        // 5 次中 3 次失败（60%）→ 打开
        for ok in [true, false, true, false, false] {
            cb.record(ok);
        }
        assert_eq!(cb.state(), CircuitState::Open, "失败率 60% ≥ 阈值 60% → 打开");
        assert!(!cb.allow(), "打开时拒绝调用");

        // 等冷却期过后半开
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.allow(), "半开放一个探测");

        // 探测成功 → 关闭
        cb.record(true);
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.allow());
    }

    #[test]
    fn stays_closed_below_threshold() {
        let cb = CircuitBreaker::new(10, 0.5, Duration::from_secs(1));
        for i in 0..20 {
            cb.record(i % 4 != 0); // 25% 失败率
        }
        assert_eq!(cb.state(), CircuitState::Closed, "失败率 25% < 50% 阈值");
    }
}
