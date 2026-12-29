use super::*;

const LARGE: u64 = 10_000_000;
const MIN_SEG: u64 = 256 * 1024;

fn sample(policy: &mut Adaptive, bytes_per_sec: u64) {
    let count = policy.target();
    let now = policy.window_start + OBSERVATION;
    policy.observe(now, bytes_per_sec * 2, count, LARGE, false, MIN_SEG);
}

#[test]
fn starting_count_respects_size_site_user_and_mode() {
    let auto = |size, start, hint| Adaptive::new(true, start, 16, size, hint).target();
    assert_eq!(auto(1, 8, None), 1);
    assert_eq!(auto(2, 8, None), 2);
    assert_eq!(auto(3, 8, Some(8)), 2);
    assert_eq!(auto(3, 8, Some(1)), 1);
    assert_eq!(auto(4, 8, None), 4);
    assert_eq!(auto(4, 1, None), 1);
    assert_eq!(auto(6, 8, Some(15)), 4);
    assert_eq!(auto(6, 2, Some(8)), 2);
    assert_eq!(auto(8, 8, None), 8);
    assert_eq!(auto(20, 8, None), 8);
    assert_eq!(auto(20, 16, None), 8);
    assert_eq!(auto(20, 4, None), 4);
    assert_eq!(Adaptive::new(true, 8, 5, 16, None).target(), 5);
    assert_eq!(auto(20, 8, Some(2)), 2);
    assert_eq!(auto(20, 8, Some(8)), 8);
    assert_eq!(auto(20, 1, Some(8)), 1);
    assert_eq!(Adaptive::new(false, 12, 8, 6, None).target(), 6);
    let mut fixed = Adaptive::new(false, 7, 12, 100, Some(3));
    for bps in [1000, 1200, 40, 0, 0, 4000] {
        sample(&mut fixed, bps);
        assert_eq!(fixed.target(), 7);
    }
}

#[test]
fn storage_pressure_only_defers_automatic_expansion_for_this_transfer() {
    let fast = Duration::from_millis(20);
    let slow = Duration::from_millis(90);
    let now = Instant::now();
    let mut plan = Adaptive::new(true, 8, 16, 100, None);
    plan.observe_first_sync(now, 4, slow, fast);
    assert_eq!(plan.target(), 8);
    plan.observe_first_sync(now, 4, fast, slow);
    assert_eq!(plan.target(), 4);
    assert_eq!(plan.learned_start(), None);
    sample(&mut plan, 100);
    assert_eq!(plan.target(), 4);
    sample(&mut plan, 100);
    assert!(plan.target() > 4, "long transfers still probe for more capacity");

    let mut fixed = Adaptive::new(false, 8, 16, 100, None);
    fixed.observe_first_sync(now, 4, fast, slow);
    assert_eq!(fixed.target(), 8);
    let mut limited = Adaptive::new(true, 8, 16, 100, None);
    limited.reject(now, 8, slow);
    limited.observe_first_sync(now, 2, fast, slow);
    assert_eq!(limited.target(), 4);
}

#[test]
fn observe_never_ramps_past_remaining_min_segments() {
    let min_seg = 2 * 1024 * 1024;
    let mut tight = Adaptive::new(true, 8, 16, 2, None);
    assert_eq!(tight.target(), 2);
    tight.observe(
        tight.window_start + OBSERVATION,
        1000,
        2,
        5 * 1024 * 1024,
        false,
        min_seg,
    );
    assert_eq!(tight.target(), 2);

    let mut capped = Adaptive::new(true, 4, 16, 16, None);
    assert_eq!(capped.target(), 4);
    capped.observe(
        capped.window_start + OBSERVATION,
        1000,
        4,
        10 * 1024 * 1024,
        false,
        min_seg,
    );
    assert_eq!(capped.target(), 5);
}

#[test]
fn probes_use_committed_bytes_and_return_unproductive_connections() {
    let mut policy = Adaptive::new(true, 4, 12, 20, None);
    policy.observe(
        policy.window_start + Duration::from_secs(1),
        100,
        4,
        LARGE,
        false,
        MIN_SEG,
    );
    assert_eq!(policy.target(), 4);
    policy.observe(
        policy.window_start + OBSERVATION,
        100,
        4,
        LARGE,
        false,
        MIN_SEG,
    );
    assert_eq!(policy.target(), 8);
    sample(&mut policy, 165);
    assert_eq!(policy.target(), 12);
    assert_eq!(policy.learned_start(), Some(8));
    sample(&mut policy, 169);
    assert_eq!(policy.target(), 8);
    for _ in 0..5 {
        sample(&mut policy, 160);
        assert_eq!(policy.target(), 8);
    }
    sample(&mut policy, 160);
    assert_eq!(policy.target(), 9);
    sample(&mut policy, 161);
    assert_eq!(policy.target(), 8);
}

#[test]
fn persistent_slowdown_shrinks_while_one_noisy_sample_does_not() {
    let mut policy = Adaptive::new(true, 4, 4, 40, None);
    sample(&mut policy, 1000);
    sample(&mut policy, 400);
    assert_eq!(policy.target(), 4);
    sample(&mut policy, 1100);
    sample(&mut policy, 200);
    sample(&mut policy, 260);
    assert_eq!(policy.target(), 2);
    assert_eq!(policy.learned_start(), None);
}

#[test]
fn end_of_file_bandwidth_limit_or_contention_do_not_train() {
    let mut policy = Adaptive::new(true, 4, 12, 40, None);
    for (running, left, limited) in [(4, 180, false), (3, LARGE, false), (4, LARGE, true)] {
        policy.observe(
            policy.window_start + OBSERVATION,
            200,
            running,
            left,
            limited,
            MIN_SEG,
        );
        assert_eq!(policy.target(), 4);
        assert_eq!(policy.learned_start(), None);
    }
    sample(&mut policy, 100);
    assert_eq!(policy.target(), 8);
    policy.observe(
        policy.window_start + OBSERVATION,
        200,
        8,
        LARGE,
        true,
        MIN_SEG,
    );
    assert_eq!(policy.target(), 4);
}

#[test]
fn one_rejection_burst_decreases_once_and_honors_longest_wait() {
    let mut policy = Adaptive::new(true, 8, 16, 32, None);
    let now = policy.window_start;
    assert_eq!(policy.reject(now, 4, Duration::from_secs(1)), Some(2));
    assert_eq!(policy.reject(now, 3, Duration::from_secs(5)), None);
    assert_eq!(policy.target(), 2);
    assert!(!policy.can_launch(now + Duration::from_secs(4)));
    assert!(policy.can_launch(now + Duration::from_secs(5)));
    sample(&mut policy, 500);
    assert_eq!(policy.target(), 2);
    assert_eq!(
        policy.reject(now + Duration::from_secs(5), 2, Duration::from_secs(2)),
        Some(1)
    );
    assert_eq!(policy.learned_start(), None);
}

#[tokio::test]
async fn real_occupancy_is_held_until_retirement_and_released_on_drop() {
    let pool = Arc::new(ConnectionPool::new(8));
    let mut first = pool.join("https://one.test/a");
    let mut second = pool.join("https://two.test/b");
    assert_eq!(first.sync(8, 0), 8);
    assert_eq!(second.sync(8, 0), 0);
    assert_eq!(first.sync(8, 8), 4);
    assert_eq!(second.sync(8, 0), 0);
    assert_eq!(first.sync(8, 6), 4);
    tokio::time::timeout(Duration::from_secs(1), second.changed())
        .await
        .unwrap();
    assert_eq!(second.sync(8, 0), 2);
    assert_eq!(first.sync(8, 4), 4);
    assert_eq!(second.sync(8, 2), 4);
    pool.resize(3);
    assert_eq!(first.sync(8, 4), 2);
    assert_eq!(second.sync(8, 4), 1);
    let mut tiny = pool.join("https://three.test/c");
    assert_eq!(tiny.sync(1, 0), 0);
    assert_eq!(first.sync(8, 2), 1);
    assert_eq!(second.sync(8, 1), 1);
    assert_eq!(tiny.sync(1, 0), 0);
    assert_eq!(first.sync(8, 1), 1);
    assert_eq!(tiny.sync(1, 0), 1);
    drop(second);
    pool.resize(10);
    assert_eq!(first.sync(10, 1), 9);
}

#[tokio::test]
async fn sequential_waiter_is_woken_when_only_slot_is_freed() {
    let pool = Arc::new(ConnectionPool::new(1));
    let mut first = pool.join("https://one.test/a");
    let mut waiter = pool.join("https://two.test/b");
    first.acquire_one().await;
    assert_eq!(waiter.sync(1, 0), 0);
    let wait = tokio::spawn(async move {
        waiter.acquire_one().await;
    });
    tokio::task::yield_now().await;
    assert!(!wait.is_finished());
    drop(first);
    tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .unwrap()
        .unwrap();
    assert!(pool.0.lock().unwrap().requests.is_empty());
}

#[test]
fn learned_origin_limits_are_shared_bounded_and_do_not_retain_secrets() {
    let pool = Arc::new(ConnectionPool::new(16));
    let mut first = pool.join("https://user:pw@files.test:443/signed?token=secret");
    assert_eq!(first.sync(4, 0), 4);
    first.learn(2, true);
    first.learn(10, false);
    let mut next = pool.join("https://files.test/other");
    assert_eq!(next.hint, Some(2));
    assert_eq!(next.sync(8, 0), 0);
    assert_eq!(first.sync(4, 4), 1);
    assert_eq!(next.sync(8, 0), 0);
    assert_eq!(first.sync(4, 1), 1);
    assert_eq!(next.sync(8, 0), 1);
    let mut other = pool.join("https://files.test:8443/other");
    assert_eq!(other.hint, None);
    assert_eq!(other.sync(8, 0), 8);
    {
        let mut book = pool.0.lock().unwrap();
        assert_eq!(book.hosts.keys().next().unwrap(), "https://files.test");
        book.hosts.values_mut().next().unwrap().until = Instant::now();
    }
    assert_eq!(pool.join("https://files.test/third").hint, None);
    for i in 0..(MAX_HOSTS + 5) {
        pool.join(&format!("https://h{i}.test/")).learn(6, false);
    }
    assert_eq!(pool.0.lock().unwrap().hosts.len(), MAX_HOSTS);
}
