//! Keeping the Mac awake while it is on power.
//!
//! With `power.keep_awake = "on_power"` (the default) the daemon holds an IOKit
//! `PreventUserIdleSystemSleep` assertion while the Mac is on AC power, so the Mac does not idle
//! into sleep. The display can still turn off, and a closed lid still sleeps the Mac unless it is
//! in clamshell mode. This file is the only place `unsafe` is allowed, for the IOKit FFI.
//!
//! On other systems every call is a no-op: `acquire` returns an assertion that holds nothing and
//! `on_ac_power` says false.

use std::time::Duration;

use tokio::sync::watch;

use crate::config::KeepAwake;

/// The reason shown in `pmset -g assertions`.
pub const ASSERTION_REASON: &str = "standin is waiting for messages addressed to you";

/// How often the power source is checked.
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// A held power assertion. Dropping it releases the assertion.
#[derive(Debug)]
pub struct PowerAssertion {
    /// The IOKit assertion id. 0 on systems without IOKit.
    id: u32,
}

impl PowerAssertion {
    /// Takes the assertion with a reason shown in `pmset -g assertions`.
    pub fn acquire(reason: &str) -> anyhow::Result<PowerAssertion> {
        let id = iokit::create_assertion(reason)?;
        Ok(PowerAssertion { id })
    }

    /// The IOKit assertion id.
    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for PowerAssertion {
    fn drop(&mut self) {
        iokit::release_assertion(self.id);
    }
}

/// True when the Mac runs on AC power.
pub fn on_ac_power() -> anyhow::Result<bool> {
    iokit::on_ac_power()
}

/// Whether the assertion should be held now.
pub fn should_hold(setting: KeepAwake, on_power: bool) -> bool {
    match setting {
        KeepAwake::Always => true,
        KeepAwake::Never => false,
        KeepAwake::OnPower => on_power,
    }
}

/// Holds or releases the assertion as the power source changes, until `shutdown` turns true.
/// Releases it on the way out.
pub async fn hold_while_running(setting: KeepAwake, mut shutdown: watch::Receiver<bool>) {
    let mut held: Option<PowerAssertion> = None;
    loop {
        let on_power = match setting {
            KeepAwake::OnPower => on_ac_power().unwrap_or_else(|err| {
                tracing::debug!(error = %err, "could not read the power source");
                false
            }),
            _ => false,
        };
        let want = should_hold(setting, on_power);
        match (want, held.is_some()) {
            (true, false) => match PowerAssertion::acquire(ASSERTION_REASON) {
                Ok(assertion) => {
                    tracing::info!("keeping the Mac awake while it is on power");
                    held = Some(assertion);
                }
                Err(err) => tracing::warn!(error = %err, "could not keep the Mac awake"),
            },
            (false, true) => {
                held = None;
                tracing::info!("letting the Mac sleep again");
            }
            _ => {}
        }
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => break,
            _ = tokio::time::sleep(CHECK_EVERY) => {}
        }
    }
    drop(held);
}

#[cfg(target_os = "macos")]
mod iokit {
    use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
    use core_foundation::string::{CFString, CFStringRef};

    /// `kIOPMAssertionLevelOn`.
    const LEVEL_ON: u32 = 255;
    /// `kIOReturnSuccess`.
    const SUCCESS: i32 = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFStringRef;
    }

    pub fn create_assertion(reason: &str) -> anyhow::Result<u32> {
        let kind = CFString::from_static_string("PreventUserIdleSystemSleep");
        let name = CFString::new(reason);
        let mut id: u32 = 0;
        // SAFETY: both strings are valid CFStrings that live across the call, and `id` is a
        // valid pointer to a u32 that IOKit writes once.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                LEVEL_ON,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        if status != SUCCESS {
            anyhow::bail!("IOPMAssertionCreateWithName returned {status:#x}");
        }
        Ok(id)
    }

    pub fn release_assertion(id: u32) {
        if id == 0 {
            return;
        }
        // SAFETY: `id` came from IOPMAssertionCreateWithName and is released exactly once, by
        // the Drop of the PowerAssertion that owns it.
        let status = unsafe { IOPMAssertionRelease(id) };
        if status != SUCCESS {
            tracing::warn!(status, "could not release the power assertion");
        }
    }

    pub fn on_ac_power() -> anyhow::Result<bool> {
        // SAFETY: IOPSCopyPowerSourcesInfo has no arguments and returns an owned reference or
        // null.
        let snapshot = unsafe { IOPSCopyPowerSourcesInfo() };
        if snapshot.is_null() {
            anyhow::bail!("IOPSCopyPowerSourcesInfo returned nothing");
        }
        // SAFETY: `snapshot` is a valid, non-null snapshot. The returned string follows the Get
        // rule: it belongs to the snapshot, so it is retained before the snapshot is released.
        let source = unsafe {
            let source = IOPSGetProvidingPowerSourceType(snapshot);
            let owned = (!source.is_null()).then(|| CFString::wrap_under_get_rule(source));
            CFRelease(snapshot);
            owned
        };
        // "AC Power", "Battery Power" or "UPS Power". A desktop Mac reports AC Power.
        Ok(source.is_some_and(|s| s == "AC Power"))
    }
}

#[cfg(not(target_os = "macos"))]
mod iokit {
    pub fn create_assertion(_reason: &str) -> anyhow::Result<u32> {
        Ok(0)
    }

    pub fn release_assertion(_id: u32) {}

    pub fn on_ac_power() -> anyhow::Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_follows_the_setting() {
        assert!(should_hold(KeepAwake::OnPower, true));
        assert!(!should_hold(KeepAwake::OnPower, false));
        assert!(should_hold(KeepAwake::Always, false));
        assert!(!should_hold(KeepAwake::Never, true));
    }

    #[test]
    fn the_power_source_can_be_read() {
        // Read only: this asks IOKit which source powers the Mac and changes nothing.
        assert!(on_ac_power().is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn never_holds_nothing_and_stops_on_shutdown() {
        let (tx, rx) = watch::channel(false);
        let task = tokio::task::LocalSet::new();
        task.run_until(async move {
            let handle = tokio::task::spawn_local(hold_while_running(KeepAwake::Never, rx));
            tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .unwrap()
                .unwrap();
        })
        .await;
    }
}
