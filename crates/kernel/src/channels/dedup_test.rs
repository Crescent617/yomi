use super::{should_skip_duplicate, DedupHint, EventDedup};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn duplicate_and_ttl_expiry() {
    let dedup = EventDedup::new();
    let start = Instant::now();
    assert!(dedup.check_and_insert_at("k".into(), None, start));
    assert!(!dedup.check_and_insert_at("k".into(), None, start));
    assert!(dedup.check_and_insert_at("other".into(), None, start));

    let ttl = Some(Duration::from_secs(5));
    assert!(dedup.check_and_insert_at("ttl".into(), ttl, start));
    assert!(!dedup.check_and_insert_at("ttl".into(), ttl, start + Duration::from_secs(4)));
    assert!(dedup.check_and_insert_at("ttl".into(), ttl, start + Duration::from_secs(5)));

    // 不过期键不被过期项的后续插入误删
    assert!(!dedup.check_and_insert_at("k".into(), None, start + Duration::from_secs(10)));
}

#[test]
fn capacity_stays_bounded_and_expired_overwrite_never_evicts_new_entry() {
    let cap = 3;
    let dedup = EventDedup::with_capacity(cap);
    let ttl = Some(Duration::from_secs(10));
    let start = Instant::now();
    assert!(dedup.check_and_insert_at("a".into(), ttl, start));
    assert!(dedup.check_and_insert_at("b".into(), None, start));
    assert!(dedup.check_and_insert_at("c".into(), None, start));

    // a 过期后被同 key 重新插入，order 里残留两条 a 的旧/新序号；
    // 继续塞满并触发多轮驱逐，新 a 不能在旧序号出队时被误删。
    let later = start + Duration::from_secs(11);
    assert!(dedup.check_and_insert_at("a".into(), None, later));
    for k in ["d", "e", "f", "g", "h", "i"] {
        assert!(dedup.check_and_insert_at(k.to_string(), None, later));
        assert!(!dedup.check_and_insert_at(k.to_string(), None, later));
    }
    // 最近插入且仍在容量内的键保留
    assert!(!dedup.check_and_insert_at("i".into(), None, later));
    assert!(!dedup.check_and_insert_at("h".into(), None, later));

    for i in 0..50 {
        dedup.check_and_insert(format!("bulk-{i}"), None);
        assert!(!dedup.check_and_insert(format!("bulk-{i}"), None));
    }
    assert!(dedup.inner.lock().unwrap().entries.len() <= cap);
    assert!(dedup.inner.lock().unwrap().order.len() <= cap);
}

#[test]
fn concurrent_check_and_insert_admits_exactly_one() {
    let dedup = Arc::new(EventDedup::new());
    let handles: Vec<_> = (0..32)
        .map(|_| {
            let d = Arc::clone(&dedup);
            std::thread::spawn(move || d.check_and_insert("same".into(), None))
        })
        .collect();
    let admitted = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(admitted, 1);
}

#[test]
fn should_skip_duplicate_handles_missing_hint() {
    let dedup = EventDedup::new();
    assert!(!should_skip_duplicate(&dedup, None));
    let hint = || {
        Some(DedupHint {
            key: "h1".into(),
            ttl: None,
        })
    };
    assert!(!should_skip_duplicate(&dedup, hint()));
    assert!(should_skip_duplicate(&dedup, hint()));
}
