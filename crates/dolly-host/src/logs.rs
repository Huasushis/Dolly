//! Diagnostic output of the modules, limited in rate and size.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_LINE: usize = 4096;
/// One full file is kept besides the current one.
const MAX_FILE: u64 = 1 << 20;
/// Kept in memory for whoever asks.
const RECENT_LINES: usize = 1000;
const RECENT_BYTES: usize = 256 << 10;
/// Shorter secrets, or lines of them, are not looked for: they would hide
/// ordinary words, and nobody should use them anyway.
const SHORTEST_HIDDEN: usize = 6;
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
    recent_bytes: usize,
    allowance: f64,
    refilled: Instant,
    dropped: u64,
    /// Lines of secrets, and what is written instead of them.
    hidden: Vec<(String, String)>,
}

impl Inner {
    fn without_secrets(&self, text: &str) -> String {
        let hide =
            |text: String, (secret, instead): &(String, String)| text.replace(secret, instead);
        self.hidden.iter().fold(text.to_string(), hide)
    }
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
            recent_bytes: 0,
            allowance: BURST,
            refilled: Instant::now(),
            dropped: 0,
            hidden: Vec::new(),
        };
        ModuleLog { module: module.into(), path, echo, inner: Mutex::new(inner) }
    }

    /// Replaces these secrets wherever a module prints them from now on. The
    /// log can be read by more people than the secret.
    pub fn hide(&self, secrets: &BTreeMap<String, Vec<u8>>) {
        let mut hidden = Vec::new();
        for (role, secret) in secrets {
            for line in String::from_utf8_lossy(secret).lines().map(str::trim) {
                if line.chars().count() >= SHORTEST_HIDDEN {
                    hidden.push((line.to_string(), format!("[secret {role}]")));
                }
            }
        }
        // One secret may contain another.
        hidden.sort_by_key(|(line, _)| std::cmp::Reverse(line.len()));
        self.inner.lock().expect("no panic while held").hidden = hidden;
    }

    /// The same for a text that is shown elsewhere. The reason of a failure
    /// can quote what the module sent.
    pub fn without_secrets(&self, text: &str) -> String {
        self.inner.lock().expect("no panic while held").without_secrets(text)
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
        let text = inner.without_secrets(text);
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
        inner.recent_bytes += line.len();
        inner.recent.push_back(line);
        while inner.recent.len() > RECENT_LINES || inner.recent_bytes > RECENT_BYTES {
            inner.recent_bytes -= inner.recent.pop_front().map_or(0, |line| line.len());
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_hidden_and_the_past_is_limited() {
        let directory = tempfile::tempdir().unwrap();
        let log = ModuleLog::new(directory.path(), "M", false);
        let secrets = BTreeMap::from([
            ("key".to_string(), b"hunter2-and-more\n".to_vec()),
            ("part".to_string(), b"hunter2-and".to_vec()),
            ("short".to_string(), b"abc\nsecond line".to_vec()),
        ]);
        log.hide(&secrets);
        log.module_line(b"login hunter2-and-more, hunter2-and, abc, second line");
        assert_eq!(log.without_secrets("bad: hunter2-and-more"), "bad: [secret key]");
        log.host("the module said hunter2-and-more");
        let lines = log.recent(10);
        assert!(lines[0].ends_with("login [secret key], [secret part], abc, [secret short]"));
        assert!(lines[1].ends_with("the module said [secret key]"));
        let file = std::fs::read_to_string(directory.path().join("M.log")).unwrap();
        assert!(!file.contains("hunter2") && file.contains("[secret key]"));

        log.hide(&BTreeMap::new());
        for n in 0..2000 {
            log.host(&format!("{n} hunter2-and-more"));
        }
        assert_eq!(log.recent(5000).len(), RECENT_LINES);
        assert!(log.recent(1)[0].ends_with("1999 hunter2-and-more"));
        for _ in 0..200 {
            log.host(&"x".repeat(4000));
        }
        assert!(log.recent(5000).len() < 70);
    }
}
