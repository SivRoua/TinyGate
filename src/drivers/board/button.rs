//! GPIO9-to-GND button. Driver events carry no application actions.
use crate::drivers::lease::{Lease, check, impl_driver_drop};
use anyhow::Result;
use esp_idf_svc::sys;
use std::sync::atomic::AtomicBool;

static OWNED: AtomicBool = AtomicBool::new(false);

pub struct Button {
    lease: Lease,
}

pub struct Event {
    pub kind: &'static str,
    pub timestamp_ms: u64,
    pub held_ms: u32,
}

/// Typed copy of `tg_button_status_t`; the C ABI stays inside this facade.
#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub initialized: bool,
    pub pressed: bool,
    pub dropped_events: u32,
}

impl Button {
    pub fn new() -> Result<Self> {
        let mut lease = Lease::acquire(&OWNED, "Button")?;
        if let Err(err) = check(unsafe { sys::tg_button_init() }, "Button init") {
            // `tg_button_init` deletes its queue/semaphore and clears its status
            // on every failure path, so a later probe may safely retry.
            lease.release();
            return Err(err);
        }
        Ok(Self { lease })
    }

    pub fn poll(&mut self) -> Result<Option<Event>> {
        self.lease.ensure()?;
        // SAFETY: `tg_button_event_t` is plain integer POD; C fills it before
        // returning ESP_OK, and all fields are read only on that path.
        let mut raw: sys::tg_button_event_t = unsafe { std::mem::zeroed() };
        let code = unsafe { sys::tg_button_poll_event(&mut raw) };
        if code == sys::ESP_ERR_NOT_FOUND {
            return Ok(None);
        }
        check(code, "Button poll")?;
        let kind = match u32::from(raw.kind) {
            sys::TG_BUTTON_PRESS => "PRESS",
            sys::TG_BUTTON_RELEASE => "RELEASE",
            sys::TG_BUTTON_SHORT => "SHORT",
            sys::TG_BUTTON_LONG => "LONG",
            sys::TG_BUTTON_DOUBLE => "DOUBLE",
            other => anyhow::bail!("Unknown button event: {other}"),
        };
        Ok(Some(Event {
            kind,
            timestamp_ms: raw.timestamp_ms,
            held_ms: raw.held_ms,
        }))
    }

    pub fn set_double_click(&mut self, window_ms: u32) -> Result<()> {
        self.lease.ensure()?;
        check(
            unsafe { sys::tg_button_set_double_click(window_ms) },
            "Button double-click",
        )
    }

    pub fn status(&self) -> Result<Status> {
        self.lease.ensure()?;
        // SAFETY: `tg_button_status_t` is bool/integer POD; C fills it before
        // returning ESP_OK, and all fields are read only on that path.
        let mut raw: sys::tg_button_status_t = unsafe { std::mem::zeroed() };
        check(
            unsafe { sys::tg_button_get_status(&mut raw) },
            "Button status",
        )?;
        Ok(Status {
            initialized: raw.initialized,
            pressed: raw.pressed,
            dropped_events: raw.dropped_events,
        })
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.lease.ensure()?;
        check(unsafe { sys::tg_button_deinit() }, "Button deinit")?;
        self.lease.release();
        Ok(())
    }
}

impl_driver_drop!(Button);
