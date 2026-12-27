//! Enable BOOT + RST to enter the STM32G0B1 system bootloader.
//!
//! With the factory option settings, the MCU ignores the BOOT pin
//! and can enter the bootloader automatically while flash is empty.
//! After the first firmware installation, BOOT + RST no longer works.
//!
//! On USB startup, clear nBOOT_SEL on devices with matching factory
//! settings. This change persists across firmware updates and requires
//! a system reset to take effect.
//!
//! Follow the option byte programming sequence described in the
//! STM32G0x1 reference manual (RM0444 §3.4.2), with additional checks
//! to avoid modifying unexpected configurations and reduce the risk
//! of interrupted programming.

use embassy_stm32::{
    gpio::Input,
    pac::{
        FLASH,
        flash::regs::{Optr, Sr},
    },
};
use embassy_time::{Duration, Instant, Timer};

const FACTORY_OPTR: u32 = 0xffdf_feaa;
const NBOOT_SEL: u32 = 1 << 24;
const BOOT_PIN_OPTR: u32 = FACTORY_OPTR & !NBOOT_SEL;

// Flash unlock sequences specified in RM0444 §§3.7.2–3.7.3.
const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xcdef_89ab;
const FLASH_OPTKEY1: u32 = 0x0819_2a3b;
const FLASH_OPTKEY2: u32 = 0x4c5d_6e7f;

// STM32G0B1 user option bytes, RM0444 §3.4.1.
const STORED_OPTR: *const u32 = 0x1fff_7800 as *const u32;
const STORED_OPTR_COMPLEMENT: *const u32 = 0x1fff_7804 as *const u32;

pub async fn enable_boot_pin(usb: &Input<'_>) -> Result<(), &'static str> {
    // With nBOOT_SEL set, the MCU ignores the BOOT pin during reset.
    // Only clear it when the option bytes match the expected factory defaults.
    // Check the entire security register to avoid modifying option bytes on
    // devices with custom security settings, even if BOOT_LOCK is clear.
    let loaded = FLASH.optr().read().0;
    if loaded != FACTORY_OPTR || FLASH.secr().read().0 != 0 {
        return Ok(());
    }

    // Allow USB_SENSE to settle, then check that USB power remains
    // present for 50 ms to reduce the risk of interrupting option
    // byte programming during power-up.
    for sample in 0..=10 {
        let delay_ms = if sample == 0 { 50 } else { 5 };
        Timer::after_millis(delay_ms).await;
        if usb.is_low() {
            return Ok(());
        }
    }

    wait_for_idle()?;
    let (stored, complement) = stored_optr();
    if stored != !complement {
        return Err("invalid stored option word complement");
    }

    let control = FLASH.cr().read();
    if !control.lock() || !control.optlock() {
        return Err("flash controller was already unlocked at startup");
    }
    if stored != loaded {
        defmt::warn!("Stored and loaded option words differ, skipping BOOT pin setup");
        return Ok(());
    }

    // Unlock the flash controller.
    FLASH.keyr().write_value(FLASH_KEY1);
    FLASH.keyr().write_value(FLASH_KEY2);
    if FLASH.cr().read().lock() {
        return Err("flash unlock failed");
    }

    if let Err(reason) = program_options() {
        // LOCK also sets OPTLOCK. Writing FLASH_CR while CFGBSY is set faults.
        if !busy(FLASH.sr().read()) {
            FLASH.cr().modify(|r| r.set_lock(true));
        }
        return Err(reason);
    }

    // OBL_LAUNCH requires OPTLOCK clear. The reload resets the MCU.
    FLASH.cr().modify(|r| r.set_obl_launch(true));
    loop {
        cortex_m::asm::wfi();
    }
}

fn program_options() -> Result<(), &'static str> {
    FLASH.optkeyr().write_value(FLASH_OPTKEY1);
    FLASH.optkeyr().write_value(FLASH_OPTKEY2);
    if FLASH.cr().read().optlock() {
        return Err("option unlock failed");
    }

    // OPTR reads reflect the last reload, so stage the complete checked word.
    FLASH.optr().write_value(Optr(BOOT_PIN_OPTR));
    wait_for_idle()?;
    FLASH.cr().modify(|r| r.set_optstrt(true));
    wait_for_idle()?;
    if stored_optr() != (BOOT_PIN_OPTR, !BOOT_PIN_OPTR) {
        return Err("programmed option word did not match the one-bit change");
    }
    Ok(())
}

fn stored_optr() -> (u32, u32) {
    // SAFETY: Both addresses refer to aligned, memory-mapped
    // STM32G0B1 user option bytes.
    unsafe {
        (
            core::ptr::read_volatile(STORED_OPTR),
            core::ptr::read_volatile(STORED_OPTR_COMPLEMENT),
        )
    }
}

fn busy(status: Sr) -> bool {
    status.bsy() || status.bsy2() || status.cfgbsy()
}

fn wait_for_idle() -> Result<(), &'static str> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let status = FLASH.sr().read();
        if !busy(status) {
            if status.operr()
                || status.progerr()
                || status.wrperr()
                || status.pgaerr()
                || status.sizerr()
                || status.pgserr()
                || status.miserr()
                || status.fasterr()
                || status.rderr()
                || status.optverr()
            {
                return Err("flash controller reported an error");
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("flash controller remained busy");
        }
    }
}
