use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Mutex;
use std::thread;

use crate::contracts::events::{Handler, SeqHandler};
use crate::contracts::{Event, EventSource};

/// 历史日志上限：超出丢弃最旧的事件（`since` 在环绕后只返回仍在日志里的部分）。
const MAX_LOG: usize = 16 * 1024;
/// 每个订阅者的有界队列：慢订阅者满时丢弃新事件（发布者永不被拖住）。
const SUBSCRIBER_QUEUE: usize = 1024;

struct Logged {
    seq: u64,
    event: Event,
}

/// 事件总线：发布、订阅、保留历史。引擎自己持有，不是可替换槽位。
///
/// 发布非阻塞：事件先进有界历史日志（环绕丢弃最旧），再逐个投递到各订阅者的
/// 有界通道；每个订阅者在自己的线程里消费，慢订阅者满队即丢（打印一次警告），
/// 不会拖住内循环。
#[derive(Default)]
pub struct EventBus {
    log: Mutex<VecDeque<Logged>>,
    next_seq: AtomicU64,
    subscribers: Mutex<Vec<SyncSender<(u64, Event)>>>,
    dropped: AtomicU64,
    /// 发布计数(供 Prometheus 共享实例拉取)。
    pub published: AtomicU64,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, event: Event) {
        self.published.fetch_add(1, Ordering::SeqCst);
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut log) = self.log.lock() {
            if log.len() >= MAX_LOG {
                log.pop_front();
            }
            log.push_back(Logged { seq, event: event.clone() });
        }
        if let Ok(mut subs) = self.subscribers.lock() {
            let mut dead = vec![];
            for (i, tx) in subs.iter().enumerate() {
                match tx.try_send((seq, event.clone())) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        let n = self.dropped.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            eprintln!("[event] a slow subscriber's queue is full; dropping newer events (count={n})");
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => dead.push(i),
                }
            }
            for i in dead.into_iter().rev() {
                subs.remove(i);
            }
        }
    }

    /// 当前单调序号：配合 [`since`](Self::since) 取"某一时刻之后"的事件。
    pub fn mark(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }

    /// 序号 `from` 之后的事件（环绕丢弃的部分无法找回）。
    pub fn since(&self, from: u64) -> Vec<Event> {
        self.log
            .lock()
            .map(|l| l.iter().filter(|e| e.seq >= from).map(|e| e.event.clone()).collect())
            .unwrap_or_default()
    }

    pub fn history(&self) -> Vec<Event> {
        self.log.lock().map(|l| l.iter().map(|e| e.event.clone()).collect()).unwrap_or_default()
    }

    /// 日志里仍保留的最老序号。
    pub fn oldest_seq(&self) -> u64 {
        self.log.lock().map(|l| l.front().map(|e| e.seq).unwrap_or(u64::MAX)).unwrap_or(u64::MAX)
    }

    /// `since(from)` 是否不完整（`from` 之后的某些事件已被环绕丢弃）。
    ///
    /// 注意方向：日志里**保留着更老的事件**（`oldest_seq < from`）只说明历史更长，
    /// 不代表缺失；只有最老序号已经**越过** `from`（`oldest_seq > from`）才发生了丢弃。
    pub fn truncated_since(&self, from: u64) -> bool {
        // 空日志没有可缺失的事件；不能拿 oldest_seq() 的 u64::MAX 哨兵值比较。
        self.log
            .lock()
            .map(|l| l.front().map(|e| e.seq > from).unwrap_or(false))
            .unwrap_or(false)
    }

    /// 被丢弃的事件总数（慢订阅者满队 + 历史环绕）。
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }

    pub fn len(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl EventSource for EventBus {
    fn subscribe(&self, handler: Handler) {
        self.subscribe_seq(Box::new(move |event, _| handler(event)));
    }

    fn subscribe_seq(&self, handler: SeqHandler) {
        let (tx, rx) = sync_channel::<(u64, Event)>(SUBSCRIBER_QUEUE);
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push(tx);
        }
        thread::Builder::new()
            .name("agentkit-event-subscriber".to_string())
            .spawn(move || {
                while let Ok((seq, event)) = rx.recv() {
                    handler(&event, seq);
                }
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::Event;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn started(id: &str) -> Event {
        Event::RunStarted {
            run_id: id.to_string(),
            parent_run_id: None,
            session_id: "s".to_string(),
            profile: "default".to_string(),
        }
    }

    #[test]
    fn mark_and_since_are_monotonic() {
        let bus = EventBus::new();
        let m0 = bus.mark();
        bus.publish(started("a"));
        bus.publish(started("b"));
        assert_eq!(bus.since(m0).len(), 2);
        let m1 = bus.mark();
        bus.publish(started("c"));
        assert_eq!(bus.since(m1).len(), 1);
        assert_eq!(bus.since(m0).len(), 3);
    }

    #[test]
    fn truncated_since_only_flags_actual_drops() {
        let bus = EventBus::new();
        assert!(!bus.truncated_since(0), "空日志不应报告事件缺失");
        bus.publish(started("old"));
        let before = bus.mark();
        // 日志里保留着更老的事件（oldest < before）只说明历史更长，不是缺失。
        assert!(!bus.truncated_since(before), "保留更老事件不应误报事件缺失");

        // 填满历史日志触发环绕：最老序号越过 before 才是真正的缺失。
        for i in 0..(MAX_LOG + 8) {
            bus.publish(started(&format!("e{i}")));
        }
        assert!(bus.truncated_since(before), "环绕后应报告事件缺失");
        assert!(!bus.truncated_since(bus.oldest_seq()), "从最老序号开始取是完整的");
    }

    #[test]
    fn slow_subscribers_do_not_block_publish_and_overflow_drops() {
        let bus = EventBus::new();
        let handled = Arc::new(AtomicUsize::new(0));
        let counter = handled.clone();
        bus.subscribe(Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(2)); // 慢订阅者
        }));
        thread::sleep(Duration::from_millis(50)); // 等消费线程就位

        let began = Instant::now();
        for i in 0..2000 {
            bus.publish(started(&format!("e{i}")));
        }
        let publish_time = began.elapsed();
        // 2000 条 × 2ms 的消费至少需要 4 秒；发布绝不能跟着等这么久。
        assert!(publish_time < Duration::from_millis(1500), "发布被慢订阅者拖住：{publish_time:?}");
        thread::sleep(Duration::from_millis(300));
        assert!(bus.dropped_count() > 0, "满队后应有事件被丢弃");
        let seen = handled.load(Ordering::SeqCst);
        assert!(seen <= SUBSCRIBER_QUEUE + 100, "慢订阅者不该处理完所有事件：{seen}");
    }
}
