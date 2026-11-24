//! Keeping the Mac awake while it is on power.
//!
//! Owner: the integrator. This is a minimal stub until integration.
//!
//! With `power.keep_awake = "on_power"` (the default) the daemon holds an IOKit
//! `PreventUserIdleSystemSleep` assertion while the Mac is on AC power, so the Mac does not idle
//! into sleep. The display can still turn off, and a closed lid still sleeps the Mac unless it is
//! in clamshell mode. This file is the only place `unsafe` is allowed, for the IOKit FFI.

use crate::config::KeepAwake;

/// A held power assertion. Dropping it releases the assertion.
#[derive(Debug)]
pub struct PowerAssertion {
    /// The IOKit assertion id.
    id: u32,
}

impl PowerAssertion {
    /// Takes the assertion with a reason shown in `pmset -g assertions`.
    pub fn acquire(reason: &str) -> anyhow::Result<PowerAssertion> {
        let _ = reason;
        anyhow::bail!("power assertions are not built yet")
    }

    /// The IOKit assertion id.
    pub fn id(&self) -> u32 {
        self.id
    }
}

/// True when the Mac runs on AC power.
pub fn on_ac_power() -> anyhow::Result<bool> {
    anyhow::bail!("power source checks are not built yet")
}

/// Whether the assertion should be held now.
pub fn should_hold(setting: KeepAwake, on_power: bool) -> bool {
    match setting {
        KeepAwake::Always => true,
        KeepAwake::Never => false,
        KeepAwake::OnPower => on_power,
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
}
