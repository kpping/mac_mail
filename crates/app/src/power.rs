//! macOS Low Power Mode: when it is on, the sync engine prepares mail on one worker instead of several (less heat, longer battery),
//! and it comes back to full speed when the mode is switched off. Called once at launch of a normal run.
use block2::RcBlock;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSProcessInfo, NSProcessInfoPowerStateDidChangeNotification};
use std::ptr::NonNull;

/// Is Low Power Mode on right now?
pub fn low_power() -> bool { NSProcessInfo::processInfo().isLowPowerModeEnabled() }

/// Apply the current state and follow every change. The observer lives as long as the process.
pub fn follow() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(follow_now);
}

fn follow_now() {
    mail_sync::ingest_pool::set_low_power(low_power());
    let block = RcBlock::new(|_n: NonNull<NSNotification>| mail_sync::ingest_pool::set_low_power(low_power()));
    // SAFETY: a plain notification observer on the default centre with a block that only reads the process info and flips a flag.
    let token = unsafe { NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(Some(NSProcessInfoPowerStateDidChangeNotification), None, None, &block) };
    std::mem::forget(token); // never removed
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_power_state_can_be_read() {
        let _ = super::low_power(); // no crash; the value depends on the machine
    }
}
