//! Admission for outbound work: per-host concurrency and per-minute windows,
//! one adaptive entry for the keeper server, a global bound on source
//! fetches, and the backfill budgets. Acquisition never blocks: a saturated
//! gate says how long to defer, so one slow host cannot stall the queue.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
/// How long to defer when a gate is at its concurrency limit.
pub const BUSY_DEFER: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimiterConfig {
    pub server_concurrency: usize,
    pub server_concurrency_max: usize,
    pub server_per_minute: u32,
    pub source_host_concurrency: usize,
    pub source_host_per_minute: u32,
    pub source_concurrency_total: usize,
    /// 0 is unlimited.
    pub backfill_retains_per_minute: u32,
    /// 0 is unlimited.
    pub backfill_bytes_per_hour: u64,
}

impl Default for LimiterConfig {
    fn default() -> Self {
        Self {
            server_concurrency: 4,
            server_concurrency_max: 16,
            server_per_minute: 120,
            source_host_concurrency: 2,
            source_host_per_minute: 30,
            source_concurrency_total: 8,
            backfill_retains_per_minute: 20,
            backfill_bytes_per_hour: 2 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
struct Gate {
    limit: usize,
    active: usize,
    per_minute: u32,
    window: VecDeque<Instant>,
    parked_until: Option<Instant>,
}

impl Gate {
    fn new(limit: usize, per_minute: u32) -> Self {
        Self {
            limit: limit.max(1),
            active: 0,
            per_minute,
            window: VecDeque::new(),
            parked_until: None,
        }
    }

    fn try_acquire(&mut self, now: Instant) -> Result<(), Duration> {
        if let Some(until) = self.parked_until {
            if until > now {
                return Err(until - now);
            }
            self.parked_until = None;
        }
        while self
            .window
            .front()
            .is_some_and(|started| now.duration_since(*started) >= MINUTE)
        {
            self.window.pop_front();
        }
        if self.active >= self.limit {
            return Err(BUSY_DEFER);
        }
        if self.per_minute > 0 && self.window.len() >= self.per_minute as usize {
            let oldest = *self.window.front().expect("window is full");
            return Err((oldest + MINUTE)
                .saturating_duration_since(now)
                .max(BUSY_DEFER));
        }
        self.window.push_back(now);
        self.active += 1;
        Ok(())
    }
}

/// Held for the duration of one request.
#[derive(Debug)]
pub struct Permit {
    gate: Arc<Mutex<Gate>>,
    _total: Option<OwnedSemaphorePermit>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut gate = self.gate.lock().expect("gate lock");
        gate.active = gate.active.saturating_sub(1);
    }
}

#[derive(Debug)]
struct Adaptation {
    window_start: Instant,
    pressured: bool,
}

#[derive(Debug, Default)]
struct HostHistory {
    cutoffs: VecDeque<Instant>,
}

#[derive(Debug)]
struct Budget {
    events: VecDeque<(Instant, u64)>,
}

impl Budget {
    fn spent(&mut self, now: Instant, window: Duration) -> u64 {
        while self
            .events
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= window)
        {
            self.events.pop_front();
        }
        self.events.iter().map(|(_, amount)| amount).sum()
    }

    fn reset_in(&self, now: Instant, window: Duration) -> Duration {
        self.events.front().map_or(Duration::ZERO, |(at, _)| {
            (*at + window).saturating_duration_since(now)
        })
    }
}

#[derive(Debug)]
pub struct Limiter {
    config: LimiterConfig,
    keeper: Arc<Mutex<Gate>>,
    adaptation: Mutex<Adaptation>,
    hosts: DashMap<String, Arc<Mutex<Gate>>>,
    history: DashMap<String, HostHistory>,
    total_sources: Arc<Semaphore>,
    backfill_retains: Mutex<Budget>,
    backfill_bytes: Mutex<Budget>,
    liars: Mutex<HashSet<String>>,
}

impl Limiter {
    pub fn new(config: LimiterConfig) -> Self {
        let server_concurrency = config.server_concurrency.max(1);
        Self {
            keeper: Arc::new(Mutex::new(Gate::new(
                server_concurrency,
                config.server_per_minute,
            ))),
            adaptation: Mutex::new(Adaptation {
                window_start: Instant::now(),
                pressured: false,
            }),
            hosts: DashMap::new(),
            history: DashMap::new(),
            total_sources: Arc::new(Semaphore::new(config.source_concurrency_total.max(1))),
            backfill_retains: Mutex::new(Budget {
                events: VecDeque::new(),
            }),
            backfill_bytes: Mutex::new(Budget {
                events: VecDeque::new(),
            }),
            liars: Mutex::new(HashSet::new()),
            config,
        }
    }

    pub fn config(&self) -> &LimiterConfig {
        &self.config
    }

    /// A keeper server request slot.
    pub fn keeper(&self) -> Result<Permit, Duration> {
        let now = Instant::now();
        self.adapt(now);
        self.keeper.lock().expect("gate lock").try_acquire(now)?;
        Ok(Permit {
            gate: self.keeper.clone(),
            _total: None,
        })
    }

    /// The keeper server's current concurrency limit.
    pub fn keeper_limit(&self) -> usize {
        self.keeper.lock().expect("gate lock").limit
    }

    /// Grow after each healthy minute, up to the configured maximum.
    fn adapt(&self, now: Instant) {
        let mut adaptation = self.adaptation.lock().expect("adaptation lock");
        if now.duration_since(adaptation.window_start) < MINUTE {
            return;
        }
        if !adaptation.pressured {
            let mut gate = self.keeper.lock().expect("gate lock");
            let max = self
                .config
                .server_concurrency_max
                .max(self.config.server_concurrency)
                .max(1);
            gate.limit = (gate.limit + (gate.limit / 5).max(1)).min(max);
        }
        adaptation.window_start = now;
        adaptation.pressured = false;
    }

    /// A 429, 503, or timeout from the keeper server, or resource pressure:
    /// halve the keeper concurrency, not below 1.
    pub fn keeper_pressure(&self) {
        let mut adaptation = self.adaptation.lock().expect("adaptation lock");
        adaptation.pressured = true;
        adaptation.window_start = Instant::now();
        let mut gate = self.keeper.lock().expect("gate lock");
        gate.limit = (gate.limit / 2).max(1);
    }

    /// Whether the adaptive keeper limit is below its configured floor, in
    /// which case backfill is deferred first.
    pub fn keeper_shrunk(&self) -> bool {
        self.keeper_limit() < self.config.server_concurrency.max(1)
    }

    fn host_gate(&self, host: &str) -> Arc<Mutex<Gate>> {
        self.hosts
            .entry(host.to_ascii_lowercase())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Gate::new(
                    self.config.source_host_concurrency,
                    self.config.source_host_per_minute,
                )))
            })
            .clone()
    }

    /// A source fetch slot: one of the global total and one of the host's.
    /// Mirrors hold one too, since the keeper server fetches on our behalf.
    pub fn source(&self, host: &str) -> Result<Permit, Duration> {
        let total = self
            .total_sources
            .clone()
            .try_acquire_owned()
            .map_err(|_| BUSY_DEFER)?;
        let gate = self.host_gate(host);
        gate.lock()
            .expect("gate lock")
            .try_acquire(Instant::now())?;
        Ok(Permit {
            gate,
            _total: Some(total),
        })
    }

    /// A 429 from a source host parks it for the window remainder.
    pub fn source_rate_limited(&self, host: &str) {
        let gate = self.host_gate(host);
        let now = Instant::now();
        let mut gate = gate.lock().expect("gate lock");
        let until = gate
            .window
            .front()
            .map_or(now + MINUTE, |started| *started + MINUTE)
            .max(now + Duration::from_secs(1));
        gate.parked_until = Some(until);
    }

    /// A source cut off for dripping. Two within an hour park the host for
    /// the rest of the hour. Returns whether the host is now parked.
    pub fn source_cut_off(&self, host: &str) -> bool {
        let now = Instant::now();
        let mut history = self.history.entry(host.to_ascii_lowercase()).or_default();
        history.cutoffs.push_back(now);
        while history
            .cutoffs
            .front()
            .is_some_and(|at| now.duration_since(*at) >= HOUR)
        {
            history.cutoffs.pop_front();
        }
        if history.cutoffs.len() >= 2 {
            let first = *history.cutoffs.front().expect("two cut-offs");
            drop(history);
            let gate = self.host_gate(host);
            gate.lock().expect("gate lock").parked_until = Some(first + HOUR);
            return true;
        }
        false
    }

    /// Whether a source host is currently parked.
    pub fn host_parked(&self, host: &str) -> bool {
        let gate = self.host_gate(host);
        let gate = gate.lock().expect("gate lock");
        gate.parked_until
            .is_some_and(|until| until > Instant::now())
    }

    /// A host that claimed a size within the cap and served more. Every
    /// later source on it uses the re-upload path. Until restart.
    pub fn mark_liar(&self, host: &str) -> bool {
        self.liars
            .lock()
            .expect("liars lock")
            .insert(host.to_ascii_lowercase())
    }

    pub fn is_liar(&self, host: &str) -> bool {
        self.liars
            .lock()
            .expect("liars lock")
            .contains(&host.to_ascii_lowercase())
    }

    pub fn liar_count(&self) -> usize {
        self.liars.lock().expect("liars lock").len()
    }

    /// How many backfill retains may start now, within the per-minute budget
    /// and never while the keeper concurrency has shrunk.
    pub fn backfill_retain_allowance(&self, wanted: usize) -> usize {
        if self.keeper_shrunk() {
            return 0;
        }
        let per_minute = self.config.backfill_retains_per_minute;
        if per_minute == 0 {
            return wanted;
        }
        let mut budget = self.backfill_retains.lock().expect("budget lock");
        let spent = budget.spent(Instant::now(), MINUTE) as usize;
        wanted.min((per_minute as usize).saturating_sub(spent))
    }

    /// Spend `count` backfill retains.
    pub fn spend_backfill_retains(&self, count: usize) {
        if count > 0 && self.config.backfill_retains_per_minute > 0 {
            self.backfill_retains
                .lock()
                .expect("budget lock")
                .events
                .push_back((Instant::now(), count as u64));
        }
    }

    /// Spend `bytes` of the hourly backfill transfer budget, or say how long
    /// until it resets.
    pub fn spend_backfill_bytes(&self, bytes: u64) -> Result<(), Duration> {
        let per_hour = self.config.backfill_bytes_per_hour;
        if per_hour == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut budget = self.backfill_bytes.lock().expect("budget lock");
        let spent = budget.spent(now, HOUR);
        if spent > 0 && spent.saturating_add(bytes) > per_hour {
            return Err(budget.reset_in(now, HOUR).max(Duration::from_secs(1)));
        }
        budget.events.push_back((now, bytes));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> LimiterConfig {
        LimiterConfig {
            server_concurrency: 2,
            server_concurrency_max: 4,
            server_per_minute: 3,
            source_host_concurrency: 1,
            source_host_per_minute: 2,
            source_concurrency_total: 2,
            backfill_retains_per_minute: 2,
            backfill_bytes_per_hour: 100,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keeper_concurrency_and_window() {
        let limiter = Limiter::new(config());
        let first = limiter.keeper().unwrap();
        let _second = limiter.keeper().unwrap();
        assert_eq!(limiter.keeper().unwrap_err(), BUSY_DEFER);
        drop(first);
        let _third = limiter.keeper().unwrap();
        drop(_third);
        // Window of three per minute is spent.
        let defer = limiter.keeper().unwrap_err();
        assert_eq!(defer, MINUTE);
        tokio::time::advance(MINUTE).await;
        limiter.keeper().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn keeper_adapts_up_and_halves_on_pressure() {
        let limiter = Limiter::new(LimiterConfig {
            server_per_minute: 0,
            ..config()
        });
        assert_eq!(limiter.keeper_limit(), 2);
        tokio::time::advance(MINUTE).await;
        drop(limiter.keeper().unwrap());
        assert_eq!(limiter.keeper_limit(), 3);
        tokio::time::advance(MINUTE).await;
        drop(limiter.keeper().unwrap());
        tokio::time::advance(MINUTE).await;
        drop(limiter.keeper().unwrap());
        assert_eq!(limiter.keeper_limit(), 4);
        limiter.keeper_pressure();
        assert_eq!(limiter.keeper_limit(), 2);
        limiter.keeper_pressure();
        limiter.keeper_pressure();
        assert_eq!(limiter.keeper_limit(), 1);
        assert!(limiter.keeper_shrunk());
        assert_eq!(limiter.backfill_retain_allowance(5), 0);
        // A pressured minute does not grow.
        tokio::time::advance(Duration::from_secs(30)).await;
        drop(limiter.keeper().unwrap());
        assert_eq!(limiter.keeper_limit(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn limiter_defers_saturated_host_without_blocking_others() {
        let limiter = Limiter::new(config());
        let busy = limiter.source("slow.example").unwrap();
        assert_eq!(limiter.source("SLOW.example").unwrap_err(), BUSY_DEFER);
        let _other = limiter.source("fast.example").unwrap();
        // Total of two reached.
        assert!(limiter.source("third.example").is_err());
        drop(busy);
        limiter.source("third.example").unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn total_source_concurrency_bounds_many_hosts() {
        let limiter = Limiter::new(LimiterConfig {
            source_concurrency_total: 8,
            ..config()
        });
        let permits: Vec<_> = (0..8)
            .map(|index| limiter.source(&format!("h{index}.example")).unwrap())
            .collect();
        assert_eq!(limiter.source("h8.example").unwrap_err(), BUSY_DEFER);
        drop(permits);
        limiter.source("h8.example").unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limited_and_dripping_hosts_are_parked() {
        let limiter = Limiter::new(config());
        limiter.source_rate_limited("a.example");
        assert!(limiter.host_parked("a.example"));
        tokio::time::advance(MINUTE).await;
        assert!(!limiter.host_parked("a.example"));

        assert!(!limiter.source_cut_off("b.example"));
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(limiter.source_cut_off("b.example"));
        let defer = limiter.source("b.example").unwrap_err();
        assert_eq!(defer, Duration::from_secs(3000));
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_budgets() {
        let limiter = Limiter::new(config());
        assert_eq!(limiter.backfill_retain_allowance(5), 2);
        limiter.spend_backfill_retains(2);
        assert_eq!(limiter.backfill_retain_allowance(5), 0);
        tokio::time::advance(MINUTE).await;
        assert_eq!(limiter.backfill_retain_allowance(5), 2);

        limiter.spend_backfill_bytes(60).unwrap();
        limiter.spend_backfill_bytes(40).unwrap();
        assert_eq!(limiter.spend_backfill_bytes(1).unwrap_err(), HOUR);
        tokio::time::advance(HOUR).await;
        limiter.spend_backfill_bytes(1).unwrap();
        // A single blob larger than the budget still goes when nothing else did.
        tokio::time::advance(HOUR).await;
        limiter.spend_backfill_bytes(500).unwrap();
    }

    #[test]
    fn liars_are_remembered() {
        let limiter = Limiter::new(config());
        assert!(limiter.mark_liar("Liar.example"));
        assert!(limiter.is_liar("liar.example"));
        assert_eq!(limiter.liar_count(), 1);
    }
}
