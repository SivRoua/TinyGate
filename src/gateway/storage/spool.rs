//! Bounded persistent offline telemetry spool on `/sdcard` (M4 stage 4.2).
//!
//! Layout:
//! - `offline.jsonl`: append-only NDJSON lines (each line is one MQTT v1 event
//!   payload rewritten with `"replayed": true`).
//! - `offline.pos`: ASCII decimal byte offset of already-confirmed (`PUBACK`)
//!   events.
//!
//! Once `offline.pos >= len(offline.jsonl)`, both files are removed (compacted).
//! Appends verify file growth after `sync_all()` to catch ACMD22 short writes,
//! and reads skip any truncated/invalid trailing line safely.
use anyhow::{Context, Result, bail};
use serde_json::Value as JsonValue;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const SPOOL_FILE: &str = "offline.ndj";
pub const POS_FILE: &str = "offline.pos";
/// Hard cap on disk usage for offline telemetry (~400-500 events).
pub const MAX_SPOOL_BYTES: u64 = 128 * 1024;
/// Upper bound per single event JSON line.
pub const MAX_LINE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpoolStats {
    pub pending_bytes: u64,
    pub total_bytes: u64,
    pub pos_bytes: u64,
}

/// Rewrite an event JSON payload with `"replayed": true` as a compact single line.
pub fn mark_replayed_line(raw_json: &[u8]) -> Option<Vec<u8>> {
    let mut value: JsonValue = serde_json::from_slice(raw_json).ok()?;
    let obj = value.as_object_mut()?;
    obj.insert("replayed".to_string(), JsonValue::Bool(true));
    let mut encoded = serde_json::to_vec(&value).ok()?;
    if encoded.len() > MAX_LINE_BYTES || encoded.contains(&b'\n') {
        return None;
    }
    encoded.push(b'\n');
    Some(encoded)
}

/// Inspect current pending/total bytes on disk without mutating files.
pub fn inspect(dir: &Path) -> SpoolStats {
    let data_path = dir.join(SPOOL_FILE);
    let total_bytes = fs::metadata(&data_path).map(|m| m.len()).unwrap_or(0);
    if total_bytes == 0 {
        return SpoolStats::default();
    }
    let pos_bytes = read_pos(dir).min(total_bytes);
    SpoolStats {
        pending_bytes: total_bytes.saturating_sub(pos_bytes),
        total_bytes,
        pos_bytes,
    }
}

/// Append one event (marked `replayed: true`) to `offline.jsonl`.
/// Returns `Ok(true)` if persisted, `Ok(false)` if rejected because the bounded
/// spool quota (`MAX_SPOOL_BYTES`) is full.
pub fn append_event(dir: &Path, raw_json: &[u8]) -> Result<bool> {
    let Some(line) = mark_replayed_line(raw_json) else {
        bail!("invalid or oversized event JSON for offline spool");
    };
    let data_path = dir.join(SPOOL_FILE);
    let raw_len = fs::metadata(&data_path).map(|m| m.len()).unwrap_or(0);
    let pos = read_pos(dir);
    // If file does not exist or all existing bytes are already acked (or pos is stale),
    // start cleanly at byte 0 so newly appended events are always immediately pending.
    let reset_fresh = raw_len == 0 || pos >= raw_len;
    let before_len = if reset_fresh { 0 } else { raw_len };
    if before_len.saturating_add(line.len() as u64) > MAX_SPOOL_BYTES {
        return Ok(false);
    }

    {
        let mut file = if !reset_fresh {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&data_path)
                .with_context(|| format!("open {}", data_path.display()))?;
            f.seek(SeekFrom::End(0))
                .with_context(|| format!("seek end {}", data_path.display()))?;
            f
        } else {
            let _ = fs::remove_file(dir.join(POS_FILE));
            let _ = fs::remove_file(&data_path);
            File::create(&data_path)
                .with_context(|| format!("create {}", data_path.display()))?
        };
        file.write_all(&line)
            .with_context(|| format!("append {}", data_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", data_path.display()))?;
    }

    // Read-back verification of appended tail to detect ACMD22 silent short writes.
    let after_len = fs::metadata(&data_path)
        .with_context(|| format!("stat {}", data_path.display()))?
        .len();
    let expected_len = before_len.saturating_add(line.len() as u64);
    if after_len < expected_len {
        bail!(
            "SD append short write on {} (expected >= {}, actual {})",
            data_path.display(),
            expected_len,
            after_len
        );
    }
    let mut file = File::open(&data_path)
        .with_context(|| format!("reopen {}", data_path.display()))?;
    file.seek(SeekFrom::Start(before_len))
        .with_context(|| format!("seek {}", data_path.display()))?;
    let mut verify = vec![0u8; line.len()];
    file.read_exact(&mut verify)
        .with_context(|| format!("verify tail {}", data_path.display()))?;
    if verify != line {
        bail!("SD read-back mismatch on {}", data_path.display());
    }
    Ok(true)
}

/// Peek the next valid JSON event starting at `offline.pos`.
/// Returns `Ok(Some((json_bytes_without_newline, next_offset)))`.
/// Automatically compacts and returns `Ok(None)` if only EOF or corrupt tail remains.
pub fn peek_next(dir: &Path) -> Result<Option<(Vec<u8>, u64)>> {
    let data_path = dir.join(SPOOL_FILE);
    let total_len = match fs::metadata(&data_path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = fs::remove_file(dir.join(POS_FILE));
            return Ok(None);
        }
        Err(err) => return Err(err).with_context(|| format!("stat {}", data_path.display())),
    };

    let mut pos = read_pos(dir);
    if pos >= total_len {
        compact(dir);
        return Ok(None);
    }

    // Scope the file handle so FatFs closes `offline.ndj` BEFORE `compact()` unlinks it.
    let found = {
        let file =
            File::open(&data_path).with_context(|| format!("open {}", data_path.display()))?;
        let mut reader = BufReader::with_capacity(512, file);
        reader
            .seek(SeekFrom::Start(pos))
            .with_context(|| format!("seek {}", data_path.display()))?;

        let mut line = Vec::with_capacity(256);
        let mut result = None;
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .with_context(|| format!("read {}", data_path.display()))?;
            if read == 0 {
                break;
            }
            let next_pos = pos.saturating_add(read as u64);
            let trimmed = trim_line(&line);
            if !trimmed.is_empty()
                && trimmed.len() <= MAX_LINE_BYTES
                && serde_json::from_slice::<JsonValue>(trimmed).is_ok()
            {
                result = Some((trimmed.to_vec(), next_pos));
                break;
            }
            let preview = String::from_utf8_lossy(&trimmed[..trimmed.len().min(48)]);
            log::warn!(
                "Skipping corrupt offline spool line at {pos}..{next_pos} (len={} preview={preview:?})",
                trimmed.len()
            );
            pos = next_pos;
            if pos >= total_len {
                break;
            }
        }
        result
    };
    if found.is_none() {
        compact(dir);
    }
    Ok(found)
}

/// Advance the confirmed offset after MQTT QoS 1 PUBACK. Compacts when drained.
pub fn ack_offset(dir: &Path, next_offset: u64) -> Result<()> {
    let data_path = dir.join(SPOOL_FILE);
    let total_len = fs::metadata(&data_path).map(|m| m.len()).unwrap_or(0);
    if next_offset >= total_len {
        compact(dir);
        return Ok(());
    }
    let pos_path = dir.join(POS_FILE);
    // Unlink before create so ESP-IDF FatFs never appends onto a prior offset string.
    let _ = fs::remove_file(&pos_path);
    let mut file = File::create(&pos_path)
        .with_context(|| format!("create {}", pos_path.display()))?;
    write!(file, "{next_offset}")
        .with_context(|| format!("write {}", pos_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", pos_path.display()))?;
    Ok(())
}

fn read_pos(dir: &Path) -> u64 {
    let pos_path = dir.join(POS_FILE);
    fs::read_to_string(pos_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn compact(dir: &Path) {
    let data = dir.join(SPOOL_FILE);
    if data.exists()
        && let Err(err) = fs::remove_file(&data)
    {
        log::warn!("Failed removing {}: {err}", data.display());
    }
    let pos = dir.join(POS_FILE);
    if pos.exists()
        && let Err(err) = fs::remove_file(&pos)
    {
        log::warn!("Failed removing {}: {err}", pos.display());
        if let Ok(mut f) = File::create(&pos) {
            let _ = f.write_all(b"0");
            let _ = f.sync_all();
        }
    }
}

fn trim_line(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[..end]
}
