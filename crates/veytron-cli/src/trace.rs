//! Structured observability: rotating JSON trace file
//! (docs/05-data + acceptance §7). One JSON object per line,
//! size-capped rotation keeping N files; never a source of truth
//! and excluded from backups by design.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::store::now_unix_ms;

/// Rotating trace writer, cloneable for `tracing_subscriber`.
#[derive(Clone)]
pub struct TraceWriter {
    inner: Arc<Mutex<TraceInner>>,
}

struct TraceInner {
    dir: PathBuf,
    max_bytes: u64,
    keep_files: usize,
    current_bytes: u64,
    file: Option<std::fs::File>,
}

impl TraceWriter {
    /// Opens (creating) `<data_dir>/logs/trace.jsonl`.
    ///
    /// # Errors
    /// [`std::io::Error`] when the log directory cannot be created.
    pub fn open(data_dir: &Path, max_file_mb: u64, keep_files: usize) -> std::io::Result<Self> {
        let dir = data_dir.join("logs");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("trace.jsonl");
        let current_bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(TraceInner {
                dir,
                max_bytes: max_file_mb.max(1) * 1024 * 1024,
                keep_files: keep_files.max(1),
                current_bytes,
                file: Some(file),
            })),
        })
    }

    fn rotate(inner: &mut TraceInner) {
        inner.file = None;
        for index in (1..inner.keep_files).rev() {
            let from = inner.dir.join(format!("trace.{index}.jsonl"));
            let to = inner.dir.join(format!("trace.{}.jsonl", index + 1));
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        let current = inner.dir.join("trace.jsonl");
        if current.exists() {
            let _ = std::fs::rename(&current, inner.dir.join("trace.1.jsonl"));
        }
        // Drop anything beyond the keep count.
        if let Ok(entries) = std::fs::read_dir(&inner.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(index) = name
                    .strip_prefix("trace.")
                    .and_then(|rest| rest.strip_suffix(".jsonl"))
                    .and_then(|number| number.parse::<usize>().ok())
                    && index > inner.keep_files
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        inner.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&current)
            .ok();
        inner.current_bytes = 0;
    }

    /// Writes one structured record directly (daemon lifecycle,
    /// scheduler failures); tracing events flow through `Write`.
    pub fn record(&self, level: &str, target: &str, message: &str) {
        let line = json!({
            "ts_unix_ms": now_unix_ms(),
            "level": level,
            "target": target,
            "message": message,
        })
        .to_string();
        let _ = self.write_line(&line);
    }

    fn write_line(&self, line: &str) -> std::io::Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.current_bytes + line.len() as u64 + 1 > inner.max_bytes {
            Self::rotate(&mut inner);
        }
        if let Some(file) = &mut inner.file {
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            inner.current_bytes += line.len() as u64 + 1;
        }
        Ok(())
    }
}

impl Write for TraceWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        // tracing_subscriber fmt already emits JSON when configured
        // with .json(); pass lines through with rotation accounting.
        for line in String::from_utf8_lossy(buffer).lines() {
            if !line.trim().is_empty() {
                self.write_line(line)?;
            }
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = &mut inner.file {
            file.flush()?;
        }
        Ok(())
    }
}

/// Reads the last `limit` trace records (newest last).
///
/// # Errors
/// [`std::io::Error`] when the trace file cannot be read.
pub fn tail_trace(data_dir: &Path, limit: usize) -> std::io::Result<Vec<String>> {
    let path = data_dir.join("logs").join("trace.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(&path)?;
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    Ok(lines[start..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect())
}
