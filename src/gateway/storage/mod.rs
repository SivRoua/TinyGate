//! Single-owner SD card runtime service: local TCA rules (4.1) + offline
//! telemetry spool & `replayed: true` replay bridge (4.2).
//!
//! One embassy task (`rules_service_task`) exclusively owns the mounted
//! [`SdCard`] handle, `/sdcard/rules.tgc`, and `/sdcard/offline.jsonl`.
//! Both the HTTP thread and the MQTT uplink thread interact strictly through
//! bounded queues/slots with zero concurrent FatFs access.
pub mod files;
pub mod spool;

use crate::drivers::board::sdcard::{CardInfo, SdCard};
use crate::gateway::bus;
use crate::gateway::command::{self, Command, SubmitError};
use crate::gateway::rules::tgc::{self, MAX_TGC_BYTES};
use crate::gateway::rules::{RULE_COMMAND_TIMEOUT_MS, RuleEngine, RuleSet, RuleStatus};
use embassy_time::{Duration, Instant, Ticker};
use log::{info, warn};
use serde_json::{Value as JsonValue, json};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration as StdDuration;

const UPDATE_WAIT_TIMEOUT: StdDuration = StdDuration::from_secs(3);
const SPOOL_RPC_TIMEOUT: StdDuration = StdDuration::from_secs(2);
const SPOOL_INBOUND_CAPACITY: usize = 16;

#[derive(Clone, Debug)]
struct RulesSnapshot {
    sd_mounted: bool,
    sd_info: Option<CardInfo>,
    sd_error: Option<String>,
    source: &'static str,
    version: u32,
    total_fired: u32,
    rules: Vec<RuleStatus>,
    raw_tgc: Vec<u8>,
    offline_pending_bytes: u64,
    offline_total_bytes: u64,
    offline_pos_bytes: u64,
    offline_spooled: u32,
    offline_replayed: u32,
    offline_dropped: u32,
    offline_last_error: Option<String>,
}

impl Default for RulesSnapshot {
    fn default() -> Self {
        Self {
            sd_mounted: false,
            sd_info: None,
            sd_error: None,
            source: "none",
            version: 1,
            total_fired: 0,
            rules: Vec::new(),
            raw_tgc: Vec::new(),
            offline_pending_bytes: 0,
            offline_total_bytes: 0,
            offline_pos_bytes: 0,
            offline_spooled: 0,
            offline_replayed: 0,
            offline_dropped: 0,
            offline_last_error: None,
        }
    }
}

struct PendingUpdate {
    raw_tgc: Vec<u8>,
    ruleset: RuleSet,
    require_persisted: bool,
    reply: mpsc::SyncSender<Result<UpdateResult, UpdateError>>,
}

enum SpoolRpc {
    Peek(mpsc::SyncSender<Option<(Vec<u8>, u64)>>),
    Ack(u64, mpsc::SyncSender<bool>),
    PowerLossFlush(mpsc::SyncSender<bool>),
}

#[derive(Clone, Debug)]
pub struct UpdateResult {
    pub persisted: bool,
    pub rule_count: usize,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesStateInfo {
    pub tgc: Vec<u8>,
    pub rule_count: usize,
    pub persisted: bool,
}

#[derive(Clone, Debug)]
pub enum UpdateError {
    InvalidRules(String),
    Busy,
    StorageUnavailable,
    Storage(String),
    Timeout,
}

static SNAPSHOT: Mutex<Option<RulesSnapshot>> = Mutex::new(None);
static PENDING_UPDATE: Mutex<Option<PendingUpdate>> = Mutex::new(None);
static SPOOL_INBOUND: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static PENDING_SPOOL_RPC: Mutex<Option<SpoolRpc>> = Mutex::new(None);
static SD_MOUNTED: AtomicBool = AtomicBool::new(false);
static HAS_OFFLINE_EVENTS: AtomicBool = AtomicBool::new(false);
static RULE_CMD_SEQ: AtomicU32 = AtomicU32::new(0);
static OFFLINE_SPOOLED: AtomicU32 = AtomicU32::new(0);
static OFFLINE_REPLAYED: AtomicU32 = AtomicU32::new(0);
static OFFLINE_DROPPED: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::task]
pub async fn rules_service_task(boot_counter: u32) {
    let mut sdcard = match SdCard::mount() {
        Ok(card) => {
            let info = card.info();
            SD_MOUNTED.store(true, Ordering::Release);
            info!(
                "SD card mounted at {}: {} MiB (sector {} B, SPI {} kHz)",
                card.path(),
                info.capacity_bytes / (1024 * 1024),
                info.sector_size_bytes,
                info.clock_khz
            );
            Ok(card)
        }
        Err(err) => {
            SD_MOUNTED.store(false, Ordering::Release);
            warn!("SD card unavailable (degraded to 0 persisted rules): {err:#}");
            Err(format!("{err:#}"))
        }
    };

    let mut offline_last_error: Option<String> = None;
    let mut offline_stats = if let Ok(card) = &sdcard {
        let stats = spool::inspect(Path::new(card.path()));
        HAS_OFFLINE_EVENTS.store(stats.pending_bytes > 0, Ordering::Release);
        if stats.pending_bytes > 0 {
            info!(
                "Offline spool ready on {}: {} pending byte(s) to replay",
                card.path(),
                stats.pending_bytes
            );
        }
        stats
    } else {
        HAS_OFFLINE_EVENTS.store(false, Ordering::Release);
        spool::SpoolStats::default()
    };

    let (mut engine, mut raw_tgc, mut source) = load_initial_rules(&sdcard);
    publish_snapshot(
        &sdcard,
        &engine,
        &raw_tgc,
        source,
        offline_stats,
        &offline_last_error,
    );

    let receiver = bus::rules_receiver();
    let mut ticker = Ticker::every(Duration::from_millis(50));
    let mut ack_ticks: u8 = 0;

    loop {
        ack_ticks = ack_ticks.wrapping_add(1);
        if ack_ticks % 20 == 0 {
            let _ = command::acknowledge_local_results();
        }
        let now_ms = Instant::now().as_millis();
        let mut changed = false;

        // 1. Evaluate local TCA rules on incoming bus events.
        while let Ok(event) = receiver.try_receive() {
            let actions = engine.on_event(event, now_ms);
            for fired in actions {
                changed = true;
                let seq = RULE_CMD_SEQ.fetch_add(1, Ordering::Relaxed);
                let command_id = format!("rule-{boot_counter}-{seq}");
                let cmd = Command {
                    command_id: command_id.clone(),
                    device: fired.device,
                    endpoint: fired.endpoint,
                    action: fired.action,
                    expires_at_ms: None,
                };
                match command::submit_local(cmd, RULE_COMMAND_TIMEOUT_MS) {
                    Ok(()) => info!(
                        "Rule `{}` fired: {} ep {} -> {:?}",
                        fired.rule_id, fired.device, fired.endpoint, fired.action
                    ),
                    Err(SubmitError::Full) => warn!(
                        "Rule `{}` skipped (command journal full for {})",
                        fired.rule_id, fired.device
                    ),
                    Err(err) => warn!(
                        "Rule `{}` command `{command_id}` rejected: {err:?}",
                        fired.rule_id
                    ),
                }
            }
        }

        // 2. Drain offline telemetry spool writes queued while MQTT was disconnected.
        for _ in 0..4 {
            let Some(payload) = pop_spool_inbound() else {
                break;
            };
            if let Ok(card) = &sdcard {
                let dir = Path::new(card.path());
                match spool::append_event(dir, &payload) {
                    Ok(true) => {
                        OFFLINE_SPOOLED.fetch_add(1, Ordering::Relaxed);
                        offline_last_error = None;
                        offline_stats = spool::inspect(dir);
                        HAS_OFFLINE_EVENTS
                            .store(offline_stats.pending_bytes > 0, Ordering::Release);
                        changed = true;
                    }
                    Ok(false) => {
                        let dropped = OFFLINE_DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
                        if dropped == 1 || dropped.is_multiple_of(16) {
                            warn!(
                                "Offline SD spool quota ({} B) full; dropped event (total dropped {dropped})",
                                spool::MAX_SPOOL_BYTES
                            );
                        }
                        changed = true;
                    }
                    Err(err) => {
                        OFFLINE_DROPPED.fetch_add(1, Ordering::Relaxed);
                        offline_last_error = Some(format!("{err:#}"));
                        warn!("Offline SD spool append failed: {err:#}");
                        changed = true;
                    }
                }
            } else {
                OFFLINE_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }

        // 3. Service single-owner replay peek/ack RPCs from the MQTT uplink thread.
        if let Some(rpc) = take_spool_rpc() {
            match rpc {
                SpoolRpc::Peek(reply) => {
                    let next = if let Ok(card) = &sdcard {
                        let dir = Path::new(card.path());
                        match spool::peek_next(dir) {
                            Ok(Some(item)) => Some(item),
                            Ok(None) => {
                                offline_stats = spool::inspect(dir);
                                HAS_OFFLINE_EVENTS.store(false, Ordering::Release);
                                changed = true;
                                None
                            }
                            Err(err) => {
                                offline_last_error = Some(format!("peek: {err:#}"));
                                warn!("Offline SD spool peek failed: {err:#}");
                                changed = true;
                                None
                            }
                        }
                    } else {
                        HAS_OFFLINE_EVENTS.store(false, Ordering::Release);
                        None
                    };
                    let _ = reply.try_send(next);
                }
                SpoolRpc::Ack(next_offset, reply) => {
                    let ok = if let Ok(card) = &sdcard {
                        let dir = Path::new(card.path());
                        match spool::ack_offset(dir, next_offset) {
                            Ok(()) => {
                                OFFLINE_REPLAYED.fetch_add(1, Ordering::Relaxed);
                                offline_stats = spool::inspect(dir);
                                HAS_OFFLINE_EVENTS
                                    .store(offline_stats.pending_bytes > 0, Ordering::Release);
                                if offline_stats.pending_bytes == 0 {
                                    info!("Offline SD spool drained and compacted");
                                }
                                changed = true;
                                true
                            }
                            Err(err) => {
                                offline_last_error = Some(format!("ack: {err:#}"));
                                warn!("Offline SD spool ack failed: {err:#}");
                                changed = true;
                                false
                            }
                        }
                    } else {
                        false
                    };
                    let _ = reply.try_send(ok);
                }
                SpoolRpc::PowerLossFlush(reply) => {
                    // Drain all queued offline events, sync, and cleanly unmount SdCard.
                    if let Ok(card) = &sdcard {
                        let dir = Path::new(card.path());
                        while let Some(payload) = pop_spool_inbound() {
                            match spool::append_event(dir, &payload) {
                                Ok(true) => {
                                    OFFLINE_SPOOLED.fetch_add(1, Ordering::Relaxed);
                                }
                                Ok(false) | Err(_) => {
                                    OFFLINE_DROPPED.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        offline_stats = spool::inspect(dir);
                    }
                    let old_card =
                        std::mem::replace(&mut sdcard, Err("unmounted for power loss".to_string()));
                    if let Ok(card) = old_card {
                        SD_MOUNTED.store(false, Ordering::Release);
                        HAS_OFFLINE_EVENTS.store(false, Ordering::Release);
                        match card.unmount() {
                            Ok(()) => info!("SD card cleanly unmounted for power-loss shutdown"),
                            Err(err) => warn!("SD card emergency unmount failed: {err:#}"),
                        }
                    }
                    changed = true;
                    let _ = reply.try_send(true);
                }
            }
        }

        // 4. Service LAN / MQTT rules hot-reload requests.
        if let Some(update) = take_pending_update() {
            let outcome = apply_update(
                &mut sdcard,
                &mut engine,
                &mut raw_tgc,
                &mut source,
                update.raw_tgc,
                update.ruleset,
                update.require_persisted,
            );
            let _ = update.reply.try_send(outcome);
            changed = true;
        }

        if changed {
            publish_snapshot(
                &sdcard,
                &engine,
                &raw_tgc,
                source,
                offline_stats,
                &offline_last_error,
            );
        }
        ticker.next().await;
    }
}

/// Non-blocking handoff from `uplink::record_event` when MQTT is disconnected.
/// Returns `true` if accepted into the bounded SD spool queue.
pub fn spool_offline_event(payload: Vec<u8>) -> bool {
    if !SD_MOUNTED.load(Ordering::Acquire) {
        return false;
    }
    let Ok(mut queue) = SPOOL_INBOUND.lock() else {
        return false;
    };
    if queue.len() >= SPOOL_INBOUND_CAPACITY {
        OFFLINE_DROPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    queue.push_back(payload);
    true
}

/// Fast lock-free check used by the uplink loop to avoid unnecessary RPCs.
pub fn has_offline_events() -> bool {
    SD_MOUNTED.load(Ordering::Acquire) && HAS_OFFLINE_EVENTS.load(Ordering::Acquire)
}

/// Ask the single SD owner task for the next offline event to publish.
pub fn peek_offline_event() -> Option<(Vec<u8>, u64)> {
    if !has_offline_events() {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let Ok(mut guard) = PENDING_SPOOL_RPC.lock() else {
            return None;
        };
        if guard.is_some() {
            return None;
        }
        *guard = Some(SpoolRpc::Peek(tx));
    }
    rx.recv_timeout(SPOOL_RPC_TIMEOUT).ok().flatten()
}

/// Confirm that the replayed event up to `next_offset` received MQTT QoS 1 PUBACK.
pub fn ack_offline_event(next_offset: u64) -> bool {
    if !SD_MOUNTED.load(Ordering::Acquire) {
        return false;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let Ok(mut guard) = PENDING_SPOOL_RPC.lock() else {
            return false;
        };
        if guard.is_some() {
            return false;
        }
        *guard = Some(SpoolRpc::Ack(next_offset, tx));
    }
    rx.recv_timeout(SPOOL_RPC_TIMEOUT).unwrap_or(false)
}

fn pop_spool_inbound() -> Option<Vec<u8>> {
    SPOOL_INBOUND.lock().ok()?.pop_front()
}

fn take_spool_rpc() -> Option<SpoolRpc> {
    PENDING_SPOOL_RPC.lock().ok()?.take()
}

fn load_initial_rules(sdcard: &Result<SdCard, String>) -> (RuleEngine, Vec<u8>, &'static str) {
    let Ok(card) = sdcard else {
        return (RuleEngine::empty(), Vec::new(), "none");
    };
    match files::load_rules_file(Path::new(card.path())) {
        Ok(Some(bytes)) => match tgc::decode_ruleset(&bytes) {
            Ok(ruleset) => {
                info!(
                    "Loaded {} local rule(s) from {}/{} ({} bytes)",
                    ruleset.rules.len(),
                    card.path(),
                    files::RULES_FILE,
                    bytes.len()
                );
                (RuleEngine::new(ruleset), bytes, "sdcard")
            }
            Err(err) => {
                warn!("Invalid {}/{}: {err}", card.path(), files::RULES_FILE);
                (RuleEngine::empty(), Vec::new(), "sdcard_invalid")
            }
        },
        Ok(None) => {
            info!(
                "No {}/{} found; rule engine running with 0 rules",
                card.path(),
                files::RULES_FILE
            );
            (RuleEngine::empty(), Vec::new(), "sdcard_empty")
        }
        Err(err) => {
            warn!(
                "Failed reading {}/{}: {err:#}",
                card.path(),
                files::RULES_FILE
            );
            (RuleEngine::empty(), Vec::new(), "sdcard_error")
        }
    }
}

fn apply_update(
    sdcard: &mut Result<SdCard, String>,
    engine: &mut RuleEngine,
    raw_tgc: &mut Vec<u8>,
    source: &mut &'static str,
    new_tgc: Vec<u8>,
    ruleset: RuleSet,
    require_persisted: bool,
) -> Result<UpdateResult, UpdateError> {
    let count = ruleset.rules.len();
    match sdcard {
        Ok(card) => {
            if let Err(err) = files::write_rules_verified(Path::new(card.path()), &new_tgc) {
                warn!("Persisting {} failed: {err:#}", files::RULES_FILE);
                return Err(UpdateError::Storage(format!("{err:#}")));
            }
            engine.reload(ruleset);
            *raw_tgc = new_tgc;
            *source = "sdcard";
            info!(
                "Persisted and reloaded {count} local rule(s) from {}/{} ({} bytes)",
                card.path(),
                files::RULES_FILE,
                raw_tgc.len()
            );
            Ok(UpdateResult {
                persisted: true,
                rule_count: count,
                warning: None,
            })
        }
        Err(_) if require_persisted => {
            warn!("Rules update rejected: SD card not mounted");
            Err(UpdateError::StorageUnavailable)
        }
        Err(_) => {
            engine.reload(ruleset);
            *raw_tgc = new_tgc;
            *source = "memory";
            warn!("SD card not mounted; loaded {count} rule(s) in memory only");
            Ok(UpdateResult {
                persisted: false,
                rule_count: count,
                warning: Some("SD card not mounted; rules loaded in memory only".to_string()),
            })
        }
    }
}

fn take_pending_update() -> Option<PendingUpdate> {
    PENDING_UPDATE.lock().ok()?.take()
}

fn publish_snapshot(
    sdcard: &Result<SdCard, String>,
    engine: &RuleEngine,
    raw_tgc: &[u8],
    source: &'static str,
    offline_stats: spool::SpoolStats,
    offline_last_error: &Option<String>,
) {
    let snap = RulesSnapshot {
        sd_mounted: sdcard.is_ok(),
        sd_info: sdcard.as_ref().ok().map(SdCard::info),
        sd_error: sdcard.as_ref().err().cloned(),
        source,
        version: engine.version(),
        total_fired: engine.total_fired(),
        rules: engine.statuses(),
        raw_tgc: raw_tgc.to_vec(),
        offline_pending_bytes: offline_stats.pending_bytes,
        offline_total_bytes: offline_stats.total_bytes,
        offline_pos_bytes: offline_stats.pos_bytes,
        offline_spooled: OFFLINE_SPOOLED.load(Ordering::Relaxed),
        offline_replayed: OFFLINE_REPLAYED.load(Ordering::Relaxed),
        offline_dropped: OFFLINE_DROPPED.load(Ordering::Relaxed),
        offline_last_error: offline_last_error.clone(),
    };
    let sd_mib = snap
        .sd_info
        .map(|i| (i.capacity_bytes / (1024 * 1024)) as u32)
        .unwrap_or(0);
    bus::set_storage_ui(
        snap.sd_mounted,
        sd_mib,
        snap.rules.len().min(u8::MAX as usize) as u8,
        snap.total_fired,
        snap.offline_pending_bytes.min(u32::MAX as u64) as u32,
        snap.offline_replayed,
        snap.offline_dropped,
    );
    if let Ok(mut guard) = SNAPSHOT.lock() {
        *guard = Some(snap);
    }
}

/// Emergency power-loss hook: ask the single SD owner task to flush pending
/// offline spool items and unmount `/sdcard` before releasing `PWR_HOLD`.
pub fn flush_and_unmount_for_power_loss() {
    if !SD_MOUNTED.load(Ordering::Acquire) {
        return;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let Ok(mut guard) = PENDING_SPOOL_RPC.lock() else {
            return;
        };
        *guard = Some(SpoolRpc::PowerLossFlush(tx));
    }
    let _ = rx.recv_timeout(StdDuration::from_millis(800));
}

/// Current persisted rules state for idempotent remote updates.
pub fn current_rules_state() -> Option<RulesStateInfo> {
    let snap = SNAPSHOT.lock().ok()?.clone()?;
    Some(RulesStateInfo {
        tgc: snap.raw_tgc,
        rule_count: snap.rules.len(),
        persisted: snap.source == "sdcard",
    })
}

/// Snapshot JSON served by `GET /api/v1/rules`.
pub fn rules_status_json() -> JsonValue {
    let snap = SNAPSHOT
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default();
    let rules_json: Vec<JsonValue> = snap
        .rules
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "enabled": r.enabled,
                "expression": r.expression,
                "action_device": r.action_device,
                "action_endpoint": r.action_endpoint,
                "action": r.action_name,
                "armed": r.armed,
                "fire_count": r.fire_count,
            })
        })
        .collect();
    json!({
        "format": "tgc-v1",
        "max_tgc_bytes": MAX_TGC_BYTES,
        "tgc_size": snap.raw_tgc.len(),
        "sd_mounted": snap.sd_mounted,
        "sd_capacity_bytes": snap.sd_info.map(|i| i.capacity_bytes),
        "sd_sector_size_bytes": snap.sd_info.map(|i| i.sector_size_bytes),
        "sd_clock_khz": snap.sd_info.map(|i| i.clock_khz),
        "sd_error": snap.sd_error,
        "source": snap.source,
        "version": snap.version,
        "rule_count": snap.rules.len(),
        "total_fired": snap.total_fired,
        "rules_dropped": bus::rules_dropped(),
        "offline_spool": {
            "pending_bytes": snap.offline_pending_bytes,
            "total_bytes": snap.offline_total_bytes,
            "pos_bytes": snap.offline_pos_bytes,
            "max_bytes": spool::MAX_SPOOL_BYTES,
            "spooled": snap.offline_spooled,
            "replayed": snap.offline_replayed,
            "dropped": snap.offline_dropped,
            "last_error": snap.offline_last_error,
        },
        "rules": rules_json,
        "rules_tgc_base64": tgc::base64_encode(&snap.raw_tgc),
    })
}

fn submit_update(
    raw_tgc: Vec<u8>,
    ruleset: RuleSet,
    require_persisted: bool,
) -> Result<UpdateResult, UpdateError> {
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let mut guard = PENDING_UPDATE
            .lock()
            .map_err(|_| UpdateError::Storage("rules update lock poisoned".to_string()))?;
        if guard.is_some() {
            return Err(UpdateError::Busy);
        }
        *guard = Some(PendingUpdate {
            raw_tgc,
            ruleset,
            require_persisted,
            reply: tx,
        });
    }
    rx.recv_timeout(UPDATE_WAIT_TIMEOUT)
        .map_err(|_| UpdateError::Timeout)?
}

/// Validate a precompiled `.tgc` artifact and submit it to the single SD owner
/// task. `require_persisted` is true for remote MQTT updates.
pub fn update_rules_tgc(
    raw_tgc: Vec<u8>,
    require_persisted: bool,
) -> Result<UpdateResult, UpdateError> {
    let ruleset = tgc::decode_ruleset(&raw_tgc)
        .map_err(|err| UpdateError::InvalidRules(format!("invalid tgc: {err}")))?;
    submit_update(raw_tgc, ruleset, require_persisted)
}
