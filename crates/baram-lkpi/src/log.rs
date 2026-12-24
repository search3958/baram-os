//! `printk` with a replaceable log hook and an allocation-free ring buffer.
//!
//! The OS connects its serial/debug console through
//! `register_printk_hook`; tests install a collecting hook. Messages are
//! also kept in a small fixed-size line ring so a crash dump or the unit
//! tests can read back recent output without any allocator involvement.

use crate::sync::SpinLock;
use alloc::string::String;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicUsize, Ordering};

/// Linux-style log levels (only the severity tag is recorded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Emerg,
    Alert,
    Crit,
    Err,
    Warning,
    Notice,
    Info,
    Debug,
}

impl LogLevel {
    pub fn tag(self) -> &'static str {
        match self {
            LogLevel::Emerg => "0",
            LogLevel::Alert => "1",
            LogLevel::Crit => "2",
            LogLevel::Err => "3",
            LogLevel::Warning => "4",
            LogLevel::Notice => "5",
            LogLevel::Info => "6",
            LogLevel::Debug => "7",
        }
    }
}

pub type PrintkHook = fn(&str);

static HOOK: AtomicUsize = AtomicUsize::new(0);

const LINE_MAX: usize = 160;
const LINE_COUNT: usize = 32;

struct LogRing {
    lines: [[u8; LINE_MAX]; LINE_COUNT],
    lens: [usize; LINE_COUNT],
    head: usize,
    count: usize,
    dropped: u64,
}

static RING: SpinLock<LogRing> = SpinLock::new(LogRing {
    lines: [[0; LINE_MAX]; LINE_COUNT],
    lens: [0; LINE_COUNT],
    head: 0,
    count: 0,
    dropped: 0,
});

/// Install (or clear) the log hook. Returns the previously installed hook.
pub fn register_printk_hook(hook: Option<PrintkHook>) -> Option<PrintkHook> {
    let new = hook.map(|f| f as usize).unwrap_or(0);
    let old = HOOK.swap(new, Ordering::AcqRel);
    if old == 0 {
        None
    } else {
        Some(unsafe { core::mem::transmute::<usize, PrintkHook>(old) })
    }
}

/// Low-level `printk`: append `s` to the ring (split into lines) and forward
/// it to the active hook.
pub fn printk_str(s: &str) {
    {
        let mut ring = RING.lock();
        for line in s.split_inclusive('\n') {
            let trimmed = line.strip_suffix('\n').unwrap_or(line);
            let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
            let slot = if ring.count < LINE_COUNT {
                let idx = (ring.head + ring.count) % LINE_COUNT;
                ring.count += 1;
                idx
            } else {
                let idx = ring.head;
                ring.head = (ring.head + 1) % LINE_COUNT;
                ring.dropped = ring.dropped.wrapping_add(1);
                idx
            };
            let len = trimmed.len().min(LINE_MAX);
            ring.lines[slot][..len].copy_from_slice(&trimmed.as_bytes()[..len]);
            ring.lens[slot] = len;
        }
    }
    let hook = HOOK.load(Ordering::Acquire);
    if hook != 0 {
        let f = unsafe { core::mem::transmute::<usize, PrintkHook>(hook) };
        f(s);
    }
}

pub fn printk(level: LogLevel, args: fmt::Arguments<'_>) {
    let mut buf = LogBuf::new();
    let _ = write!(buf, "<{}>", level.tag());
    let _ = buf.write_fmt(args);
    printk_str(buf.as_str());
    printk_str("\n");
}

/// Number of lines currently stored in the ring.
pub fn log_line_count() -> usize {
    RING.lock().count
}

/// Read one retained line by index (0 = oldest retained) as an owned copy.
pub fn log_line(index: usize) -> Option<String> {
    let ring = RING.lock();
    if index >= ring.count {
        return None;
    }
    let slot = (ring.head + index) % LINE_COUNT;
    let len = ring.lens[slot];
    let bytes = &ring.lines[slot][..len];
    let text = core::str::from_utf8(bytes).unwrap_or("");
    Some(String::from(text))
}

/// Copy the retained log (oldest first, newline separated) into `out`.
pub fn log_snapshot(out: &mut [u8]) -> usize {
    let mut pos = 0usize;
    let lines = log_line_count();
    for i in 0..lines {
        if let Some(line) = log_line(i) {
            let bytes = line.as_bytes();
            let take = bytes.len().min(out.len().saturating_sub(pos));
            out[pos..pos + take].copy_from_slice(&bytes[..take]);
            pos += take;
            if pos < out.len() {
                out[pos] = b'\n';
                pos += 1;
            }
        }
    }
    pos
}

pub fn dropped_lines() -> u64 {
    RING.lock().dropped
}

/// Allocation-free formatting buffer for `printk`.
pub struct LogBuf {
    buf: [u8; 256],
    len: usize,
}

impl LogBuf {
    pub const fn new() -> Self {
        Self {
            buf: [0; 256],
            len: 0,
        }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Default for LogBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let n = bytes.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

/// Convenience wrapper used by shim error paths.
pub fn printk_str_owned(s: String) {
    printk_str(&s);
}

/// `printk(KERN_INFO ...)`-style macro. Formats into a stack buffer (no
/// allocation) and feeds the ring + hook.
#[macro_export]
macro_rules! lkpi_printk {
    ($level:expr, $($arg:tt)*) => {{
        let mut __buf = $crate::log::LogBuf::new();
        let _ = core::fmt::Write::write_fmt(&mut __buf, core::format_args!($($arg)*));
        let _ = core::fmt::Write::write_str(&mut __buf, "\n");
        $crate::log::printk_str(__buf.as_str());
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static HOOK_HITS: AtomicUsize = AtomicUsize::new(0);
    static HOOK_LEN: AtomicUsize = AtomicUsize::new(0);

    fn test_hook(s: &str) {
        HOOK_HITS.fetch_add(1, Ordering::Relaxed);
        HOOK_LEN.fetch_add(s.len(), Ordering::Relaxed);
    }

    #[test]
    fn hook_receives_messages_and_ring_keeps_lines() {
        let before = log_line_count();
        let old = register_printk_hook(Some(test_hook));
        lkpi_printk!(LogLevel::Info, "baram lkpi value={}", 42);
        register_printk_hook(old);
        assert!(HOOK_HITS.load(Ordering::Relaxed) >= 1);
        assert!(HOOK_LEN.load(Ordering::Relaxed) >= 1);
        assert!(log_line_count() >= before);
        let last = log_line(log_line_count() - 1).unwrap_or_default();
        assert!(last.contains("baram lkpi value=42"));
    }

    #[test]
    fn snapshot_contains_text() {
        printk_str("snapshot-marker\n");
        let mut buf = [0u8; 512];
        let n = log_snapshot(&mut buf);
        let text = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(text.contains("snapshot-marker"));
    }
}
