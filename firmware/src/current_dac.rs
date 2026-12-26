use embassy_stm32::{
    Peri,
    peripherals::{DAC1, PA4},
};
use num_traits::float::FloatCore;

// Theoretical 2.2426
// Experimentally determined below
pub const MAX_CURRENT_MA: f64 = 2.426;

pub struct CurrentDac<'a> {
    output: hardware::Output<'a>,
    active: bool,
}

impl<'a> CurrentDac<'a> {
    pub fn new(dac: Peri<'a, DAC1>, pin: Peri<'a, PA4>) -> Self {
        Self {
            output: hardware::Output::new(dac, pin),
            active: false,
        }
    }

    pub fn disable(&mut self) {
        if self.active {
            self.output.idle();
            self.active = false;
        }
    }

    pub fn set_ma(&mut self, milliamps: f64) {
        // Reject non-finite requests before clamping. Otherwise positive infinity
        // would request the maximum current.
        if !milliamps.is_finite() {
            self.disable();
            return;
        }
        let raw = (milliamps.clamp(0.0, MAX_CURRENT_MA) * 4095.0 / MAX_CURRENT_MA).round() as u16;
        if raw == 0 {
            self.disable();
            return;
        }
        if !self.active {
            // A stale DAC code triggers a panic and MCU reset while PA4 is still low.
            assert!(self.output.zero_loaded());
            self.output.enable();
            self.active = true;
        }
        self.output.write(raw);
    }
}

impl Drop for CurrentDac<'_> {
    fn drop(&mut self) {
        self.disable();
    }
}

mod hardware {
    use super::{DAC1, PA4, Peri};
    use embassy_stm32::{
        gpio::{Flex, Speed},
        pac, rcc,
    };

    // DAC1 OUT1 and PA4 must change modes together.
    // This driver assumes exclusive control of DAC1 and PA4. We retain
    // both handles, but other code can still reset DAC1 through RCC
    // or write registers directly through the PAC.
    pub(super) struct Output<'a> {
        _dac: Peri<'a, DAC1>,
        pin: Flex<'a>,
    }

    impl<'a> Output<'a> {
        pub(super) fn new(dac: Peri<'a, DAC1>, pin: Peri<'a, PA4>) -> Self {
            // Keep the register clock running even when the channel is disabled.
            rcc::enable_and_reset::<DAC1>();
            let mut output = Self {
                _dac: dac,
                pin: Flex::new(pin),
            };
            output.idle();
            output
        }
    }

    impl Output<'_> {
        pub(super) fn write(&mut self, code: u16) {
            pac::DAC1.dhr12r(0).write(|r| r.set_dhr(code));
        }

        fn channel(&mut self, on: bool) {
            pac::DAC1.cr().modify(|r| r.set_en(0, on));
            // If the enable bit disagrees, the panic handler resets the MCU.
            assert_eq!(pac::DAC1.cr().read().en(0), on);
        }

        fn low(&mut self) {
            self.pin.set_low();
            self.pin.set_as_output(Speed::Low);
        }

        #[inline(always)]
        pub(super) fn idle(&mut self) {
            // The buffered DAC can drive tens of millivolts at code zero.
            // Clear the setpoint, disable the channel, then drive PA4 low.
            self.write(0);
            self.channel(false);
            self.low();
        }

        pub(super) fn zero_loaded(&self) -> bool {
            pac::DAC1.dor(0).read().dor() == 0
        }

        pub(super) fn enable(&mut self) {
            self.pin.set_as_analog();
            self.channel(true);
        }
    }
}
