//! Local LAN service: advertises the gateway over mDNS and serves the small
//! management HTTP API once Wi-Fi has an IPv4 address.
//!
//! The embassy task owns the bus uplink receiver and keeps [`management`]
//! fresh. Network I/O runs on dedicated std threads so a blocking accept or
//! mDNS read never stalls the Zigbee/UI executors.
use crate::drivers::radio::wifi;
use crate::drivers::sys::unix_seconds;
use crate::gateway::command::{self, SubmitError};
use crate::gateway::management::{self, GatewayInfo};
use crate::gateway::{bus, mdns, storage, uplink};
use embassy_time::{Duration, Ticker};
use log::{info, warn};
use serde_json::json;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration as StdDuration;

const HTTP_MAX_REQUEST: usize = 8192;

static COMMAND_SEQUENCE: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::task]
pub async fn local_service_task(info: GatewayInfo) {
    uplink::init(&info);
    management::init_state(info);
    let receiver = bus::uplink_receiver();
    let mut ticker = Ticker::every(Duration::from_millis(100));
    let mut started = false;

    loop {
        while let Ok(event) = receiver.try_receive() {
            management::update(|state| state.apply_event(event));
            uplink::record_event(event);
        }

        let (has_ip, ip) = wifi::status();
        management::update(|state| state.set_network(has_ip, ip));
        bus::set_ip(has_ip.then_some(ip));
        if has_ip && !started {
            started = true;
            let gateway_id = management::gateway_id().unwrap_or_default();
            info!(
                "Local management ready: http://{}.{}.{}.{}:{}/api/v1 (gateway {gateway_id})",
                ip[0],
                ip[1],
                ip[2],
                ip[3],
                management::DEFAULT_HTTP_PORT
            );
            spawn_thread("http", 16 * 1024, run_http);
            spawn_thread("mdns", 8 * 1024, mdns::run_responder);
            spawn_thread("uplink", 16 * 1024, uplink::run_uplink);
        }
        ticker.next().await;
    }
}

fn spawn_thread(name: &str, stack_size: usize, run: fn()) {
    match std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(stack_size)
        .spawn(run)
    {
        Ok(_) => {}
        Err(err) => warn!("Could not start {name} thread: {err}"),
    }
}

fn run_http() {
    let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, management::DEFAULT_HTTP_PORT)) {
        Ok(listener) => listener,
        Err(err) => {
            warn!("HTTP bind :{} failed: {err}", management::DEFAULT_HTTP_PORT);
            return;
        }
    };
    info!(
        "Management HTTP listening on 0.0.0.0:{}",
        management::DEFAULT_HTTP_PORT
    );
    for incoming in listener.incoming() {
        match incoming {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(StdDuration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(StdDuration::from_secs(3)));
                if let Err(err) = handle_connection(&mut stream) {
                    log::debug!("HTTP connection ended: {err}");
                }
            }
            Err(err) => warn!("HTTP accept failed: {err}"),
        }
    }
}

fn handle_connection(stream: &mut TcpStream) -> std::io::Result<()> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    let (head_end, decoded_body) = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > HTTP_MAX_REQUEST {
            return write_json(
                stream,
                413,
                &json!({"error": {"code": "PAYLOAD_TOO_LARGE", "message": "request too large"}}),
            );
        }
        if let Some(position) = find_header_end(&buffer) {
            let body_start = position + 4;
            if is_chunked(&buffer[..position]) {
                match management::decode_chunked_body(&buffer[body_start..]) {
                    management::ChunkedBody::Complete(decoded) => break (position, decoded),
                    management::ChunkedBody::Incomplete => continue,
                    management::ChunkedBody::Invalid => {
                        return write_json(
                            stream,
                            400,
                            &json!({"error": {"code": "INVALID_ARGUMENT", "message": "invalid chunked body"}}),
                        );
                    }
                }
            } else {
                let length = content_length(&buffer[..position]);
                if buffer.len() >= body_start + length {
                    break (position, buffer[body_start..body_start + length].to_vec());
                }
            }
        }
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default();
    let body = decoded_body.as_slice();

    match (method, path) {
        ("GET", "/api/v1/info") => match management::info_json() {
            Some(value) => write_json(stream, 200, &value),
            None => write_json(
                stream,
                503,
                &json!({"error": {"code": "UNAVAILABLE", "message": "gateway state not ready"}}),
            ),
        },
        ("GET", "/api/v1/devices") => match management::devices_json() {
            Some(value) => write_json(stream, 200, &value),
            None => write_json(
                stream,
                503,
                &json!({"error": {"code": "UNAVAILABLE", "message": "gateway state not ready"}}),
            ),
        },
        ("POST", "/api/v1/commands") => handle_command(stream, body),
        ("GET", "/api/v1/rules") => write_json(stream, 200, &storage::rules_status_json()),
        ("PUT", "/api/v1/rules") => handle_put_rules(stream, body),
        ("POST", "/api/v1/zigbee/permit_join") => {
            crate::gateway::zigbee::request_permit_join();
            crate::gateway::bus::set_ui_banner("ZB JOIN OPEN 60S", 4_000);
            write_json(
                stream,
                202,
                &json!({"status": "permit_join_requested", "duration_s": 60}),
            )
        }
        ("OPTIONS", _) => {
            write_response(stream, 204, "text/plain", b"")?;
            Ok(())
        }
        (_, "/api/v1/info" | "/api/v1/devices" | "/api/v1/commands" | "/api/v1/rules" | "/api/v1/zigbee/permit_join") => write_json(
            stream,
            405,
            &json!({"error": {"code": "METHOD_NOT_ALLOWED", "message": "method not allowed"}}),
        ),
        _ => write_json(
            stream,
            404,
            &json!({"error": {"code": "NOT_FOUND", "message": "unknown endpoint"}}),
        ),
    }
}

fn handle_command(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let (mut command, timeout_ms) = match management::parse_lan_command(body) {
        Ok(value) => value,
        Err(management::LanCommandError::InvalidArgument) => {
            return write_json(
                stream,
                400,
                &json!({"error": {"code": "INVALID_ARGUMENT", "message": "invalid JSON body"}}),
            );
        }
        Err(management::LanCommandError::UnsupportedAction) => {
            return write_json(
                stream,
                422,
                &json!({"error": {"code": "UNSUPPORTED_ACTION", "message": "action does not match device protocol"}}),
            );
        }
    };
    let command_id = format!(
        "lan-{}-{}",
        unix_seconds().unwrap_or(0),
        COMMAND_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    command.command_id = command_id.clone();
    match command::submit_local(command, timeout_ms) {
        Ok(()) => write_json(
            stream,
            202,
            &json!({"command_id": command_id, "status": "accepted"}),
        ),
        Err(SubmitError::Invalid) => write_json(
            stream,
            400,
            &json!({"error": {"code": "INVALID_ARGUMENT", "message": "invalid command"}}),
        ),
        Err(SubmitError::Conflict) => write_json(
            stream,
            409,
            &json!({"error": {"code": "IDEMPOTENCY_CONFLICT", "message": "command id conflict"}}),
        ),
        Err(SubmitError::Full) => write_json(
            stream,
            503,
            &json!({"error": {"code": "UNAVAILABLE", "message": "command journal is full"}}),
        ),
        Err(SubmitError::StorageUnavailable) => write_json(
            stream,
            503,
            &json!({"error": {"code": "UNAVAILABLE", "message": "command storage unavailable"}}),
        ),
    }
}

fn handle_put_rules(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    if !body.starts_with(crate::gateway::rules::tgc::MAGIC) {
        return write_json(
            stream,
            400,
            &json!({"error": {"code": "INVALID_ARGUMENT", "message": "rules body must be a tgc-v1 binary artifact"}}),
        );
    }
    match storage::update_rules_tgc(body.to_vec(), false) {
        Ok(result) => write_json(
            stream,
            200,
            &json!({
                "status": "ok",
                "format": "tgc-v1",
                "persisted": result.persisted,
                "rule_count": result.rule_count,
                "warning": result.warning,
            }),
        ),
        Err(storage::UpdateError::InvalidRules(message)) => write_json(
            stream,
            400,
            &json!({"error": {"code": "INVALID_ARGUMENT", "message": message}}),
        ),
        Err(storage::UpdateError::Busy) => write_json(
            stream,
            409,
            &json!({"error": {"code": "BUSY", "message": "another rules update is in progress"}}),
        ),
        Err(storage::UpdateError::StorageUnavailable) => write_json(
            stream,
            503,
            &json!({"error": {"code": "STORAGE_UNAVAILABLE", "message": "SD card is not mounted"}}),
        ),
        Err(storage::UpdateError::Storage(message)) => write_json(
            stream,
            503,
            &json!({"error": {"code": "STORAGE_ERROR", "message": message}}),
        ),
        Err(storage::UpdateError::Timeout) => write_json(
            stream,
            503,
            &json!({"error": {"code": "UNAVAILABLE", "message": "rules service timed out"}}),
        ),
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn is_chunked(headers: &[u8]) -> bool {
    let text = String::from_utf8_lossy(headers);
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            return true;
        }
    }
    false
}

fn content_length(headers: &[u8]) -> usize {
    let text = String::from_utf8_lossy(headers);
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    value: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json; charset=utf-8", &body)
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    if status != 204 {
        stream.write_all(body)?;
    }
    stream.flush()
}
