//! Verified file load/store helpers for `/sdcard/rules.tgc`.
//!
//! Writes go through `rules.tmp` -> flush + sync -> close -> read-back verify
//! -> backup-preserving replace, mitigating `docs/tf-card-driver.md` P0
//! ACMD22 silent multi-block write errors and interrupted swaps.
use crate::gateway::rules::tgc::MAX_TGC_BYTES;
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

pub const RULES_FILE: &str = "rules.tgc";
const RULES_TMP: &str = "rules.tmp";
const RULES_BAK: &str = "rules.bak";

/// Load `rules.tgc` from `dir`, falling back to `rules.bak` if an earlier swap
/// was interrupted before the new file landed.
pub fn load_rules_file(dir: &Path) -> Result<Option<Vec<u8>>> {
    let main = dir.join(RULES_FILE);
    let backup = dir.join(RULES_BAK);
    let path = if main.is_file() {
        main
    } else if backup.is_file() {
        log::warn!("Recovering {} from {}", main.display(), backup.display());
        backup
    } else {
        return Ok(None);
    };

    let meta = fs::metadata(&path).with_context(|| format!("stat {}", path.display()))?;
    if meta.len() as usize > MAX_TGC_BYTES {
        bail!(
            "{} is {} bytes (max {})",
            path.display(),
            meta.len(),
            MAX_TGC_BYTES
        );
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(&path)
        .with_context(|| format!("open {}", path.display()))?
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(Some(bytes))
}

/// Write `content` to `rules.tgc` with read-back verification before replacing
/// any existing file.
pub fn write_rules_verified(dir: &Path, content: &[u8]) -> Result<()> {
    if content.len() > MAX_TGC_BYTES {
        bail!(
            "compiled rules {} bytes exceeds {} byte limit",
            content.len(),
            MAX_TGC_BYTES
        );
    }

    let tmp = dir.join(RULES_TMP);
    let main = dir.join(RULES_FILE);
    let bak = dir.join(RULES_BAK);

    // 1. Write and sync temporary file, then drop handle before read-back.
    {
        let _ = fs::remove_file(&tmp);
        let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(content)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }

    // 2. Read back and verify exact bytes (guards against ACMD22 silent write truncation).
    let mut verified = Vec::with_capacity(content.len());
    File::open(&tmp)
        .with_context(|| format!("reopen {}", tmp.display()))?
        .read_to_end(&mut verified)
        .with_context(|| format!("verify read {}", tmp.display()))?;
    if verified != content {
        let _ = fs::remove_file(&tmp);
        bail!(
            "SD read-back mismatch for {} (wrote {}, read {})",
            tmp.display(),
            content.len(),
            verified.len()
        );
    }

    // 3. FatFs rename does not overwrite existing files, so rotate via rules.bak.
    if bak.exists() {
        let _ = fs::remove_file(&bak);
    }
    let had_main = main.exists();
    if had_main {
        fs::rename(&main, &bak).with_context(|| format!("backup {}", main.display()))?;
    }
    if let Err(err) = fs::rename(&tmp, &main) {
        if had_main {
            let _ = fs::rename(&bak, &main);
        }
        return Err(err).with_context(|| format!("install {}", main.display()));
    }
    if had_main {
        let _ = fs::remove_file(&bak);
    }
    Ok(())
}
