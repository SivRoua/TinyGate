//! Pure policy for the BLE controller brightness command and shared GATT write lane.
use crate::gateway::command::{Action, Failure, Outcome, Store, Work};
use crate::gateway::model::DeviceId;
use embassy_time::{Duration, Instant};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const FINISH_RETRY_LIMIT: u8 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleAction {
    WriteBrightness { value: u8 },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LinkState {
    pub connected_device: Option<DeviceId>,
    pub ready: bool,
    pub current_brightness: Option<u8>,
    pub phone_write_busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    WaitingLink,
    WaitingLane,
    Writing,
    Confirming { deadline: Instant },
}

struct Active {
    work: Work,
    target: u8,
    phase: Phase,
    deadline: Instant,
    recovery_deadline: Instant,
}
struct PendingFinish {
    id: String,
    outcome: Outcome,
    retries: u8,
    retry_at: Instant,
    exhausted: bool,
}

pub struct BleCommandRunner {
    active: Option<Active>,
    pending_finish: Option<PendingFinish>,
}

impl BleCommandRunner {
    pub fn new() -> Self {
        Self {
            active: None,
            pending_finish: None,
        }
    }
    pub fn is_owning_write_lane(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| matches!(a.phase, Phase::Writing | Phase::Confirming { .. }))
    }

    pub fn poll<S: Store>(
        &mut self,
        now: Instant,
        store: &mut S,
        link: LinkState,
    ) -> Option<BleAction> {
        if self.flush(store) {
            return None;
        }
        if self.active.is_none() {
            let work = store.next(true).or_else(|| store.next(false))?;
            let deadline = match work.deadline() {
                Ok(d) => d,
                Err(outcome) => {
                    self.finish(store, work.command.command_id, outcome);
                    return None;
                }
            };
            let target = match work.command.action {
                Action::SetBrightness(v)
                    if work.command.device.protocol() == crate::gateway::command::Protocol::Ble
                        && work.command.endpoint == 1
                        && v <= 100 =>
                {
                    v
                }
                _ => {
                    self.finish(
                        store,
                        work.command.command_id,
                        Outcome::Failed(Failure::UnsupportedAction),
                    );
                    return None;
                }
            };
            if !work.recovery && (link.connected_device != Some(work.command.device) || !link.ready)
            {
                self.finish(
                    store,
                    work.command.command_id,
                    Outcome::Failed(Failure::DeviceOffline),
                );
                return None;
            }
            let recovery_deadline = now + RECOVERY_TIMEOUT;
            let phase = if work.recovery {
                Phase::WaitingLink
            } else {
                Phase::WaitingLane
            };
            self.active = Some(Active {
                work,
                target,
                phase,
                deadline,
                recovery_deadline,
            });
        }
        let expired = self
            .active
            .as_ref()
            .is_some_and(|a| now >= phase_deadline(a));
        if expired {
            let a = self.active.take()?;
            let outcome = timeout_outcome(
                &a.work,
                matches!(a.phase, Phase::Writing | Phase::Confirming { .. }),
            );
            self.finish(store, a.work.command.command_id, outcome);
            return None;
        }
        let active = self.active.as_mut()?;
        if active.work.recovery && active.phase == Phase::WaitingLink {
            if now >= active.recovery_deadline.min(active.deadline) {
                let a = self.active.take()?;
                self.finish(
                    store,
                    a.work.command.command_id,
                    Outcome::Failed(Failure::ExecutionUncertain),
                );
                return None;
            }
            if link.connected_device != Some(active.work.command.device)
                || !link.ready
                || link.current_brightness.is_none()
            {
                return None;
            }
            if link.current_brightness == Some(active.target) {
                let a = self.active.take()?;
                self.finish(store, a.work.command.command_id, Outcome::Succeeded);
                return None;
            }
            active.phase = Phase::WaitingLane;
        }
        if active.phase == Phase::WaitingLane {
            if link.connected_device != Some(active.work.command.device) || !link.ready {
                let a = self.active.take()?;
                self.finish(
                    store,
                    a.work.command.command_id,
                    Outcome::Failed(Failure::DeviceOffline),
                );
                return None;
            }
            if link.phone_write_busy {
                return None;
            }
            if store
                .record(&active.work.command.command_id, Outcome::Accepted)
                .is_err()
            {
                return None;
            }
            active.phase = Phase::Writing;
            return Some(BleAction::WriteBrightness {
                value: active.target,
            });
        }
        None
    }

    pub fn on_write_submit_failed<S: Store>(&mut self, store: &mut S, link: LinkState) {
        if let Some(a) = self.active.take() {
            let offline = link.connected_device != Some(a.work.command.device) || !link.ready;
            self.finish(
                store,
                a.work.command.command_id,
                Outcome::Failed(if offline {
                    Failure::DeviceOffline
                } else {
                    Failure::DeviceTimeout
                }),
            );
        }
    }
    pub fn on_write_ack<S: Store>(&mut self, now: Instant, status: i32, store: &mut S) {
        if let Some(a) = self.active.as_mut() {
            if a.phase != Phase::Writing {
                return;
            }
            if status != 0 {
                let id = a.work.command.command_id.clone();
                self.active = None;
                self.finish(store, id, Outcome::Failed(Failure::ExecutionUncertain));
            } else {
                a.phase = Phase::Confirming {
                    deadline: a.deadline.min(now + CONFIRM_TIMEOUT),
                };
            }
        }
    }
    pub fn on_indicated<S: Store>(&mut self, value: u8, store: &mut S) {
        if self.active.as_ref().is_some_and(|a| {
            matches!(a.phase, Phase::Writing | Phase::Confirming { .. }) && a.target == value
        }) && let Some(a) = self.active.take()
        {
            self.finish(store, a.work.command.command_id, Outcome::Succeeded);
        }
    }
    pub fn on_disconnected<S: Store>(&mut self, store: &mut S) {
        if let Some(a) = self.active.as_ref() {
            if matches!(a.phase, Phase::Writing | Phase::Confirming { .. }) {
                let id = a.work.command.command_id.clone();
                self.active = None;
                self.finish(store, id, Outcome::Failed(Failure::ExecutionUncertain));
            } else if a.phase == Phase::WaitingLane {
                let id = a.work.command.command_id.clone();
                self.active = None;
                self.finish(store, id, Outcome::Failed(Failure::DeviceOffline));
            }
        }
    }
    pub fn on_tick<S: Store>(&mut self, now: Instant, store: &mut S, _link: LinkState) {
        if self.flush(store) {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|a| now >= phase_deadline(a))
            && let Some(a) = self.active.take()
        {
            let after_write = matches!(a.phase, Phase::Writing | Phase::Confirming { .. });
            let outcome = timeout_outcome(&a.work, after_write);
            self.finish(store, a.work.command.command_id, outcome);
        }
    }

    fn finish<S: Store>(&mut self, store: &mut S, id: String, outcome: Outcome) {
        if store.record(&id, outcome).is_err() {
            self.pending_finish = Some(PendingFinish {
                id,
                outcome,
                retries: 0,
                retry_at: Instant::now() + Duration::from_secs(1),
                exhausted: false,
            });
        }
    }
    fn flush<S: Store>(&mut self, store: &mut S) -> bool {
        let Some(pending) = self.pending_finish.as_mut() else {
            return false;
        };
        if pending.exhausted || Instant::now() < pending.retry_at {
            return true;
        }
        if store.record(&pending.id, pending.outcome).is_ok() {
            self.pending_finish = None;
            return true;
        }
        pending.retries = pending.retries.saturating_add(1).min(FINISH_RETRY_LIMIT);
        pending.exhausted = pending.retries >= FINISH_RETRY_LIMIT;
        pending.retry_at = Instant::now() + Duration::from_secs(1);
        true
    }
}
impl Default for BleCommandRunner {
    fn default() -> Self {
        Self::new()
    }
}

fn timeout_outcome(work: &Work, after_write: bool) -> Outcome {
    if work.command.expires_at_ms.is_some() {
        Outcome::Expired
    } else if work.recovery || after_write {
        Outcome::Failed(Failure::ExecutionUncertain)
    } else {
        Outcome::Failed(Failure::DeviceTimeout)
    }
}

fn phase_deadline(active: &Active) -> Instant {
    match active.phase {
        Phase::Confirming { deadline } => active.deadline.min(deadline),
        Phase::WaitingLink => active.deadline.min(active.recovery_deadline),
        _ => active.deadline,
    }
}
