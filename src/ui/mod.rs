//! The screen gateway: every OLED update goes through this module.
//!
//! `Ui::new` probes the display and owns it for the whole firmware run.
//! Supports three button-cycled status pages (`Overview`, `Network & Power`,
//! `SD & Rules`), an on-demand provisioning QR view, transient status banners,
//! and a highest-priority emergency mains-loss alert screen.
use crate::drivers::board::display::Display;
use crate::gateway::bus::{self, PowerUiState, UiPage, UiSnapshot};
use crate::gateway::model::Value;
use anyhow::Result;
use embassy_time::{Duration, Instant, Ticker};
use log::{info, warn};
use qrcodegen::{QrCode, QrCodeEcc};
use std::fmt;

/// Text columns of the OLED canvas: 21 glyph cells of 6 px.
const WIDTH: usize = 21;
/// Data rows on the 64 px tall OLED (rows 4..=7).
const DISPLAY_ROWS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Icon {
    left: u8,
    right: u8,
}

macro_rules! icons {
    ($($name:ident = ($left:literal, $right:literal)),* $(,)?) => {
        impl Icon {
            $(pub const $name: Icon = Icon { left: $left, right: $right };)*
        }
    };
}

icons! {
    WIFI = (0x80, 0x81),
    BLE = (0x82, 0x83),
    ZB = (0x84, 0x85),
    BAT = (0x86, 0x87),
    LINK = (0x88, 0x89),
    WARN = (0x8A, 0x8B),
    HEART = (0x8C, 0x8D),
    SIG = (0x8E, 0x8F),
}

impl Icon {
    fn half_byte(&self, side: u8) -> char {
        char::from_u32(0xE000 + u32::from(side)).expect("valid private-use char")
    }

    pub fn half_left(&self) -> char {
        self.half_byte(self.left)
    }

    pub fn half_right(&self) -> char {
        self.half_byte(self.right)
    }
}

impl fmt::Display for Icon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Write::write_char(f, self.half_left())?;
        fmt::Write::write_char(f, self.half_right())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub wifi: bool,
    pub ble: bool,
    pub zigbee: bool,
}

pub struct Ui {
    display: Display,
}

impl Ui {
    pub fn new() -> Option<Ui> {
        match Display::new() {
            Ok(display) => {
                match display.address() {
                    Ok(address) => {
                        info!("SSD1306 ready: address=0x{address:02X}")
                    }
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

    pub fn draw(&mut self, links: Links, time: &str, header: &str, rows: &[String]) -> Result<()> {
        let wifi = if links.wifi { Icon::WIFI } else { Icon::WARN };
        let ble = if links.ble { Icon::BLE } else { Icon::WARN };
        let zigbee = if links.zigbee { Icon::ZB } else { Icon::WARN };
        let width = WIDTH - 6;
        self.row(0, &format!("{wifi}{ble}{zigbee}{time:>width$}"))?;
        self.row(2, header)?;
        for index in 0..DISPLAY_ROWS {
            let line = rows.get(index).map(String::as_str).unwrap_or("");
            self.row(4 + index as u8, line)?;
        }
        Ok(())
    }

    pub fn draw_power_alert(&mut self, safe_off: bool) -> Result<()> {
        self.row(0, &format!("{} POWER LOST", Icon::WARN))?;
        self.row(2, if safe_off { "FLUSH COMPLETE" } else { "MAINS DISCONNECTED" })?;
        self.row(4, if safe_off { "SAFE TO POWER OFF" } else { "SAVING SD & STATE.." })?;
        self.row(5, "")?;
        self.row(6, "")?;
        self.row(7, "")
    }

    fn row(&mut self, row: u8, text: &str) -> Result<()> {
        self.display.write_line(row, text)?;
        self.display.flush_page(row)
    }

    pub fn clear(&mut self) -> Result<()> {
        self.display.clear()
    }

    pub fn pixel(&mut self, x: i32, y: i32, on: bool) -> Result<()> {
        if x < 0 || y < 0 || x >= 128 || y >= 64 {
            return Ok(());
        }
        self.display.set_pixel(x as u16, y as u16, on)
    }

    pub fn flush(&mut self) -> Result<()> {
        self.display.flush()
    }
}

#[derive(Default)]
struct ViewState {
    zigbee_ready: bool,
    ble_ready: bool,
    wifi_ready: bool,
    mqtt_ready: bool,
    time_synced: bool,
    ip: Option<[u8; 4]>,
    peer: Option<(u16, bool)>,
    latest: [Option<(crate::gateway::model::Property, Value)>; bus::LATEST_SLOTS],
    page: UiPage,
    sd_mounted: bool,
    sd_mib: u32,
    rule_count: u8,
    rules_fired: u32,
    offline_pending_bytes: u32,
    offline_replayed: u32,
    power_state: PowerUiState,
    soc_temp_c: Option<f32>,
    free_heap_kb: u32,
    banner: Option<&'static str>,
}

impl ViewState {
    fn apply(&mut self, snapshot: UiSnapshot, now_ms: u64) {
        self.zigbee_ready = snapshot.zigbee_ready;
        self.wifi_ready = snapshot.wifi_ready;
        self.ble_ready = snapshot.ble_ready;
        self.mqtt_ready = snapshot.mqtt_ready;
        self.time_synced = snapshot.time_synced;
        self.ip = snapshot.ip;
        self.peer = snapshot.peer;
        self.page = snapshot.page;
        self.sd_mounted = snapshot.sd_mounted;
        self.sd_mib = snapshot.sd_mib;
        self.rule_count = snapshot.rule_count;
        self.rules_fired = snapshot.rules_fired;
        self.offline_pending_bytes = snapshot.offline_pending_bytes;
        self.offline_replayed = snapshot.offline_replayed;
        self.power_state = snapshot.power_state;
        self.soc_temp_c = snapshot.soc_temp_c;
        self.free_heap_kb = snapshot.free_heap_kb;
        self.banner = if now_ms < snapshot.banner_until_ms {
            snapshot.banner
        } else {
            None
        };
        self.latest = snapshot.latest;
    }

    fn lines(&self) -> (Links, String, [String; DISPLAY_ROWS]) {
        let links = Links {
            wifi: self.wifi_ready,
            ble: self.ble_ready,
            zigbee: self.zigbee_ready,
        };
        match self.page {
            UiPage::Overview => {
                let header = if let Some(banner) = self.banner {
                    banner.to_string()
                } else {
                    match self.peer {
                        Some((address, true)) => format!("PEER 0X{address:04X} UP"),
                        Some((address, false)) => format!("PEER 0X{address:04X} OFF"),
                        None if self.zigbee_ready => "ZB READY NO DEV".to_string(),
                        None => "ZIGBEE STARTING".to_string(),
                    }
                };
                let metrics = self.format_overview_rows();
                (links, header, metrics)
            }
            UiPage::Network => {
                let header = self
                    .banner
                    .map(str::to_string)
                    .unwrap_or_else(|| "NET & PWR      [2/3]".to_string());
                let ip_line = match self.ip {
                    Some(ip) => format!("IP {}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]),
                    None => "IP OFFLINE".to_string(),
                };
                let pwr_tag = match self.power_state {
                    PowerUiState::Armed => "ARMED",
                    PowerUiState::Unarmed => "DISARM",
                    PowerUiState::MainsLost => "LOST",
                    PowerUiState::SafeOff => "OFF",
                    PowerUiState::Unavailable => "N/A",
                };
                let mqtt_pwr_line = format!(
                    "MQTT:{} PWR:{}",
                    if self.mqtt_ready { "UP" } else { "DN" },
                    pwr_tag
                );
                let health_line = match self.soc_temp_c {
                    Some(c) => format!("SOC:{c:.1}C RAM:{}K", self.free_heap_kb),
                    None => format!("SOC:--   RAM:{}K", self.free_heap_kb),
                };
                let hint_line = "SW1:1xPG 2xZB L:QR".to_string();
                (links, header, [ip_line, mqtt_pwr_line, health_line, hint_line])
            }
            UiPage::Storage => {
                let header = self
                    .banner
                    .map(str::to_string)
                    .unwrap_or_else(|| "SD & RULES     [3/3]".to_string());
                let sd_line = if self.sd_mounted {
                    format!("SD {}MB FAT", self.sd_mib)
                } else {
                    "SD NOT MOUNTED".to_string()
                };
                let rules_line = format!("RULES {} FIRE {}", self.rule_count, self.rules_fired);
                let spool_line = format!(
                    "SPOOL {}B R{}",
                    self.offline_pending_bytes, self.offline_replayed
                );
                let drop_line = format!(
                    "DROP UP:{} RL:{}",
                    bus::uplink_dropped(),
                    bus::rules_dropped()
                );
                (links, header, [sd_line, rules_line, spool_line, drop_line])
            }
        }
    }


    fn find_prop(&self, name: &str) -> Option<Value> {
        self.latest.iter().flatten().find_map(|(prop, val)| {
            (prop.name() == name).then_some(*val)
        })
    }

    fn format_overview_rows(&self) -> [String; DISPLAY_ROWS] {
        let mut lines: Vec<String> = Vec::with_capacity(DISPLAY_ROWS);
        let temp = self.find_prop("temperature");
        let humi = self.find_prop("humidity");
        match (temp, humi) {
            (Some(Value::Number(t)), Some(Value::Number(h))) => {
                lines.push(format!("T:{t:.1}C  H:{h:.0}%"));
            }
            (Some(Value::Number(t)), _) => lines.push(format!("TEMP {t:.1} C")),
            (_, Some(Value::Number(h))) => lines.push(format!("HUMI {h:.0} %")),
            _ => {}
        }
        if let Some(Value::Number(lx)) = self.find_prop("illuminance") {
            lines.push(format!("LUX  {lx:.0} lx"));
        }
        if let Some(Value::Number(pct)) = self.find_prop("brightness") {
            lines.push(format!("LED  {pct:.0}%"));
        }
        if let Some(Value::Bool(on)) = self.find_prop("power") {
            lines.push(format!("ZB SW {}", if on { "ON" } else { "OFF" }));
        }
        // Fallback for any other custom property if space remains.
        for (prop, val) in self.latest.iter().flatten() {
            if lines.len() >= DISPLAY_ROWS {
                break;
            }
            if matches!(
                prop.name(),
                "temperature" | "humidity" | "illuminance" | "brightness" | "power"
            ) {
                continue;
            }
            lines.push(format!(
                "{} {}{}",
                prop.label,
                render_value(val),
                prop.display_unit
            ));
        }
        std::array::from_fn(|i| lines.get(i).cloned().unwrap_or_default())
    }
}

fn render_value(value: &Value) -> String {
    match value {
        Value::Bool(true) => "ON".to_string(),
        Value::Bool(false) => "OFF".to_string(),
        Value::Number(number) => format!("{number:.2}"),
        Value::Text(text) => (*text).to_string(),
    }
}

const DISPLAY_TZ_OFFSET_SECS: u64 = 8 * 3600;

fn uptime_clock(boot_uptime_ms: u64, started: Instant) -> String {
    let seconds = boot_uptime_ms / 1000 + started.elapsed().as_secs();
    format!("{:02}:{:02}", (seconds / 60) % 60, seconds % 60)
}

fn wall_clock(epoch_secs: u64) -> String {
    let local = epoch_secs.wrapping_add(DISPLAY_TZ_OFFSET_SECS);
    format!("{:02}:{:02}", (local / 3600) % 24, (local / 60) % 60)
}

fn current_wall_clock() -> Option<String> {
    crate::drivers::sys::unix_seconds().map(wall_clock)
}

#[embassy_executor::task]
pub async fn ui_task(mut ui: Ui, boot_uptime_ms: u64, provisioning: Option<String>) {
    lower_own_priority();
    let started = Instant::now();
    let mut state = ViewState::default();
    let mut ticker = Ticker::every(Duration::from_millis(200));
    let mut qr_drawn = false;
    let mut qr_failed = false;
    let mut power_drawn: Option<bool> = None;
    let mut last_frame: Option<(Links, String, String, [String; DISPLAY_ROWS])> = None;
    let mut status_key: Option<(bool, bool, bool)> = None;

    loop {
        let snapshot = bus::ui_snapshot();

        // 1. Highest priority: emergency mains-loss alert.
        if matches!(
            snapshot.power_state,
            PowerUiState::MainsLost | PowerUiState::SafeOff
        ) {
            let safe_off = snapshot.power_state == PowerUiState::SafeOff;
            if power_drawn != Some(safe_off) {
                if qr_drawn {
                    let _ = ui.clear();
                    qr_drawn = false;
                }
                if let Err(err) = ui.draw_power_alert(safe_off) {
                    warn!("OLED power alert: {err:#}");
                }
                power_drawn = Some(safe_off);
                last_frame = None;
            }
            ticker.next().await;
            continue;
        }
        if power_drawn.is_some() {
            let _ = ui.clear();
            power_drawn = None;
        }

        // 2. Provisioning QR view (initial onboarding or button LONG toggle).
        let want_qr = snapshot.provisioning_active && provisioning.is_some();
        if want_qr {
            if !qr_drawn
                && !qr_failed
                && let Some(payload) = provisioning.as_deref()
            {
                match draw_qr(&mut ui, payload) {
                    Ok(()) => {
                        info!("Provisioning QR shown: {payload}");
                        qr_drawn = true;
                        last_frame = None;
                    }
                    Err(err) => {
                        warn!("Provisioning QR: {err:#}");
                        qr_failed = true;
                    }
                }
            }
        } else {
            if qr_drawn {
                if let Err(err) = ui.clear() {
                    warn!("OLED clear: {err:#}");
                }
                qr_drawn = false;
                last_frame = None;
            }
            let now_ms = Instant::now().as_millis();
            state.apply(snapshot, now_ms);
            let (links, header, rows) = state.lines();
            let clock = if state.time_synced {
                current_wall_clock().unwrap_or_else(|| uptime_clock(boot_uptime_ms, started))
            } else {
                uptime_clock(boot_uptime_ms, started)
            };
            let key = (links.wifi, links.ble, state.time_synced);
            if status_key != Some(key) {
                status_key = Some(key);
                info!(
                    "Status page: wifi={} ble={} zigbee={} time_synced={} clock={clock}",
                    links.wifi, links.ble, links.zigbee, state.time_synced
                );
            }
            let frame = (links, clock, header, rows);
            if last_frame.as_ref() != Some(&frame) {
                if let Err(err) = ui.draw(frame.0, &frame.1, &frame.2, &frame.3) {
                    warn!("OLED: {err:#}");
                } else {
                    last_frame = Some(frame);
                }
            }
        }
        ticker.next().await;
    }
}

fn draw_qr(ui: &mut Ui, payload: &str) -> Result<()> {
    let code = QrCode::encode_text(payload, QrCodeEcc::Low)?;
    let modules = code.size();
    let (scale, origin_x, origin_y) = crate::gateway::provisioning::qr_layout(modules)
        .ok_or_else(|| anyhow::anyhow!("QR is too large for the 128x64 panel"))?;
    info!(
        "Provisioning QR: {modules} modules, scale {scale}, {}x{} px at ({origin_x},{origin_y})",
        modules * scale,
        modules * scale
    );
    ui.clear()?;
    for y in 0..modules {
        for x in 0..modules {
            if !code.get_module(x, y) {
                continue;
            }
            for dy in 0..scale {
                for dx in 0..scale {
                    ui.pixel(origin_x + x * scale + dx, origin_y + y * scale + dy, true)?;
                }
            }
        }
    }
    ui.flush()
}

fn lower_own_priority() {
    use esp_idf_svc::sys;
    unsafe {
        let handle = sys::xTaskGetCurrentTaskHandle();
        sys::vTaskPrioritySet(handle, 1);
    }
}
