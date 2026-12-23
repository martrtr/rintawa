//! Process-local diagnostics for the recovery screen. No logcat or disk sink.
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{Mutex, Once},
};

static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static INIT: Once = Once::new();

pub fn init() {
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .with_writer(|| Diagnostics)
            .try_init();
    });
}

struct Diagnostics;

impl Write for Diagnostics {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut lines = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        if lines.len() >= 32 {
            lines.pop_front();
        }
        lines.push_back(
            String::from_utf8_lossy(&bytes[..bytes.len().min(1024)])
                .trim()
                .to_owned(),
        );
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn drain() -> VecDeque<String> {
    std::mem::take(&mut *RECENT.lock().unwrap_or_else(|e| e.into_inner()))
}
