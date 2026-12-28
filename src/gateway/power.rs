//! Mains-loss monitor, supercapacitor emergency shutdown, Board3 green LED,
//! and ESP32-C6 die temperature/heap health telemetry.
//!
//! Sequence on confirmed mains loss (`docs/architecture.md`):
//! 1. Mark `SHUTTING_DOWN` (halts non-essential MQTT/radio TX and switches OLED to alert).
//! 2. Flush pending SD offline spool writes and unmount `/sdcard` cleanly.
//! 3. Re-check `GPIO14`: if external power returned, stay on; otherwise turn off
//!    the status LED, show `SAFE TO POWER OFF`, allow OLED flush, and release
//!    `GPIO18` (`PWR_HOLD=LOW`).
use crate::drivers::board::led::BoardLed;
use crate::drivers::board::power::Power;
use crate::drivers::board::temperature::ChipTemp;
use crate::drivers::sys;
use crate::gateway::bus::{self, PowerUiState};
use crate::gateway::management;
use crate::gateway::power_policy::{PowerAction, PowerMonitor, PowerPhase};
use crate::gateway::storage;
use embassy_time::{Duration, Ticker, Timer};
use log::{info, warn};
use std::sync::atomic::{AtomicBool, Ordering};

const POLL_PERIOD: Duration = Duration::from_millis(20);
const HEALTH_PERIOD_TICKS: u32 = 250; // 5 s at 20 ms tick
const LED_TICK_DIVIDER: u32 = 5; // 100 ms LED cadence

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Acquire)
}

fn set_power_state(ui: PowerUiState, api_name: &'static str) {
    bus::set_power_ui(ui);
    management::update(|state| state.set_power_state(api_name));
}

fn sample_board_health(temp: &mut Option<ChipTemp>) {
    let soc_temp_c = temp.as_mut().and_then(|sensor| match sensor.read() {
        Ok(c) if c.is_finite() => Some(c),
        Ok(_) => None,
        Err(err) => {
            warn!("Chip temp read failed: {err:#}");
            None
        }
    });
    let free_heap_bytes = sys::system_info().ok().map(|info| info.free_heap_bytes);
    let free_heap_kb = free_heap_bytes.unwrap_or(0) / 1024;
    bus::set_board_health(soc_temp_c, free_heap_kb);
    management::update(|state| state.set_board_health(soc_temp_c, free_heap_bytes));
}

fn update_status_led(led: &mut Option<BoardLed>, phase_step: u32) {
    let Some(led) = led.as_mut() else {
        return;
    };
    let snap = bus::ui_snapshot();
    let on = match snap.power_state {
        PowerUiState::MainsLost | PowerUiState::SafeOff => phase_step % 2 == 0,
        _ if snap.wifi_ready && snap.mqtt_ready => true,
        _ if snap.wifi_ready => (phase_step / 6) % 2 == 0,
        _ => (phase_step / 3) % 2 == 0,
    };
    let _ = led.set(on);
}

#[embassy_executor::task]
pub async fn power_service_task() {
    let mut led = match BoardLed::new() {
        Ok(led) => {
            info!("Board3 status LED ready on GPIO6");
            Some(led)
        }
        Err(err) => {
            warn!("Board3 status LED unavailable: {err:#}");
            None
        }
    };

    let mut chip_temp = match ChipTemp::new(-10, 80) {
        Ok(mut sensor) => {
            match sensor.read() {
                Ok(c) => info!("SoC die temperature sensor ready: {c:.1} C"),
                Err(err) => warn!("SoC die temperature initial read failed: {err:#}"),
            }
            Some(sensor)
        }
        Err(err) => {
            warn!("SoC die temperature sensor unavailable: {err:#}");
            None
        }
    };
    sample_board_health(&mut chip_temp);

    let mut power = match Power::new() {
        Ok(power) => Some(power),
        Err(err) => {
            warn!("Power driver unavailable: {err:#}");
            set_power_state(PowerUiState::Unavailable, "unavailable");
            None
        }
    };

    let mut monitor = power.as_ref().map(|p| {
        let m = PowerMonitor::new(p.mains_lost());
        match m.phase() {
            PowerPhase::Armed => {
                info!("Power hold armed: GPIO18=HIGH, GPIO14=LOW (external supply OK)");
                set_power_state(PowerUiState::Armed, "armed");
            }
            PowerPhase::Unarmed => {
                warn!(
                    "Power hold latched (GPIO18=HIGH), GPIO14=HIGH at boot; mains-loss shutdown disarmed until external supply LOW is observed"
                );
                set_power_state(PowerUiState::Unarmed, "unarmed");
            }
            _ => {}
        }
        m
    });

    let mut ticker = Ticker::every(POLL_PERIOD);
    let mut ticks: u32 = 0;
    loop {
        ticker.next().await;
        ticks = ticks.wrapping_add(1);

        if ticks % LED_TICK_DIVIDER == 0 {
            update_status_led(&mut led, ticks / LED_TICK_DIVIDER);
        }
        if ticks % HEALTH_PERIOD_TICKS == 0 {
            sample_board_health(&mut chip_temp);
        }

        let (Some(p), Some(m)) = (power.as_mut(), monitor.as_mut()) else {
            continue;
        };

        match m.sample(p.mains_lost()) {
            PowerAction::None => {}
            PowerAction::ArmedNow => {
                info!("Power monitor armed: external supply LOW observed on GPIO14");
                set_power_state(PowerUiState::Armed, "armed");
            }
            PowerAction::BeginShutdown => {
                warn!("Mains loss confirmed on GPIO14; starting emergency flush sequence");
                SHUTTING_DOWN.store(true, Ordering::Release);
                set_power_state(PowerUiState::MainsLost, "mains_lost");
                if let Some(l) = led.as_mut() {
                    let _ = l.set(true);
                }

                // Flush queued offline telemetry and unmount `/sdcard` before rail collapses.
                storage::flush_and_unmount_for_power_loss();

                if !p.mains_lost() {
                    warn!("External supply returned before PWR_HOLD release; aborting power-off");
                    SHUTTING_DOWN.store(false, Ordering::Release);
                    m.mark_recovered();
                    set_power_state(PowerUiState::Armed, "armed");
                    continue;
                }

                m.mark_safe_off();
                set_power_state(PowerUiState::SafeOff, "safe_off");
                if let Some(l) = led.as_mut() {
                    let _ = l.set(false);
                }
                // Give low-priority OLED task a brief window to paint SAFE OFF before cut.
                Timer::after(Duration::from_millis(250)).await;

                if !p.mains_lost() {
                    warn!("External supply returned prior to cut; keeping system alive");
                    SHUTTING_DOWN.store(false, Ordering::Release);
                    m.mark_recovered();
                    set_power_state(PowerUiState::Armed, "armed");
                    continue;
                }

                warn!("Emergency flush requested; releasing PWR_HOLD (GPIO18=LOW)");
                let _ = p.shutdown();
                loop {
                    Timer::after(Duration::from_millis(200)).await;
                }
            }
        }
    }
}
