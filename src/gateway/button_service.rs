//! Physical button service (Board3 SW1 on GPIO7).
//!
//! Gesture mapping:
//! - Short press: cycle OLED page (`Overview` -> `Network & Power` -> `Rules & SD`)
//! - Double click: reopen Zigbee `permit_join` for 60 s and show OLED confirmation
//! - Long press (>= 1 s): toggle provisioning QR screen on/off
use crate::drivers::board::button::Button;
use crate::gateway::{bus, zigbee};
use embassy_time::{Duration, Ticker};
use log::{info, warn};

const DOUBLE_CLICK_WINDOW_MS: u32 = 250;
const POLL_PERIOD: Duration = Duration::from_millis(20);

#[embassy_executor::task]
pub async fn button_service_task() {
    let mut button = match Button::new() {
        Ok(mut btn) => {
            if let Err(err) = btn.set_double_click(DOUBLE_CLICK_WINDOW_MS) {
                warn!("Button double-click config failed: {err:#}");
            }
            info!(
                "Button ready: Board3 SW1 (GPIO7), debounce=30ms long=1000ms double={DOUBLE_CLICK_WINDOW_MS}ms"
            );
            btn
        }
        Err(err) => {
            warn!("Button unavailable: {err:#}");
            return;
        }
    };

    let mut ticker = Ticker::every(POLL_PERIOD);
    loop {
        loop {
            match button.poll() {
                Ok(Some(event)) => match event.kind {
                    "SHORT" => {
                        bus::note_ui_activity();
                        let page = bus::next_ui_page();
                        info!("Button SHORT ({} ms): OLED page -> {page:?}", event.held_ms);
                    }
                    "DOUBLE" => {
                        bus::note_ui_activity();
                        info!("Button DOUBLE: reopening Zigbee permit_join (60 s)");
                        zigbee::request_permit_join();
                        bus::set_ui_banner("ZB JOIN OPEN 60S", 4_000);
                    }
                    "LONG" => {
                        bus::note_ui_activity();
                        let active = bus::toggle_provisioning_qr();
                        info!("Button LONG ({} ms): OLED QR active={active}", event.held_ms);
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(err) => {
                    warn!("Button poll: {err:#}");
                    break;
                }
            }
        }
        ticker.next().await;
    }
}
