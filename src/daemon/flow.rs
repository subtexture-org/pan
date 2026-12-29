//! How many requests a stage keeps open at its address, found by watching
//! the answers come back.
//!
//! Pan knows one address per stage and nothing about what is behind it: not
//! how many servers, not which are free. So it measures. It keeps `limit`
//! requests open and counts answers per second. Every so often it opens one
//! more: if answers come back faster, something behind the address had room
//! and the extra request stays; if they do not, the extra request was only
//! waiting in a line, and it is taken back. It also tries one fewer, and
//! keeps that when nothing is lost, so the count falls when servers leave.
//! A server that answers "busy" (429, 503) takes one request off at once.
//!
//! Nothing is asked of the server beyond its ordinary answers. The one
//! number a stage may set is `min_open`: the count starts there and never
//! goes below it. It is for an address whose servers answer at very
//! different speeds, where one slow answer can hide what a fast server
//! behind the same address could take.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a slot rests after the server said "busy" without saying for
/// how long, before it sends again.
pub const BUSY_REST: Duration = Duration::from_secs(5);
/// The longest rest a server's `Retry-After` is allowed to ask for.
pub const LONGEST_REST: Duration = Duration::from_secs(300);

/// The longest a try at more may run without being measured. A try is
/// measured only while every allowed request is open; a stage that cannot
/// fill them all would otherwise stay at the higher limit for good.
const TRIAL_LONGEST: Duration = Duration::from_secs(1200);

/// Windows measured at a settled limit before the next try at one more.
const HOLD_WINDOWS: u32 = 2;

/// Trying one fewer leaves a server idle while it is measured, so it is
/// done only when the rate has fallen to this share of what the settled
/// limit first gave, or after this many tries at one more have failed.
const FALLEN: f64 = 0.75;

/// The share of the ideal change a try has to show. On a free server of
/// its own, each added request adds 1/settled to the rate. A try at more has
/// to show half of that: requests beyond what the address can serve may be
/// queued on its slowest server, so keeping one by luck costs throughput.
/// A try at fewer is kept when it loses less than a quarter of it.
const UP_SHARE: f64 = 0.5;
const DOWN_SHARE: f64 = 0.25;
const DOWN_EVERY: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Staying at `settled` for this many more windows.
    Hold(u32),
    /// Trying `settled + 1`.
    Up,
    /// Trying `settled - 1`.
    Down,
}

/// The measuring and deciding, with the clock passed in so it can be tested.
#[derive(Debug)]
pub struct Flow {
    adaptive: bool,
    /// The fewest requests kept open: where the count starts, and the
    /// lowest it goes (`min_open`, at least 1).
    floor: usize,
    /// The limit last shown to be worth having, and its answers per second.
    settled: usize,
    settled_rate: f64,
    /// The rate `settled` gave when it was last chosen or last confirmed.
    first_rate: f64,
    /// Tries at one more that failed since the last try at one fewer.
    ups_failed: u32,
    /// How many more than `settled` the current try adds.
    step: usize,
    /// Climbing: each try that pays doubles the count, and windows are
    /// short, because a doubling that pays is far outside the noise. True
    /// from the start and after any try that paid; false once one fails.
    climbing: bool,
    /// Single steps that paid in a row since the last one that did not.
    paid_in_a_row: u32,
    /// The count grew since the last try at fewer. A doubling can land
    /// above what the address can serve, so a climb ends with a try at one
    /// fewer.
    grew: bool,
    phase: Phase,
    /// Requests allowed open now: `settled`, or one either side during a try.
    limit: usize,
    open: usize,
    /// Answers still to ignore after a change of limit: they were sent under
    /// the old one.
    skip: usize,
    counted: usize,
    /// Time in this window with every allowed request open. Only that time
    /// is measured, so a stage running out of work does not read as a slow
    /// server.
    full_time: Duration,
    full_since: Option<Instant>,
    /// When the limit was last set.
    limit_since: Option<Instant>,
}

impl Flow {
    pub fn new(adaptive: bool) -> Self {
        Self::with_floor(adaptive, 1)
    }

    pub fn with_floor(adaptive: bool, floor: usize) -> Self {
        let floor = floor.max(1);
        Flow {
            adaptive,
            floor,
            settled: floor,
            settled_rate: 0.0,
            first_rate: 0.0,
            ups_failed: 0,
            step: 1,
            climbing: true,
            grew: false,
            paid_in_a_row: 0,
            phase: Phase::Hold(1),
            limit: floor,
            open: 0,
            skip: 0,
            counted: 0,
            full_time: Duration::ZERO,
            full_since: None,
            limit_since: None,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Answers measured before deciding. Answer times differ a great deal
    /// from one image to the next, so a short window lets a lucky stretch
    /// pass for a free server.
    fn window(&self) -> usize {
        if self.climbing {
            (self.limit * 2).max(2)
        } else {
            (self.limit * 6).max(6)
        }
    }

    /// Close the running stretch of full time, and open a new one if every
    /// allowed request is still open.
    fn mark(&mut self, now: Instant) {
        if let Some(since) = self.full_since.take() {
            self.full_time += now.saturating_duration_since(since);
        }
        if self.open >= self.limit {
            self.full_since = Some(now);
        }
    }

    fn set_limit(&mut self, limit: usize, now: Instant) {
        self.limit = limit.max(self.floor);
        self.skip = self.limit;
        self.counted = 0;
        self.full_time = Duration::ZERO;
        self.full_since = None;
        self.limit_since = Some(now);
        self.mark(now);
    }

    pub fn try_open(&mut self, now: Instant) -> bool {
        if self.open >= self.limit {
            return false;
        }
        self.open += 1;
        self.mark(now);
        true
    }

    /// A request came back with an answer or a failure of its own.
    pub fn answered(&mut self, now: Instant) {
        let was_full = self.open >= self.limit;
        self.mark(now);
        self.open = self.open.saturating_sub(1);
        self.mark(now);
        if !self.adaptive {
            return;
        }
        // A try at more that has run this long unmeasured has not paid.
        let overdue = self
            .limit_since
            .is_some_and(|t| now.saturating_duration_since(t) > TRIAL_LONGEST);
        if self.phase == Phase::Up && overdue {
            self.counted = 0;
            self.full_time = Duration::ZERO;
            self.full_since = None;
            self.decide(now);
            return;
        }
        if !was_full {
            return;
        }
        if self.skip > 0 {
            self.skip -= 1;
            if self.skip == 0 {
                self.full_time = Duration::ZERO;
                self.full_since = None;
                self.mark(now);
            }
            return;
        }
        self.counted += 1;
        if self.counted >= self.window() {
            self.decide(now);
        }
    }

    /// A request was dropped before any answer (its stage was held).
    pub fn abandoned(&mut self, now: Instant) {
        self.mark(now);
        self.open = self.open.saturating_sub(1);
        self.mark(now);
    }

    /// The server said it is busy: one fewer, at once, and stay there a while.
    pub fn busy(&mut self, now: Instant) {
        self.mark(now);
        self.open = self.open.saturating_sub(1);
        if !self.adaptive {
            self.mark(now);
            return;
        }
        self.settled = self.limit.saturating_sub(1).max(self.floor);
        self.settled_rate = 0.0;
        self.first_rate = 0.0;
        self.ups_failed = 0;
        self.step = 1;
        self.climbing = false;
        self.phase = Phase::Hold(HOLD_WINDOWS);
        self.set_limit(self.settled, now);
    }

    fn decide(&mut self, now: Instant) {
        self.mark(now);
        let secs = self.full_time.as_secs_f64();
        let rate = if secs > 0.0 { self.counted as f64 / secs } else { 0.0 };
        let s = self.settled as f64;
        match self.phase {
            Phase::Hold(left) => {
                self.settled_rate = rate;
                if self.first_rate == 0.0 {
                    self.first_rate = rate;
                }
                if left > 1 {
                    self.phase = Phase::Hold(left - 1);
                    self.set_limit(self.settled, now);
                } else {
                    self.phase = Phase::Up;
                    self.step = 1;
                    self.set_limit(self.settled + 1, now);
                }
            }
            // Each added request on a free server would add 1/settled to
            // the rate; `UP_SHARE` of that is asked for.
            Phase::Up => {
                let added = self.step as f64;
                if rate > self.settled_rate * (1.0 + UP_SHARE * added / s) {
                    self.settled += self.step;
                    self.settled_rate = rate;
                    self.first_rate = rate;
                    self.ups_failed = 0;
                    self.grew = true;
                    // Double again only during a climb, or once two single
                    // steps in a row have paid. One single step can pass by
                    // luck, and requests beyond what the address can serve
                    // may be queued on its slowest server.
                    if !self.climbing {
                        self.paid_in_a_row += 1;
                    }
                    if self.climbing || self.paid_in_a_row >= 2 {
                        self.climbing = true;
                        self.step = self.settled;
                    } else {
                        self.step = 1;
                    }
                    self.set_limit(self.settled + self.step, now);
                    return;
                }
                self.climbing = false;
                self.paid_in_a_row = 0;
                if self.step > 1 {
                    // The doubling did not pay. The climb's short windows
                    // were rough, so measure the settled count properly
                    // before trying one more.
                    self.step = 1;
                    self.phase = Phase::Hold(1);
                    self.set_limit(self.settled, now);
                    return;
                }
                self.ups_failed += 1;
                let fallen = self.settled_rate < self.first_rate * FALLEN;
                let grew = std::mem::take(&mut self.grew);
                if self.settled > self.floor && (fallen || grew || self.ups_failed >= DOWN_EVERY) {
                    self.ups_failed = 0;
                    self.phase = Phase::Down;
                    self.set_limit(self.settled - 1, now);
                } else {
                    self.phase = Phase::Hold(HOLD_WINDOWS);
                    self.set_limit(self.settled, now);
                }
            }
            // One fewer request costs 1/settled of the rate when every one
            // had a server. Losing less than `DOWN_SHARE` of that means one was
            // only waiting in a line.
            Phase::Down => {
                if rate >= self.settled_rate * (1.0 - DOWN_SHARE / s) {
                    self.settled -= 1;
                    self.settled_rate = rate;
                    self.first_rate = rate;
                    if self.settled > self.floor {
                        self.set_limit(self.settled - 1, now);
                    } else {
                        self.phase = Phase::Hold(HOLD_WINDOWS);
                        self.set_limit(self.settled, now);
                    }
                } else {
                    // Every request was needed: what it gives now is the
                    // rate to compare against from here on.
                    self.first_rate = self.settled_rate;
                    self.phase = Phase::Hold(HOLD_WINDOWS);
                    self.set_limit(self.settled, now);
                }
            }
        }
    }
}

/// One stage's [`Flow`], shared by every request the stage sends.
pub struct Gate {
    stage: String,
    flow: Mutex<Flow>,
    changed: tokio::sync::Notify,
}

impl Gate {
    pub fn new(stage: &str, adaptive: bool, min_open: usize) -> Self {
        Gate {
            stage: stage.to_string(),
            flow: Mutex::new(Flow::with_floor(adaptive, min_open)),
            changed: tokio::sync::Notify::new(),
        }
    }

    pub fn limit(&self) -> usize {
        crate::locked(&self.flow).limit()
    }

    /// Wait until the stage may have one more request open. The request
    /// stays open until the permit is told how it ended, or is dropped.
    pub async fn open(self: &std::sync::Arc<Self>) -> Permit {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if crate::locked(&self.flow).try_open(Instant::now()) {
                return Permit { gate: self.clone(), told: false };
            }
            changed.await;
        }
    }
}

/// One open request.
pub struct Permit {
    gate: std::sync::Arc<Gate>,
    told: bool,
}

impl Permit {
    pub fn answered(mut self) {
        self.told = true;
        let (before, after) = {
            let mut f = crate::locked(&self.gate.flow);
            let before = f.limit();
            f.answered(Instant::now());
            (before, f.limit())
        };
        if before != after {
            tracing::info!(stage = %self.gate.stage, from = before, to = after, "requests kept open changed");
        }
        self.gate.changed.notify_waiters();
    }

    pub fn busy(mut self) {
        self.told = true;
        let (before, after) = {
            let mut f = crate::locked(&self.gate.flow);
            let before = f.limit();
            f.busy(Instant::now());
            (before, f.limit())
        };
        if before != after {
            tracing::info!(stage = %self.gate.stage, from = before, to = after, "server busy; requests kept open changed");
        }
        self.gate.changed.notify_waiters();
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if !self.told {
            crate::locked(&self.gate.flow).abandoned(Instant::now());
            self.gate.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pretend address: some servers, each taking `secs` per answer.
    /// Requests beyond the servers wait in a line, as a real server would
    /// make them.
    struct Sim {
        f: Flow,
        t: Instant,
        /// Finish times of requests being served.
        serving: Vec<Instant>,
        /// Requests open and in line.
        waiting: usize,
    }

    impl Sim {
        fn new(adaptive: bool) -> Self {
            Sim { f: Flow::new(adaptive), t: Instant::now(), serving: Vec::new(), waiting: 0 }
        }

        fn run(&mut self, servers: usize, secs: u64, answers: usize) -> usize {
            let mut most = 0;
            for _ in 0..answers {
                while self.f.try_open(self.t) {
                    self.waiting += 1;
                }
                while self.serving.len() < servers && self.waiting > 0 {
                    self.serving.push(self.t + Duration::from_secs(secs));
                    self.waiting -= 1;
                }
                self.serving.sort();
                self.t = self.serving.remove(0);
                self.f.answered(self.t);
                most = most.max(self.f.limit());
            }
            most
        }
    }

    #[test]
    fn one_server_keeps_one_or_two_open() {
        let mut sim = Sim::new(true);
        let most = sim.run(1, 60, 200);
        assert_eq!(sim.f.settled, 1, "one server is worth one request");
        assert!(most <= 2, "it never tries more than one extra, tried {most}");
    }

    #[test]
    fn three_servers_are_found_and_then_lost() {
        let mut sim = Sim::new(true);
        sim.run(3, 10, 400);
        assert_eq!(sim.f.settled, 3, "three servers are worth three requests");
        sim.run(1, 10, 400);
        assert_eq!(sim.f.settled, 1, "two servers left, and the count followed");
    }

    #[test]
    fn a_steady_address_is_seldom_tried_with_one_fewer() {
        let mut sim = Sim::new(true);
        sim.run(3, 10, 400);
        let (mut below, total) = (0, 2000);
        for _ in 0..total {
            sim.run(3, 10, 1);
            if sim.f.limit() < 3 {
                below += 1;
            }
        }
        assert!(below * 20 < total, "under three for {below} of {total} answers");
    }

    #[test]
    fn seven_servers_are_reached_by_doubling() {
        let mut sim = Sim::new(true);
        let start = sim.t;
        while sim.f.settled < 7 {
            sim.run(7, 40, 1);
        }
        let mins = sim.t.duration_since(start).as_secs() / 60;
        assert!(mins <= 15, "took {mins} minutes to keep seven open");
        sim.run(7, 40, 600);
        assert_eq!(sim.f.settled, 7, "and it ends on seven, not above");
    }

    /// A stage that cannot fill a higher limit never measures it. The try
    /// has to end anyway.
    #[test]
    fn a_try_that_is_never_filled_is_given_up() {
        let mut f = Flow::new(true);
        let mut t = Instant::now();
        f.settled = 12;
        f.settled_rate = 0.2;
        f.step = 12;
        f.phase = Phase::Up;
        f.set_limit(24, t);
        for _ in 0..30 {
            assert!(f.try_open(t));
            t += Duration::from_secs(60);
            f.answered(t);
        }
        assert_eq!(f.limit(), 12);
        assert_eq!(f.settled, 12);
    }

    #[test]
    fn busy_takes_one_off_at_once() {
        let mut sim = Sim::new(true);
        sim.run(3, 10, 400);
        while sim.f.try_open(sim.t) {}
        let before = sim.f.limit();
        sim.f.busy(sim.t);
        assert_eq!(sim.f.limit(), (before - 1).max(1));
    }

    #[test]
    fn a_stage_that_is_not_adaptive_stays_at_one() {
        let mut sim = Sim::new(false);
        assert_eq!(sim.run(4, 10, 200), 1);
    }
    /// `min_open`: the count starts there, and neither one server nor a
    /// busy answer takes it lower. More servers still raise it.
    #[test]
    fn min_open_is_where_the_count_starts_and_its_floor() {
        let mut sim = Sim::new(true);
        sim.f = Flow::with_floor(true, 4);
        assert_eq!(sim.f.limit(), 4);
        sim.run(1, 60, 300);
        assert!(sim.f.limit() >= 4 && sim.f.settled >= 4, "fell to {}", sim.f.limit());
        while sim.f.try_open(sim.t) {}
        sim.f.busy(sim.t);
        assert_eq!(sim.f.limit(), 4, "busy went below the floor");
        sim.run(8, 10, 600);
        assert!(sim.f.settled > 4, "eight servers did not raise it, settled {}", sim.f.settled);
    }

    #[test]
    fn a_stage_that_is_not_adaptive_keeps_min_open() {
        let mut sim = Sim::new(false);
        sim.f = Flow::with_floor(false, 3);
        assert_eq!(sim.run(8, 10, 200), 3);
    }
}
