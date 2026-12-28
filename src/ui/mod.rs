//! The screen gateway: every OLED update goes through this module.
//!
//! `Ui::new` probes the display and owns it for the whole firmware run.
//! Screens and animations are composed in `render.rs`; this task derives the
//! target screen from the bus snapshot, handles the 30 s idle return to HOME,
//! and blits only changed pages to the panel.
mod render;

use crate::drivers::board::display::Display;
use crate::drivers::sys;
use crate::gateway::bus::{self, PowerUiState, UiPage, UiSnapshot};
use anyhow::Result;
use embassy_time::{Duration, Instant, Ticker};
use log::{info, warn};

use render::{
    Frame, RenderContext, Screen, format_wall_clock, render_screen, transition_frame,
};

const IDLE_RETURN_HOME_MS: u64 = 30_000;
const ANIMATION_MS: u64 = 260;

pub struct Ui {
    display: Display,
}

impl Ui {
    pub fn new() -> Option<Ui> {
        match Display::new() {
            Ok(display) => {
                match display.address() {
                    Ok(address) => info!("SSD1306 ready: address=0x{address:02X}"),
                    Err(err) => warn!("OLED address probe: {err:#}"),
                }
                Some(Ui { display })
            }
            Err(err) => {
                warn!("OLED unavailable: {err:#}");
                None
            }
        }
    }

    /// Push only bits/pages that differ from `last`.
    fn present(&mut self, frame: &Frame, last: &mut Frame, force: bool) -> Result<()> {
        for page in 0..render::PAGES {
            let mut changed = force;
            for x in 0..render::WIDTH {
                let diff = frame.data[page][x] ^ last.data[page][x];
                if diff == 0 {
                    continue;
                }
                changed = true;
                let mut bits = diff;
                while bits != 0 {
                    let bit = bits.trailing_zeros();
                    let y = (page * 8) as u16 + bit as u16;
                    let on = (frame.data[page][x] >> bit) & 1 != 0;
                    self.display.set_pixel(x as u16, y, on)?;
                    bits &= bits - 1;
                }
            }
            if changed {
                self.display.flush_page(page as u8)?;
                last.data[page] = frame.data[page];
            }
        }
        Ok(())
    }
}

struct Animation {
    from: Screen,
    to: Screen,
    start_ms: u64,
    duration_ms: u64,
}

fn target_screen(snapshot: &UiSnapshot, provisioning: Option<&str>) -> Screen {
    match snapshot.power_state {
        PowerUiState::MainsLost => return Screen::PowerAlert(false),
        PowerUiState::SafeOff => return Screen::PowerAlert(true),
        _ => {}
    }
    if snapshot.provisioning_active && provisioning.is_some() {
        return if snapshot.provisioning_code_view {
            Screen::ProvCode
        } else {
            Screen::ProvQr
        };
    }
    match snapshot.page {
        UiPage::Home => Screen::Home,
        UiPage::Overview => Screen::Overview,
        UiPage::Network => Screen::Network,
        UiPage::Storage => Screen::Storage,
    }
}

fn draw_frame(
    ui: &mut Ui,
    last: &mut Frame,
    frame: &Frame,
) {
    if let Err(err) = ui.present(frame, last, false) {
        warn!("OLED: {err:#}");
    }
}

#[embassy_executor::task]
pub async fn ui_task(mut ui: Ui, _boot_uptime_ms: u64, provisioning: Option<String>) {
    lower_own_priority();
    let mut ticker = Ticker::every(Duration::from_millis(15));
    let mut last_frame = Frame::new();
    let mut shown: Option<Screen> = None;
    let mut anim: Option<Animation> = None;
    let mut last_activity_seq = u32::MAX;
    let mut last_activity_ms = Instant::now().as_millis();
    let mut force_present = true;

    loop {
        let snapshot = bus::ui_snapshot();
        let now_ms = Instant::now().as_millis();
        if snapshot.activity_seq != last_activity_seq {
            last_activity_seq = snapshot.activity_seq;
            last_activity_ms = now_ms;
        }

        let target = target_screen(&snapshot, provisioning.as_deref());

        // 30 s without a button event returns info pages to HOME.
        if !snapshot.provisioning_active
            && matches!(
                shown,
                Some(Screen::Overview | Screen::Network | Screen::Storage)
            )
            && matches!(
                target,
                Screen::Overview | Screen::Network | Screen::Storage
            )
            && now_ms.saturating_sub(last_activity_ms) >= IDLE_RETURN_HOME_MS
        {
            let _ = bus::return_home();
            last_activity_ms = now_ms;
        }

        let (date, time) = format_wall_clock(sys::unix_seconds(), snapshot.time_synced);
        let banner = if now_ms < snapshot.banner_until_ms {
            snapshot.banner
        } else {
            None
        };
        let ctx = RenderContext {
            snapshot: &snapshot,
            time: &time,
            date: &date,
            banner,
            provisioning_payload: provisioning.as_deref(),
        };

        let Some(current) = shown else {
            shown = Some(target);
            let frame = render_screen(target, &ctx);
            if let Err(err) = ui.present(&frame, &mut last_frame, force_present) {
                warn!("OLED: {err:#}");
            }
            force_present = false;
            ticker.next().await;
            continue;
        };

        // Power alerts are immediate and never slide.
        if matches!(target, Screen::PowerAlert(_))
            || matches!(current, Screen::PowerAlert(_))
        {
            anim = None;
            shown = Some(target);
            let frame = render_screen(target, &ctx);
            draw_frame(&mut ui, &mut last_frame, &frame);
            ticker.next().await;
            continue;
        }

        if let Some(active) = anim.take() {
            if target == active.to {
                let elapsed = now_ms.saturating_sub(active.start_ms);
                if elapsed >= active.duration_ms {
                    shown = Some(active.to);
                    let frame = render_screen(active.to, &ctx);
                    draw_frame(&mut ui, &mut last_frame, &frame);
                } else {
                    let progress = elapsed as f32 / active.duration_ms as f32;
                    let frame = transition_frame(active.from, active.to, progress, &ctx);
                    draw_frame(&mut ui, &mut last_frame, &frame);
                    anim = Some(active);
                }
                ticker.next().await;
                continue;
            }
            // Target changed mid-animation: continue from the previous target.
            shown = Some(active.to);
        }

        let current = shown.unwrap_or(target);
        if target != current {
            let animation = Animation {
                from: current,
                to: target,
                start_ms: now_ms,
                duration_ms: ANIMATION_MS,
            };
            shown = Some(target);
            let frame = transition_frame(animation.from, animation.to, 0.0, &ctx);
            draw_frame(&mut ui, &mut last_frame, &frame);
            anim = Some(animation);
        } else {
            let frame = render_screen(current, &ctx);
            draw_frame(&mut ui, &mut last_frame, &frame);
        }
        ticker.next().await;
    }
}

fn lower_own_priority() {
    use esp_idf_svc::sys;
    unsafe {
        let handle = sys::xTaskGetCurrentTaskHandle();
        sys::vTaskPrioritySet(handle, 1);
    }
}
