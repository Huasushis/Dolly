//! Diagnostic output of the modules, limited in rate and size.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_LINE: usize = 4096;
/// One full file is kept besides the current one.
const MAX_FILE: u64 = 1 << 20;
const RECENT_LINES: usize = 200;
/// Bytes a module may write at once, and per second after that.
const BURST: f64 = 65_536.0;
const RATE: f64 = 16_384.0;

pub struct ModuleLog {
    module: String,
    path: PathBuf,
    /// Also print to standard error, for foreground runs.
    echo: bool,
    inner: Mutex<Inner>,
}

struct Inner {
    file: Option<File>,
    written: u64,
    recent: VecDeque<String>,
    allowance: f64,
    refilled: Instant,
    dropped: u64,
}

impl ModuleLog {
    pub fn new(directory: &Path, module: &str, echo: bool) -> ModuleLog {
        let path = directory.join(format!("{module}.log"));
        let written = std::fs::metadata(&path).map_or(0, |m| m.len());
        let file = OpenOptions::new().create(true).append(true).open(&path).ok();
        let inner = Inner {
            file,
            written,
            recent: VecDeque::new(),
            allowance: BURST,
            refilled: Instant::now(),
            dropped: 0,
        };
        ModuleLog { module: module.into(), path, echo, inner: Mutex::new(inner) }
    }

    /// A line from the host about the module. Never dropped.
    pub fn host(&self, text: &str) {
        let mut inner = self.inner.lock().expect("no panic while held");
        self.write(&mut inner, "host", text);
    }

    fn module_line(&self, bytes: &[u8]) {
        let mut inner = self.inner.lock().expect("no panic while held");
        let now = Instant::now();
        let earned = now.duration_since(inner.refilled).as_secs_f64() * RATE;
        inner.allowance = (inner.allowance + earned).min(BURST);
        inner.refilled = now;
        let cost = bytes.len() as f64 + 1.0;
        if inner.allowance < cost {
            inner.dropped += 1;
            return;
        }
        inner.allowance -= cost;
        if inner.dropped > 0 {
            let text = format!("{} lines were dropped, the module writes too fast", inner.dropped);
            inner.dropped = 0;
            self.write(&mut inner, "host", &text);
        }
        let text = String::from_utf8_lossy(bytes);
        self.write(&mut inner, "module", text.trim_end_matches('\r'));
    }

    fn write(&self, inner: &mut Inner, source: &str, text: &str) {
        // Control characters could change the terminal that shows the log.
        let clean: String = text
            .chars()
            .map(|c| if c.is_control() && c != '\t' { '\u{fffd}' } else { c })
            .collect();
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let line = format!("{}.{:03} {source} {clean}", time.as_secs(), time.subsec_millis());
        if self.echo {
            eprintln!("[{}] {source}: {clean}", self.module);
        }
        if inner.written > MAX_FILE {
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
            inner.file = File::create(&self.path).ok();
            inner.written = 0;
        }
        if let Some(file) = &mut inner.file {
            let _ = writeln!(file, "{line}");
            inner.written += line.len() as u64 + 1;
        }
        if inner.recent.len() == RECENT_LINES {
            inner.recent.pop_front();
        }
        inner.recent.push_back(line);
    }

    pub fn recent(&self, lines: usize) -> Vec<String> {
        let inner = self.inner.lock().expect("no panic while held");
        inner.recent.iter().skip(inner.recent.len().saturating_sub(lines)).cloned().collect()
    }

    /// Copies a stream until it ends. Always keeps reading, so that a module
    /// cannot block on its diagnostics.
    pub async fn follow(&self, mut stream: impl AsyncRead + Unpin) {
        let mut buffer = vec![0; 8192];
        let mut line = Vec::new();
        while let Ok(n) = stream.read(&mut buffer).await {
            if n == 0 {
                break;
            }
            for &byte in &buffer[..n] {
                if byte == b'\n' {
                    self.module_line(&line);
                    line.clear();
                } else if line.len() < MAX_LINE {
                    line.push(byte);
                }
            }
        }
        if !line.is_empty() {
            self.module_line(&line);
        }
    }
}
