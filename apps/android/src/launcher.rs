//! Platform-supplied launch choices and lifecycle events for the embedded Host.

use anyhow::{Result, ensure};
use rintawa_extension_engine::{
    HostAccessError, HostAccessResult, LauncherAccess, LauncherSettings,
};
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use std::collections::BTreeMap;

pub(super) struct Launcher {
    entry: Mutex<String>,
    entries: BTreeMap<String, String>,
    events: Mutex<Vec<Value>>,
    activate: AtomicBool,
    offered: AtomicBool,
}

impl Launcher {
    pub fn new(entry: String, entries: BTreeMap<String, String>) -> Result<Self> {
        ensure!(entries.contains_key(&entry), "Unknown Android frontend");
        Ok(Self {
            entry: Mutex::new(entry),
            entries,
            events: Mutex::default(),
            activate: AtomicBool::new(false),
            offered: AtomicBool::new(false),
        })
    }
    pub fn drain(&self) -> Vec<Value> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
    pub fn activate(&self) {
        self.activate.store(true, Ordering::Release);
    }
    fn push(&self, event: Value) -> HostAccessResult<()> {
        let mut events = self.events.lock().unwrap();
        if events.len() >= 16 {
            return Err(HostAccessError::QueueFull);
        }
        events.push(event);
        Ok(())
    }
}

impl LauncherAccess for Launcher {
    fn before_start(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn take_activation(&self) -> bool {
        let requested = self.activate.swap(false, Ordering::AcqRel);
        if requested {
            self.offered.store(false, Ordering::Release);
        }
        requested
    }
    fn ready(&self, port: u16, fragment: Option<String>) -> HostAccessResult<bool> {
        if !self.offered.swap(true, Ordering::AcqRel)
            && let Err(error) = self.push(json!({"port":port, "fragment":fragment}))
        {
            self.offered.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(true)
    }
    fn settings(&self) -> HostAccessResult<LauncherSettings> {
        Ok(LauncherSettings {
            selected: self.entry.lock().unwrap().clone(),
            approved: self.entries.clone(),
            stale: vec![],
        })
    }
    fn select(&self, entry: &str, restart: bool) -> HostAccessResult<()> {
        if !self.entries.contains_key(entry) {
            return Err(HostAccessError::Rejected);
        }
        self.push(json!({"entry":entry, "restart":restart}))?;
        *self.entry.lock().unwrap() = entry.into();
        Ok(())
    }
    fn stop(&self) -> HostAccessResult<()> {
        self.push(json!({"stop":true}))
    }
}
