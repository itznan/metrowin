use crate::error::{MetroError, MetroResult};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub fn sqlite_escape_literal(value: &str) -> String {
    value.replace('\'', "''")
}

pub fn sqlite_escape_identifier(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

pub fn temp_sibling_path(target: &Path, label: &str) -> MetroResult<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        MetroError::InvalidInput(format!(
            "path has no parent directory: {}",
            target.display()
        ))
    })?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{name}.{label}.{seq}.tmp")))
}

/// Writes `bytes` to a sibling temp file, fsyncs it, and atomically replaces `target`.
pub fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> MetroResult<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| MetroError::Storage(format!("create_dir_all failed: {e}")))?;
    }
    let tmp = temp_sibling_path(target, "write")?;
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(MetroError::Storage(format!("atomic write failed: {err}")));
    }
    if let Err(err) = replace_file(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Moves `source` onto `destination`, replacing any existing file safely on Windows.
pub fn replace_file(source: &Path, destination: &Path) -> MetroResult<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| MetroError::Storage(format!("create_dir_all failed: {e}")))?;
    }
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            // On some Windows configurations rename over an existing file may fail if attributes/locks differ.
            if destination.exists() {
                fs::remove_file(destination).map_err(|e| {
                    MetroError::Storage(format!(
                        "failed to remove target {} before replace ({first_err}): {e}",
                        destination.display()
                    ))
                })?;
                fs::rename(source, destination)
                    .map_err(|e| MetroError::Storage(format!("rename failed after remove: {e}")))
            } else {
                Err(MetroError::Storage(format!("rename failed: {first_err}")))
            }
        }
    }
}

/// Reads from `reader` into `writer` while enforcing a strict maximum byte budget.
pub fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: u64,
    label: &str,
) -> MetroResult<u64> {
    let mut buf = [0u8; 16 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| MetroError::Storage(format!("read {label} failed: {e}")))?;
        if n == 0 {
            return Ok(total);
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| MetroError::InvalidInput(format!("{label} exceeds size limits")))?;
        if total > max_bytes {
            return Err(MetroError::InvalidInput(format!(
                "{label} exceeds limit of {max_bytes} bytes"
            )));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| MetroError::Storage(format!("write {label} failed: {e}")))?;
    }
}
