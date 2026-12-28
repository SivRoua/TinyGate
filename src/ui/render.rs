//! Pixel framebuffer, fonts, screens and eased transitions for the 128x64 OLED.
//!
//! This module is hardware-free so host tests can assert layouts and animation
//! frames without touching I2C. `ui/mod.rs` blits frame differences to the
//! display and flushes only the changed pages.
use crate::gateway::bus::{self, PowerUiState, UiSnapshot};
use crate::gateway::model::Value;
use crate::gateway::provisioning;
use qrcodegen::{QrCode, QrCodeEcc};

pub const WIDTH: usize = 128;
pub const HEIGHT: usize = 64;
pub const PAGES: usize = 8;

const HOME_TIME_X: i32 = 6;
const HOME_TIME_Y: i32 = 10;
const HOME_TIME_SCALE: i32 = 4;
const HOME_DATE_X: i32 = 5;
const HOME_DATE_Y: i32 = 44;
const HOME_DATE_SCALE: i32 = 2;
const TOPBAR_TIME_X: i32 = 97;
const TOPBAR_TIME_Y: i32 = 0;
const TOPBAR_ICON_Y: i32 = 0;
const ICON_X0: i32 = 2;
const ICON_STEP: i32 = 13;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Overview,
    Network,
    Storage,
    ProvQr,
    ProvCode,
    PowerAlert(bool),
}

impl Screen {
    fn is_info_like(self) -> bool {
        matches!(
            self,
            Self::Overview | Self::Network | Self::Storage | Self::ProvCode
        )
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Frame {
    /// SSD1306 page layout: 8 pages x 128 columns, bit = row within page.
    pub data: [[u8; WIDTH]; PAGES],
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

impl Frame {
    pub fn new() -> Self {
        Self {
            data: [[0u8; WIDTH]; PAGES],
        }
    }

    pub fn set_pixel(&mut self, x: i32, y: i32, on: bool) {
        if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
            return;
        }
        let page = (y as usize) / 8;
        let bit = 1u8 << ((y as usize) % 8);
        if on {
            self.data[page][x as usize] |= bit;
        } else {
            self.data[page][x as usize] &= !bit;
        }
    }

    pub fn get_pixel(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
            return false;
        }
        let page = (y as usize) / 8;
        let bit = (y as usize) % 8;
        (self.data[page][x as usize] >> bit) & 1 != 0
    }

    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32) {
        let scale = scale.max(1);
        let mut cursor = x;
        for ch in text.chars() {
            let cols = glyph(ch);
            for (col_idx, col) in cols.iter().enumerate() {
                for row in 0..7 {
                    if col & (1 << row) == 0 {
                        continue;
                    }
                    let px = cursor + col_idx as i32 * scale;
                    let py = y + row as i32 * scale;
                    for dy in 0..scale {
                        for dx in 0..scale {
                            self.set_pixel(px + dx, py + dy, true);
                        }
                    }
                }
            }
            cursor += 6 * scale;
        }
    }

}

pub fn text_width(text: &str, scale: i32) -> i32 {
    let count = text.chars().count() as i32;
    if count == 0 {
        0
    } else {
        count * 6 * scale.max(1) - scale.max(1)
    }
}

pub fn draw_text_centered(frame: &mut Frame, y: i32, text: &str, scale: i32) {
    let x = (WIDTH as i32 - text_width(text, scale)).max(0) / 2;
    frame.draw_text(x, y, text, scale);
}

pub struct RenderContext<'a> {
    pub snapshot: &'a UiSnapshot,
    pub time: &'a str,
    pub date: &'a str,
    pub banner: Option<&'a str>,
    pub provisioning_payload: Option<&'a str>,
}

/// Convert Unix seconds to local UTC+8 (date `YYYY-MM-DD`, time `HH:MM`).
pub fn format_wall_clock(epoch_secs: Option<u64>, synced: bool) -> (String, String) {
    if !synced {
        return ("----------".to_string(), "--:--".to_string());
    }
    let Some(epoch) = epoch_secs else {
        return ("----------".to_string(), "--:--".to_string());
    };
    let local = epoch.saturating_add(8 * 3600);
    let days = (local / 86_400) as i64;
    let secs_of_day = local % 86_400;
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{:02}:{:02}", secs_of_day / 3600, (secs_of_day / 60) % 60),
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn home_date_layer(ctx: &RenderContext) -> Frame {
    let mut frame = Frame::new();
    frame.draw_text(
        HOME_DATE_X,
        HOME_DATE_Y,
        ctx.date,
        HOME_DATE_SCALE,
    );
    frame
}

fn home_frame(ctx: &RenderContext) -> Frame {
    let mut frame = home_date_layer(ctx);
    frame.draw_text(
        HOME_TIME_X,
        HOME_TIME_Y,
        ctx.time,
        HOME_TIME_SCALE,
    );
    frame
}

fn draw_topbar_icons(frame: &mut Frame, ctx: &RenderContext, y_offset: i32) {
    let icons = [
        (TopIcon::Wifi, ctx.snapshot.wifi_ready),
        (TopIcon::Ble, ctx.snapshot.ble_ready),
        (TopIcon::Zigbee, ctx.snapshot.zigbee_ready),
        (TopIcon::Cloud, ctx.snapshot.mqtt_ready),
    ];
    for (index, (icon, active)) in icons.into_iter().enumerate() {
        draw_icon(
            frame,
            ICON_X0 + index as i32 * ICON_STEP,
            TOPBAR_ICON_Y + y_offset,
            icon,
            active,
        );
    }
}

fn topbar_frame(ctx: &RenderContext) -> Frame {
    let mut frame = Frame::new();
    draw_topbar_icons(&mut frame, ctx, 0);
    frame.draw_text(TOPBAR_TIME_X, TOPBAR_TIME_Y, ctx.time, 1);
    frame
}

fn info_content(screen: Screen, ctx: &RenderContext) -> Frame {
    let mut frame = Frame::new();
    if let Some(banner) = ctx.banner {
        draw_text_centered(&mut frame, 8, banner, 1);
    } else {
        match screen {
            Screen::Overview => draw_page_title(&mut frame, "OVERVIEW", "1/3"),
            Screen::Network => draw_page_title(&mut frame, "NETWORK", "2/3"),
            Screen::Storage => draw_page_title(&mut frame, "STORAGE", "3/3"),
            Screen::ProvCode => draw_text_centered(&mut frame, 8, "PAIRING CODE", 1),
            _ => {}
        }
    }
    match screen {
        Screen::Overview => draw_overview_rows(&mut frame, ctx),
        Screen::Network => draw_network_rows(&mut frame, ctx),
        Screen::Storage => draw_storage_rows(&mut frame, ctx),
        Screen::ProvCode => draw_code_rows(&mut frame, ctx),
        _ => {}
    }
    frame
}

fn draw_page_title(frame: &mut Frame, title: &str, page: &str) {
    frame.draw_text(0, 8, title, 1);
    let x = WIDTH as i32 - text_width(page, 1);
    frame.draw_text(x, 8, page, 1);
}

fn draw_rows(frame: &mut Frame, lines: &[String]) {
    for (index, line) in lines.iter().take(6).enumerate() {
        frame.draw_text(0, 16 + index as i32 * 8, line, 1);
    }
}

fn latest_prop<'a>(ctx: &'a RenderContext, name: &str) -> Option<Value> {
    ctx.snapshot
        .latest
        .iter()
        .flatten()
        .find_map(|(prop, value)| (prop.name() == name).then_some(*value))
}

fn draw_overview_rows(frame: &mut Frame, ctx: &RenderContext) {
    let mut lines: Vec<String> = Vec::new();
    let temp = match latest_prop(ctx, "temperature") {
        Some(Value::Number(v)) => Some(v),
        _ => None,
    };
    let humi = match latest_prop(ctx, "humidity") {
        Some(Value::Number(v)) => Some(v),
        _ => None,
    };
    match (temp, humi) {
        (Some(t), Some(h)) => lines.push(format!("TEMP {t:.1}C   HUM {h:.0}%")),
        (Some(t), None) => lines.push(format!("TEMP {t:.1}C")),
        (None, Some(h)) => lines.push(format!("HUM {h:.0}%")),
        (None, None) => {}
    }
    if let Some(Value::Number(lx)) = latest_prop(ctx, "illuminance") {
        lines.push(format!("LIGHT {lx:.0} LX"));
    }
    let brightness = match latest_prop(ctx, "brightness") {
        Some(Value::Number(v)) => Some(v),
        _ => None,
    };
    let power = match latest_prop(ctx, "power") {
        Some(Value::Bool(v)) => Some(v),
        _ => None,
    };
    match (brightness, power) {
        (Some(led), Some(on)) => lines.push(format!(
            "LED {led:.0}%   BUZZ {}",
            if on { "ON" } else { "OFF" }
        )),
        (Some(led), None) => lines.push(format!("LED {led:.0}%")),
        (None, Some(on)) => lines.push(format!("BUZZ {}", if on { "ON" } else { "OFF" })),
        (None, None) => {}
    }
    lines.push(match ctx.snapshot.peer {
        Some((address, true)) => format!("ZB PEER {address:04X} ONLINE"),
        Some((address, false)) => format!("ZB PEER {address:04X} OFFLINE"),
        None if ctx.snapshot.zigbee_ready => "ZB READY  NO DEVICE".to_string(),
        None => "ZB STARTING".to_string(),
    });
    lines.push(format!(
        "RULES {}   FIRED {}",
        ctx.snapshot.rule_count, ctx.snapshot.rules_fired
    ));
    for (prop, value) in ctx.snapshot.latest.iter().flatten() {
        if lines.len() >= 6 {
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
            render_value(value),
            prop.display_unit
        ));
    }
    draw_rows(frame, &lines);
}

fn render_value(value: &Value) -> String {
    match value {
        Value::Bool(true) => "ON".to_string(),
        Value::Bool(false) => "OFF".to_string(),
        Value::Number(number) => format!("{number:.2}"),
        Value::Text(text) => (*text).to_string(),
    }
}

fn draw_network_rows(frame: &mut Frame, ctx: &RenderContext) {
    let mut lines = Vec::with_capacity(6);
    lines.push(if ctx.snapshot.wifi_ready {
        "WIFI: ONLINE".to_string()
    } else {
        "WIFI: OFFLINE".to_string()
    });
    lines.push(match ctx.snapshot.ip {
        Some([a, b, c, d]) => format!("IP: {a}.{b}.{c}.{d}"),
        None => "IP: NONE".to_string(),
    });
    lines.push(if ctx.snapshot.mqtt_ready {
        "CLOUD: ONLINE".to_string()
    } else {
        "CLOUD: OFFLINE".to_string()
    });
    lines.push(format!(
        "ZB:{} BLE:{}",
        if ctx.snapshot.zigbee_ready {
            "READY"
        } else {
            "WAIT"
        },
        if ctx.snapshot.ble_ready { "LINKED" } else { "OFF" }
    ));
    lines.push(match ctx.snapshot.power_state {
        PowerUiState::Armed => "POWER: HOLD READY".to_string(),
        PowerUiState::Unarmed => "POWER: USB MODE".to_string(),
        PowerUiState::Unavailable => "POWER: N/A".to_string(),
        PowerUiState::MainsLost | PowerUiState::SafeOff => "POWER: ALERT".to_string(),
    });
    lines.push(match ctx.snapshot.soc_temp_c {
        Some(c) => format!("SOC {c:.1}C  HEAP {}K", ctx.snapshot.free_heap_kb),
        None => format!("SOC --C  HEAP {}K", ctx.snapshot.free_heap_kb),
    });
    draw_rows(frame, &lines);
}

fn draw_storage_rows(frame: &mut Frame, ctx: &RenderContext) {
    let lines = vec![
        if ctx.snapshot.sd_mounted {
            format!("SD: {} MB READY", ctx.snapshot.sd_mib)
        } else {
            "SD: NOT MOUNTED".to_string()
        },
        format!(
            "RULES: {}  FIRED: {}",
            ctx.snapshot.rule_count, ctx.snapshot.rules_fired
        ),
        format!("OFFLINE QUEUE: {} B", ctx.snapshot.offline_pending_bytes),
        format!(
            "REPLAYED: {}  LOST: {}",
            ctx.snapshot.offline_replayed, ctx.snapshot.offline_dropped
        ),
        format!(
            "CLOUD LOST:{} RULE:{}",
            bus::uplink_dropped(),
            bus::rules_dropped()
        ),
    ];
    draw_rows(frame, &lines);
}

fn wrap_ascii(text: &str, width: usize) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    for chunk in bytes.chunks(width.max(1)) {
        lines.push(String::from_utf8_lossy(chunk).into_owned());
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn draw_code_rows(frame: &mut Frame, ctx: &RenderContext) {
    let payload = ctx.provisioning_payload.unwrap_or("");
    if payload.is_empty() {
        draw_text_centered(frame, 28, "NO CODE", 1);
        return;
    }
    for (index, line) in wrap_ascii(payload, 21).iter().take(4).enumerate() {
        frame.draw_text(0, 22 + index as i32 * 10, line, 1);
    }
}

fn qr_frame(ctx: &RenderContext) -> Frame {
    let mut frame = Frame::new();
    let Some(payload) = ctx.provisioning_payload else {
        draw_text_centered(&mut frame, 28, "NO QR CODE", 1);
        return frame;
    };
    let Ok(code) = QrCode::encode_text(payload, QrCodeEcc::Low) else {
        draw_text_centered(&mut frame, 28, "QR ERROR", 1);
        return frame;
    };
    let modules = code.size();
    let Some((scale, origin_x, origin_y)) = provisioning::qr_layout(modules) else {
        draw_text_centered(&mut frame, 28, "QR TOO BIG", 1);
        return frame;
    };
    for y in 0..modules {
        for x in 0..modules {
            if !code.get_module(x, y) {
                continue;
            }
            for dy in 0..scale {
                for dx in 0..scale {
                    frame.set_pixel(
                        origin_x + x * scale + dx,
                        origin_y + y * scale + dy,
                        true,
                    );
                }
            }
        }
    }
    frame
}

fn power_alert_frame(safe_off: bool) -> Frame {
    let mut frame = Frame::new();
    draw_text_centered(&mut frame, 2, "POWER LOST", 2);
    if safe_off {
        draw_text_centered(&mut frame, 24, "SAVE COMPLETE", 1);
        draw_text_centered(&mut frame, 38, "SAFE TO POWER OFF", 1);
    } else {
        draw_text_centered(&mut frame, 24, "SAVING DATA...", 1);
        draw_text_centered(&mut frame, 38, "DO NOT UNPLUG", 1);
    }
    frame
}

pub fn render_screen(screen: Screen, ctx: &RenderContext) -> Frame {
    match screen {
        Screen::Home => home_frame(ctx),
        Screen::Overview | Screen::Network | Screen::Storage | Screen::ProvCode => {
            let mut frame = topbar_frame(ctx);
            let content = info_content(screen, ctx);
            for page in 1..PAGES {
                frame.data[page] = content.data[page];
            }
            frame
        }
        Screen::ProvQr => qr_frame(ctx),
        Screen::PowerAlert(safe_off) => power_alert_frame(safe_off),
    }
}

fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn slide_region(
    out: &mut Frame,
    old: &Frame,
    new: &Frame,
    dx: i32,
    y_start: i32,
) {
    for y in y_start..HEIGHT as i32 {
        for x in 0..WIDTH as i32 {
            let on = if x < dx {
                old.get_pixel(x + WIDTH as i32 - dx, y)
            } else {
                new.get_pixel(x - dx, y)
            };
            out.set_pixel(x, y, on);
        }
    }
}

/// Render one eased transition frame. Page content always slides right-to-left
/// (new page enters from the right). HOME transitions additionally morph the
/// time between the big clock and topbar, while the topbar icons drop in or
/// slide out vertically.
pub fn transition_frame(
    from: Screen,
    to: Screen,
    progress: f32,
    ctx: &RenderContext,
) -> Frame {
    if from == to {
        return render_screen(to, ctx);
    }
    let e = ease_in_out(progress);
    let home_info_pair = (from == Screen::Home && to.is_info_like())
        || (to == Screen::Home && from.is_info_like());
    if home_info_pair {
        let mut out = Frame::new();
        let dx = (WIDTH as f32 * (1.0 - e)).round() as i32;
        let old_layer = if from == Screen::Home {
            home_date_layer(ctx)
        } else {
            info_content(from, ctx)
        };
        let new_layer = if to == Screen::Home {
            home_date_layer(ctx)
        } else {
            info_content(to, ctx)
        };
        slide_region(&mut out, &old_layer, &new_layer, dx, 8);
        let icon_y = if from == Screen::Home {
            -(8.0 * (1.0 - e)).round() as i32
        } else {
            -(8.0 * e).round() as i32
        };
        draw_topbar_icons(&mut out, ctx, icon_y);
        let t = if to == Screen::Home { 1.0 - e } else { e };
        let x = HOME_TIME_X as f32 + (TOPBAR_TIME_X as f32 - HOME_TIME_X as f32) * t;
        let y = HOME_TIME_Y as f32 + (TOPBAR_TIME_Y as f32 - HOME_TIME_Y as f32) * t;
        let scale = ((HOME_TIME_SCALE as f32
            - (HOME_TIME_SCALE - 1) as f32 * t)
            .round() as i32)
            .clamp(1, HOME_TIME_SCALE);
        out.draw_text(x.round() as i32, y.round() as i32, ctx.time, scale);
        return out;
    }

    let old = render_screen(from, ctx);
    let new = render_screen(to, ctx);
    let mut out = Frame::new();
    let dx = (WIDTH as f32 * (1.0 - e)).round() as i32;
    if from.is_info_like() && to.is_info_like() {
        out.data[0] = new.data[0];
        slide_region(&mut out, &old, &new, dx, 8);
    } else {
        slide_region(&mut out, &old, &new, dx, 0);
    }
    out
}

// ---------------- icons ----------------

#[derive(Clone, Copy)]
enum TopIcon {
    Wifi,
    Ble,
    Zigbee,
    Cloud,
}

const WIFI_LEFT: [u8; 5] = [0x00, 0x02, 0x09, 0x15, 0x55];
const WIFI_RIGHT: [u8; 5] = [0x55, 0x15, 0x09, 0x02, 0x00];
const BLE_LEFT: [u8; 5] = [0x00, 0x00, 0x24, 0x18, 0x7F];
const BLE_RIGHT: [u8; 5] = [0x49, 0x2A, 0x14, 0x00, 0x00];
const ZB_LEFT: [u8; 5] = [0x00, 0x00, 0x41, 0x61, 0x51];
const ZB_RIGHT: [u8; 5] = [0x49, 0x45, 0x43, 0x41, 0x00];

const CLOUD_ROWS: [&str; 7] = [
    "....###....",
    "..##...##..",
    ".#.......#.",
    "#.........#",
    "#.........#",
    ".#.......#.",
    "..#######..",
];

fn draw_icon(frame: &mut Frame, x: i32, y: i32, icon: TopIcon, active: bool) {
    match icon {
        TopIcon::Wifi => draw_icon_halves(frame, x, y, &WIFI_LEFT, &WIFI_RIGHT),
        TopIcon::Ble => draw_icon_halves(frame, x, y, &BLE_LEFT, &BLE_RIGHT),
        TopIcon::Zigbee => draw_icon_halves(frame, x, y, &ZB_LEFT, &ZB_RIGHT),
        TopIcon::Cloud => {
            for (row, line) in CLOUD_ROWS.iter().enumerate() {
                for (col, ch) in line.bytes().enumerate() {
                    if ch == b'#' {
                        frame.set_pixel(x + col as i32, y + row as i32, true);
                    }
                }
            }
        }
    }
    if !active {
        for i in 0..6 {
            frame.set_pixel(x + 2 + i, y + 1 + i, true);
        }
    }
}

fn draw_icon_halves(frame: &mut Frame, x: i32, y: i32, left: &[u8; 5], right: &[u8; 5]) {
    for (half, cols) in [left, right].into_iter().enumerate() {
        let base_x = x + half as i32 * 6;
        for (col_idx, col) in cols.iter().enumerate() {
            for row in 0..7 {
                if col & (1 << row) != 0 {
                    frame.set_pixel(base_x + col_idx as i32, y + row as i32, true);
                }
            }
        }
    }
}

// ---------------- 5x7 font ----------------

/// Complete 95-glyph printable ASCII font (0x20..=0x7E), 7 row bytes per glyph.
/// Source: VFD_FONT[95][7] from DICK-Project LCD.c
/// https://gitee.com/kanaDE-Chan/DICK-Project/blob/master/LCD.c
const VFD_FONT: [[u8; 7]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 00 ' '
    [0x20, 0x20, 0x20, 0x20, 0x20, 0x00, 0x20], // 01 '!'
    [0x50, 0x50, 0x50, 0x00, 0x00, 0x00, 0x00], // 02 '"'
    [0x50, 0x50, 0xF8, 0x50, 0xF8, 0x50, 0x50], // 03 '#'
    [0x20, 0x78, 0xA0, 0x50, 0x08, 0xD0, 0x00], // 04 '$'
    [0xC0, 0xC8, 0x10, 0x20, 0x40, 0x98, 0x18], // 05 '%'
    [0xE0, 0x90, 0xA0, 0x40, 0xA8, 0x90, 0x68], // 06 '&'
    [0x60, 0x20, 0x40, 0x00, 0x00, 0x00, 0x00], // 07 '''
    [0x10, 0x20, 0x40, 0x40, 0x40, 0x20, 0x10], // 08 '('
    [0x40, 0x20, 0x10, 0x10, 0x10, 0x20, 0x40], // 09 ')'
    [0x00, 0x50, 0x20, 0xF8, 0x20, 0x50, 0x00], // 10 '*'
    [0x00, 0x20, 0x20, 0xF8, 0x20, 0x20, 0x00], // 11 '+'
    [0x00, 0x00, 0x00, 0x00, 0x60, 0x20, 0x40], // 12 ','
    [0x00, 0x00, 0x00, 0xF8, 0x00, 0x00, 0x00], // 13 '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x60], // 14 '.'
    [0x00, 0x08, 0x10, 0x20, 0x40, 0x80, 0x00], // 15 '/'
    [0x70, 0x88, 0x98, 0xA8, 0xC8, 0x88, 0x70], // 16 '0'
    [0x20, 0x60, 0x20, 0x20, 0x20, 0x20, 0x70], // 17 '1'
    [0x70, 0x88, 0x08, 0x10, 0x20, 0x40, 0xF8], // 18 '2'
    [0xF8, 0x10, 0x20, 0x10, 0x08, 0x88, 0x70], // 19 '3'
    [0x10, 0x30, 0x50, 0x90, 0xF8, 0x10, 0x10], // 20 '4'
    [0xF8, 0x80, 0xF0, 0x08, 0x08, 0x88, 0x70], // 21 '5'
    [0x30, 0x40, 0x80, 0xF0, 0x88, 0x88, 0x70], // 22 '6'
    [0xF8, 0x08, 0x10, 0x20, 0x40, 0x40, 0x40], // 23 '7'
    [0x70, 0x88, 0x88, 0x70, 0x88, 0x88, 0x70], // 24 '8'
    [0x70, 0x88, 0x88, 0x78, 0x08, 0x10, 0x60], // 25 '9'
    [0x00, 0x60, 0x60, 0x00, 0x60, 0x60, 0x00], // 26 ':'
    [0x00, 0x60, 0x60, 0x00, 0x60, 0x20, 0x40], // 27 ';'
    [0x08, 0x10, 0x20, 0x40, 0x20, 0x10, 0x08], // 28 '<'
    [0x00, 0x00, 0xF8, 0x00, 0xF8, 0x00, 0x00], // 29 '='
    [0x80, 0x40, 0x20, 0x10, 0x20, 0x40, 0x80], // 30 '>'
    [0x70, 0x88, 0x08, 0x10, 0x20, 0x00, 0x20], // 31 '?'
    [0x70, 0x88, 0x08, 0x68, 0xA8, 0xA8, 0x70], // 32 '@'
    [0x70, 0x88, 0x88, 0x88, 0xF8, 0x88, 0x88], // 33 'A'
    [0xF0, 0x88, 0x88, 0xF0, 0x88, 0x88, 0xF0], // 34 'B'
    [0x70, 0x88, 0x80, 0x80, 0x80, 0x88, 0x70], // 35 'C'
    [0xE0, 0x90, 0x88, 0x88, 0x88, 0x90, 0xE0], // 36 'D'
    [0xF8, 0x80, 0x80, 0xF0, 0x80, 0x80, 0xF8], // 37 'E'
    [0xF8, 0x80, 0x80, 0xE0, 0x80, 0x80, 0x80], // 38 'F'
    [0x70, 0x88, 0x80, 0x80, 0x98, 0x88, 0x70], // 39 'G'
    [0x88, 0x88, 0x88, 0xF8, 0x88, 0x88, 0x88], // 40 'H'
    [0x70, 0x20, 0x20, 0x20, 0x20, 0x20, 0x70], // 41 'I'
    [0x38, 0x10, 0x10, 0x10, 0x10, 0x90, 0x60], // 42 'J'
    [0x88, 0x90, 0xA0, 0xC0, 0xA0, 0x90, 0x88], // 43 'K'
    [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0xF8], // 44 'L'
    [0x88, 0xD8, 0xA8, 0x88, 0x88, 0x88, 0x88], // 45 'M'
    [0x88, 0x88, 0xC8, 0xA8, 0x98, 0x88, 0x88], // 46 'N'
    [0x70, 0x88, 0x88, 0x88, 0x88, 0x88, 0x70], // 47 'O'
    [0xF0, 0x88, 0x88, 0xF0, 0x80, 0x80, 0x80], // 48 'P'
    [0x70, 0x88, 0x88, 0x88, 0xA8, 0x90, 0x68], // 49 'Q'
    [0xF0, 0x88, 0x88, 0xF0, 0xA0, 0x90, 0x88], // 50 'R'
    [0x78, 0x80, 0x80, 0x70, 0x08, 0x08, 0xF0], // 51 'S'
    [0xF8, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20], // 52 'T'
    [0x88, 0x88, 0x88, 0x88, 0x88, 0x88, 0x70], // 53 'U'
    [0x88, 0x88, 0x88, 0x88, 0x88, 0x50, 0x20], // 54 'V'
    [0x88, 0x88, 0x88, 0xA8, 0xA8, 0xD8, 0x88], // 55 'W'
    [0x88, 0x88, 0x50, 0x20, 0x50, 0x88, 0x88], // 56 'X'
    [0x88, 0x88, 0x50, 0x20, 0x20, 0x20, 0x20], // 57 'Y'
    [0xF8, 0x08, 0x10, 0x20, 0x40, 0x80, 0xF8], // 58 'Z'
    [0x38, 0x20, 0x20, 0x20, 0x20, 0x20, 0x38], // 59 '['
    [0x00, 0x80, 0x40, 0x20, 0x10, 0x08, 0x00], // 60 '\\'
    [0xE0, 0x20, 0x20, 0x20, 0x20, 0x20, 0xE0], // 61 ']'
    [0x20, 0x50, 0x88, 0x00, 0x00, 0x00, 0x00], // 62 '^'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF8], // 63 '_'
    [0x40, 0x20, 0x10, 0x00, 0x00, 0x00, 0x00], // 64 '`'
    [0x00, 0x00, 0x70, 0x08, 0x78, 0x88, 0x78], // 65 'a'
    [0x80, 0x80, 0xB0, 0xC8, 0x88, 0x88, 0xF0], // 66 'b'
    [0x00, 0x00, 0x70, 0x80, 0x80, 0x88, 0x70], // 67 'c'
    [0x08, 0x08, 0x68, 0x98, 0x88, 0x88, 0x78], // 68 'd'
    [0x00, 0x00, 0x70, 0x88, 0xF8, 0x80, 0x70], // 69 'e'
    [0x30, 0x48, 0x40, 0xE0, 0x40, 0x40, 0x40], // 70 'f'
    [0x00, 0x00, 0x78, 0x88, 0x78, 0x08, 0x30], // 71 'g'
    [0x80, 0x80, 0xB0, 0xC8, 0x88, 0x88, 0x88], // 72 'h'
    [0x20, 0x00, 0x60, 0x20, 0x20, 0x20, 0x70], // 73 'i'
    [0x10, 0x00, 0x30, 0x10, 0x10, 0x90, 0x60], // 74 'j'
    [0x40, 0x40, 0x48, 0x50, 0x60, 0x50, 0x48], // 75 'k'
    [0x60, 0x20, 0x20, 0x20, 0x20, 0x20, 0x70], // 76 'l'
    [0x00, 0x00, 0xD0, 0xA8, 0xA8, 0x88, 0x88], // 77 'm'
    [0x00, 0x00, 0xB0, 0xC8, 0x88, 0x88, 0x88], // 78 'n'
    [0x00, 0x00, 0x70, 0x88, 0x88, 0x88, 0x70], // 79 'o'
    [0x00, 0x00, 0xF0, 0x88, 0xF0, 0x80, 0x80], // 80 'p'
    [0x00, 0x00, 0x68, 0x98, 0x78, 0x08, 0x08], // 81 'q'
    [0x00, 0x00, 0xB0, 0xC8, 0x80, 0x80, 0x80], // 82 'r'
    [0x00, 0x00, 0x70, 0x80, 0x70, 0x08, 0xF0], // 83 's'
    [0x40, 0x40, 0xE0, 0x40, 0x40, 0x48, 0x30], // 84 't'
    [0x00, 0x00, 0x88, 0x88, 0x88, 0x98, 0x68], // 85 'u'
    [0x00, 0x00, 0x88, 0x88, 0x88, 0x50, 0x20], // 86 'v'
    [0x00, 0x00, 0x88, 0x88, 0xA8, 0xA8, 0x50], // 87 'w'
    [0x00, 0x00, 0x88, 0x50, 0x20, 0x50, 0x88], // 88 'x'
    [0x00, 0x00, 0x88, 0x88, 0x78, 0x08, 0x70], // 89 'y'
    [0x00, 0x00, 0xF8, 0x10, 0x20, 0x40, 0xF8], // 90 'z'
    [0x10, 0x20, 0x20, 0x40, 0x20, 0x20, 0x10], // 91 '{'
    [0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20], // 92 '|'
    [0x40, 0x20, 0x20, 0x10, 0x20, 0x20, 0x40], // 93 '}'
    [0x40, 0xA8, 0x10, 0x00, 0x00, 0x00, 0x00], // 94 '~'
];

/// Convert VFD_FONT row bitmaps (bit7..bit3 = columns 0..4) to the
/// framebuffer's 5-column layout (bit0..bit6 = top-to-bottom rows).
const fn convert_vfd_font(rows: &[[u8; 7]; 95]) -> [[u8; 5]; 95] {
    let mut out = [[0u8; 5]; 95];
    let mut ch = 0;
    while ch < 95 {
        let mut col = 0;
        while col < 5 {
            let mask = 0x80u8 >> col;
            let mut row = 0;
            while row < 7 {
                if rows[ch][row] & mask != 0 {
                    out[ch][col] |= 1 << row;
                }
                row += 1;
            }
            col += 1;
        }
        ch += 1;
    }
    out
}

const ASCII_FONT: [[u8; 5]; 95] = convert_vfd_font(&VFD_FONT);

fn glyph(ch: char) -> [u8; 5] {
    let code = ch as u32;
    if (0x20..=0x7E).contains(&code) {
        ASCII_FONT[(code - 0x20) as usize]
    } else {
        ASCII_FONT[('?' as u32 - 0x20) as usize]
    }
}

#[cfg(test)]
mod font_tests {
    use super::*;

    #[test]
    fn vfd_font_covers_printable_ascii_including_amp_and_equal() {
        for code in 0x20u32..=0x7E {
            let ch = char::from_u32(code).unwrap();
            let cols = glyph(ch);
            if code != 0x20 {
                assert!(cols.iter().any(|b| *b != 0), "blank glyph for {ch:?}");
            }
        }
        assert_ne!(glyph('&'), glyph('?'));
        assert_ne!(glyph('='), glyph('?'));
        let mut frame = Frame::new();
        frame.draw_text(0, 0, "&=[]%", 1);
        assert!(frame.data[0].iter().any(|b| *b != 0));
    }
}
