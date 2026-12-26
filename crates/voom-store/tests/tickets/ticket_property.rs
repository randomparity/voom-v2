#![expect(
    clippy::unwrap_used,
    reason = "an unexpected repository error must fail and shrink the generated trace"
)]

//! Choose operations from model state so shrinking a trace cannot strand an operation
//! referring to a removed ticket or lease. Only the generated identifiers come from `SQLite`.

use proptest::collection::vec;
use proptest::prelude::*;
use time::{Duration, OffsetDateTime};
use voom_core::clock_test_support::ManualClock;
use voom_core::rng_test_support::FrozenRng;
use voom_core::{Clock, ErrorCode, FailureClass, LeaseId, TicketId, TicketOperation, WorkerId};
use voom_store::repo::execution::leases::{LeaseFilter, LeaseState, NewLease, SqliteLeaseRepo};
use voom_store::repo::execution::tickets::{SqliteTicketRepo, TicketFilter, TicketState};
use voom_store::repo::execution::workers::SqliteWorkerRepo;
use voom_store::test_support::{
    T0, TicketBuilder, WorkerBuilder, fresh_initialized_pool_at, record_worker_eligibility,
};
use voom_test_support::TempDatabase;

#[derive(Debug, Clone, Copy)]
enum Action {
    Heartbeat,
    Crash,
    Terminal,
    Succeed,
    Force(bool),
    Sweep(i64),
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        Just(Action::Heartbeat),
        Just(Action::Crash),
        Just(Action::Terminal),
        Just(Action::Succeed),
        any::<bool>().prop_map(Action::Force),
        (-1..=1i64).prop_map(Action::Sweep),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn ticket_property(
        ttl in 2..=15i64,
        budget in 1..=4u32,
        choices in vec((1..=4usize, action(), 2..=15i64, 1..=4u32, any::<bool>()), 12..32),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let db = TempDatabase::new().unwrap();
            let pool = fresh_initialized_pool_at(db.path()).await.unwrap();
            let mut trace = Trace {
                tickets: SqliteTicketRepo::new(pool.clone().into()),
                leases: SqliteLeaseRepo::new(pool.clone().into()),
                workers: SqliteWorkerRepo::new(pool.clone().into()),
                clock: ManualClock::new(T0),
                model: Vec::new(),
            };
            trace.boundaries(Duration::seconds(ttl), budget).await;
            for (slot, op, seconds, max_attempts, linked) in choices {
                trace.step(slot, op, Duration::seconds(seconds), max_attempts, linked).await;
            }
            pool.close().await;
        });
    }
}

#[derive(Default)]
struct Epoch {
    previous: Option<u64>,
    changed: bool,
}

impl Epoch {
    fn check(&mut self, actual: u64) {
        if let Some(previous) = self.previous {
            if self.changed {
                assert!(actual > previous, "epoch did not advance from {previous}");
            } else {
                assert_eq!(actual, previous, "unexpected row mutation");
            }
        }
        self.previous = Some(actual);
        self.changed = false;
    }
}

struct ExpectedLease {
    id: LeaseId,
    state: LeaseState,
    deadline: OffsetDateTime,
    epoch: Epoch,
}

struct ExpectedTicket {
    id: TicketId,
    worker: WorkerId,
    state: TicketState,
    eligible: OffsetDateTime,
    budget: u32,
    parent: Option<usize>,
    epoch: Epoch,
    history: Vec<ExpectedLease>,
}

impl ExpectedTicket {
    fn attempt(&self) -> u32 {
        u32::try_from(self.history.len()).unwrap()
    }

    fn transition(&mut self, state: TicketState) {
        self.state = state;
        self.epoch.changed = true;
    }

    fn finish(&mut self, state: LeaseState, retry_at: Option<OffsetDateTime>) {
        let lease = self.history.last_mut().unwrap();
        lease.state = state;
        lease.epoch.changed = true;
        if let Some(at) = retry_at.filter(|_| self.attempt() < self.budget) {
            self.eligible = at;
            self.transition(TicketState::Ready);
        } else {
            self.transition(TicketState::Failed);
        }
    }
}

struct Trace {
    tickets: SqliteTicketRepo,
    leases: SqliteLeaseRepo,
    workers: SqliteWorkerRepo,
    clock: ManualClock,
    model: Vec<ExpectedTicket>,
}

impl Trace {
    // Guarantee the two equality boundaries and an unlock even when a random trace
    // terminates early. Generated choices then explore additional interleavings.
    async fn boundaries(&mut self, ttl: Duration, budget: u32) {
        self.create(2, None).await;
        self.create(budget, Some(0)).await;
        self.promote(1).await;
        self.promote(0).await;
        self.acquire(0, ttl).await;
        self.acquire(0, ttl).await;
        self.act(0, Action::Crash, ttl).await;
        self.clock.advance(Duration::seconds(9));
        self.acquire(0, ttl).await;
        self.clock.advance(Duration::SECOND);
        self.acquire(0, ttl).await;
        self.act(0, Action::Succeed, ttl).await;
        self.promote(0).await;
        self.acquire(0, ttl).await;
        self.promote(1).await;
        self.acquire(1, ttl).await;
        self.act(1, Action::Heartbeat, ttl + Duration::SECOND).await;
        self.act(1, Action::Sweep(0), ttl).await;
        self.act(1, Action::Sweep(1), ttl).await;
    }

    async fn step(&mut self, i: usize, op: Action, ttl: Duration, budget: u32, linked: bool) {
        let Some(ticket) = self.model.get(i) else {
            let parent = (linked && self.model.len() > 2).then_some(self.model.len() - 1);
            self.create(budget, parent).await;
            return;
        };
        match ticket.state {
            TicketState::Pending | TicketState::Succeeded | TicketState::Failed => {
                self.promote(i).await;
            }
            TicketState::Ready => {
                self.clock.set(self.clock.now().max(ticket.eligible));
                self.acquire(i, ttl).await;
            }
            TicketState::Leased => self.act(i, op, ttl).await,
        }
    }

    async fn create(&mut self, budget: u32, parent: Option<usize>) {
        // Distinct workers keep worker capacity independent of ticket exclusivity.
        let worker = WorkerBuilder::new()
            .with_name(format!("worker-{}", self.model.len()))
            .build(&self.workers)
            .await
            .unwrap();
        let kind = TicketOperation::new("noop").unwrap();
        record_worker_eligibility(&self.workers, worker.id, std::slice::from_ref(&kind))
            .await
            .unwrap();
        let ticket = TicketBuilder::new()
            .with_kind(kind.as_str())
            .with_max_attempts(budget)
            .with_created_at(self.clock.now())
            .build(&self.tickets)
            .await
            .unwrap();
        self.model.push(ExpectedTicket {
            id: ticket.id,
            worker: worker.id,
            state: TicketState::Pending,
            eligible: self.clock.now(),
            budget,
            parent,
            epoch: Epoch::default(),
            history: Vec::new(),
        });
        self.check().await;
        if let Some(index) = parent {
            self.tickets
                .add_dependency(ticket.id, self.model[index].id)
                .await
                .unwrap();
            self.check().await;
        }
    }

    async fn promote(&mut self, i: usize) {
        let unlocked = self.model[i]
            .parent
            .is_none_or(|p| self.model[p].state == TicketState::Succeeded);
        let t = &mut self.model[i];
        let promoted = self
            .tickets
            .mark_ready_if_unblocked(t.id, self.clock.now())
            .await
            .unwrap();
        let ready = unlocked && t.state == TicketState::Pending;
        assert_eq!(promoted.len(), usize::from(ready));
        if ready {
            t.transition(TicketState::Ready);
        }
        self.check().await;
    }

    async fn acquire(&mut self, i: usize, ttl: Duration) {
        let t = &mut self.model[i];
        let now = self.clock.now();
        let result = self
            .leases
            .acquire(NewLease {
                ticket_id: t.id,
                worker_id: t.worker,
                now,
                ttl,
            })
            .await;
        if t.state != TicketState::Ready || now < t.eligible {
            assert_eq!(result.unwrap_err().error_code(), ErrorCode::Conflict);
            self.check().await;
            return;
        }
        t.history.push(ExpectedLease {
            id: result.unwrap().id,
            state: LeaseState::Held,
            deadline: now + ttl,
            epoch: Epoch::default(),
        });
        t.transition(TicketState::Leased);
        self.check().await;
    }

    async fn act(&mut self, i: usize, op: Action, ttl: Duration) {
        let now = self.clock.now();
        let ticket = &mut self.model[i];
        let attempt = ticket.attempt();
        let lease = ticket.history.last_mut().unwrap();
        let id = lease.id;
        if lease.deadline <= now {
            self.sweep(now + Duration::SECOND).await;
            self.check().await;
            return;
        }
        match op {
            Action::Sweep(offset) => {
                let target = lease.deadline + Duration::seconds(offset);
                self.sweep(target).await;
            }
            Action::Heartbeat => {
                self.leases.heartbeat(id, ttl, now).await.unwrap();
                lease.deadline = lease.deadline.max(now + ttl);
                lease.epoch.changed = true;
            }
            Action::Crash | Action::Terminal => {
                let (class, retry) = if let Action::Crash = op {
                    // At the jitter ceiling the first three windows are 10, 20 and 40s.
                    (
                        FailureClass::WorkerCrash,
                        Some(now + Duration::seconds(5 << attempt)),
                    )
                } else {
                    (FailureClass::MalformedMedia, None)
                };
                self.leases
                    .fail(id, class, now, &mut FrozenRng::new(u32::MAX))
                    .await
                    .unwrap();
                ticket.finish(LeaseState::Released, retry);
            }
            Action::Force(requeue) => {
                let result = self.leases.force_release(id, requeue, now).await;
                if requeue && attempt == ticket.budget {
                    assert_eq!(result.unwrap_err().error_code(), ErrorCode::Conflict);
                } else {
                    result.unwrap();
                    ticket.finish(LeaseState::ForceReleased, requeue.then_some(now));
                }
            }
            Action::Succeed => {
                self.leases
                    .release(id, serde_json::json!({}), now)
                    .await
                    .unwrap();
                lease.state = LeaseState::Released;
                lease.epoch.changed = true;
                ticket.transition(TicketState::Succeeded);
            }
        }
        self.check().await;
    }

    async fn sweep(&mut self, now: OffsetDateTime) {
        self.clock.set(now);
        self.leases.expire_due(self.clock.now()).await.unwrap();
        for t in &mut self.model {
            if t.state == TicketState::Leased && t.history.last().unwrap().deadline < now {
                t.finish(LeaseState::Expired, Some(now));
            }
        }
    }

    async fn check(&mut self) {
        let tickets = self
            .tickets
            .list(TicketFilter::default(), None, u32::MAX)
            .await
            .unwrap();
        let leases = self
            .leases
            .list(LeaseFilter::default(), None, u32::MAX)
            .await
            .unwrap();
        assert_eq!(tickets.len(), self.model.len());
        let mut expected_count = 0;
        for expected in &mut self.model {
            let ticket = tickets.iter().find(|t| t.id == expected.id).unwrap();
            assert_eq!(ticket.state, expected.state, "ticket {}", ticket.id);
            assert_eq!(ticket.attempt, expected.attempt());
            assert_eq!(ticket.max_attempts, expected.budget);
            assert!(ticket.attempt <= ticket.max_attempts);
            assert_eq!(ticket.next_eligible_at, expected.eligible);
            expected.epoch.check(ticket.epoch);
            let held = leases
                .iter()
                .filter(|l| l.ticket_id == ticket.id && l.state == LeaseState::Held)
                .count();
            assert_eq!(held, usize::from(expected.state == TicketState::Leased));
            expected_count += expected.history.len();
            for prior in &mut expected.history {
                let lease = leases.iter().find(|l| l.id == prior.id).unwrap();
                assert_eq!(lease.ticket_id, ticket.id);
                assert_eq!(lease.state, prior.state);
                assert_eq!(lease.expires_at, prior.deadline);
                prior.epoch.check(lease.epoch);
            }
        }
        assert_eq!(leases.len(), expected_count);
    }
}
