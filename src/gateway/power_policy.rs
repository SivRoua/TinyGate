//! Pure supercapacitor mains-loss state machine (host-testable).
//!
//! Safety invariant: if `GPIO14` (`POWER_FAIL`) is already HIGH at boot (e.g. a
//! bare devkit without the Board3 carrier pull-down/sense circuit), the monitor
//! stays [`PowerPhase::Unarmed`] and NEVER triggers a false shutdown until
//! external power LOW is observed at least once.

pub const CONFIRM_SAMPLES: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerPhase {
    Unarmed,
    Armed,
    Confirming(u8),
    ShuttingDown,
    SafeOff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    None,
    ArmedNow,
    BeginShutdown,
}

#[derive(Clone, Copy, Debug)]
pub struct PowerMonitor {
    phase: PowerPhase,
}

impl PowerMonitor {
    pub fn new(initial_mains_lost: bool) -> Self {
        Self {
            phase: if initial_mains_lost {
                PowerPhase::Unarmed
            } else {
                PowerPhase::Armed
            },
        }
    }

    pub fn phase(&self) -> PowerPhase {
        self.phase
    }

    /// Feed one debounced sample from `tg_power_mains_lost()`.
    pub fn sample(&mut self, mains_lost: bool) -> PowerAction {
        match self.phase {
            PowerPhase::Unarmed => {
                if !mains_lost {
                    self.phase = PowerPhase::Armed;
                    return PowerAction::ArmedNow;
                }
                PowerAction::None
            }
            PowerPhase::Armed => {
                if mains_lost {
                    self.phase = PowerPhase::Confirming(1);
                }
                PowerAction::None
            }
            PowerPhase::Confirming(count) => {
                if !mains_lost {
                    self.phase = PowerPhase::Armed;
                    return PowerAction::None;
                }
                let next = count.saturating_add(1);
                if next >= CONFIRM_SAMPLES {
                    self.phase = PowerPhase::ShuttingDown;
                    PowerAction::BeginShutdown
                } else {
                    self.phase = PowerPhase::Confirming(next);
                    PowerAction::None
                }
            }
            PowerPhase::ShuttingDown | PowerPhase::SafeOff => PowerAction::None,
        }
    }

    pub fn mark_safe_off(&mut self) {
        self.phase = PowerPhase::SafeOff;
    }

    pub fn mark_recovered(&mut self) {
        self.phase = PowerPhase::Armed;
    }
}
