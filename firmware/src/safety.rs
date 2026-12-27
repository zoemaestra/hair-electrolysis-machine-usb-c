use core::sync::atomic::{AtomicBool, Ordering};

// Monitor to see if the USB is connected at any point
// If it is, any treatment should be stopped
// Don't fuck around and try to bypass this please! This is not a wired device!
pub static USB_CONNECTED: AtomicBool = AtomicBool::new(true);
pub static CHARGE_ONLY: AtomicBool = AtomicBool::new(false);

pub fn treatment_allowed(battery_voltage: f64) -> bool {
    (3.40..=5.0).contains(&battery_voltage)
}

pub fn update_charge_only(usb_connected: bool, switched_battery_voltage: f64) -> bool {
    // BATT_SENSE is downstream of the switch. With USB attached the MCU
    // stays powered, even when that battery rail has dropped near zero.
    let threshold = if CHARGE_ONLY.load(Ordering::Relaxed) {
        2.0
    } else {
        1.0
    };
    let charge_only = usb_connected && switched_battery_voltage < threshold;
    CHARGE_ONLY.store(charge_only, Ordering::Relaxed);
    charge_only
}
