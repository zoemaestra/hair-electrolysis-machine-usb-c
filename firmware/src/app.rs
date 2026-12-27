use core::{fmt::Write, sync::atomic::Ordering};

use arrayvec::ArrayString;
use embassy_stm32::{
    Peri,
    gpio::Pin,
    i2c::{I2c, Master},
    mode::Async,
};
use embassy_time::{Duration, Instant};
use embedded_graphics::{
    Drawable,
    mono_font::{
        MonoTextStyle,
        ascii::{FONT_6X10, FONT_8X13},
    },
    pixelcolor::BinaryColor,
    prelude::{DrawTarget, Point, Size},
    primitives::Rectangle,
    text::{Alignment, Baseline, Text, TextStyleBuilder},
};
use embedded_text::{
    TextBox,
    alignment::HorizontalAlignment,
    style::{HeightMode, TextBoxStyleBuilder},
};
use num_traits::float::FloatCore;
use ssd1306::{
    I2CDisplayInterface, Ssd1306Async,
    mode::{BufferedGraphicsModeAsync, DisplayConfigAsync},
    prelude::{DisplayRotation, I2CInterface},
    size::DisplaySize128x64,
};

use crate::{
    button::Button,
    buzzer::{BUZZER_COMMAND_CHANNEL, BuzzerCommand},
    gui::{
        dialog::Dialog, menu::Menu, run_view::RunView, self_test_results::SelfTestResults,
        settings::Settings,
    },
    output_handler::{OutputHandler, RunAbortReason, RunParams},
    safety::USB_CONNECTED,
    settings::{MAX_CURRENT_UA, RAMP_TIME_MS, TARGET_LYE_LU},
};

type MyDisplay<'a> = Ssd1306Async<
    I2CInterface<I2c<'a, Async, Master>>,
    DisplaySize128x64,
    BufferedGraphicsModeAsync<DisplaySize128x64>,
>;

pub struct App<'a> {
    battery_reading: Option<BatteryReading>,
    current_view: View,
    completion_flash_until: Option<Instant>,
    display: MyDisplay<'a>,
    btn_ok: Button<'a>,
}

struct BatteryReading {
    voltage: f64,
    percent: u8,
    shown_at: Instant,
}

impl BatteryReading {
    fn update(reading: &mut Option<Self>, sample: f64, now: Instant) {
        // The switched battery rail can briefly read near zero as it turns off.
        if sample < 2.0 {
            return;
        }

        // Update the average on each sample (about every 100 ms while idle).
        let voltage = reading
            .as_ref()
            .map_or(sample, |previous| previous.voltage * 0.95 + sample * 0.05);
        const EMPTY_VOLTS: f64 = 3.3;
        const FULL_VOLTS: f64 = 4.2;
        let fraction = (voltage - EMPTY_VOLTS) / (FULL_VOLTS - EMPTY_VOLTS);
        let estimate = fraction.clamp(0.0, 1.0) * 100.0;
        let percent = estimate.round() as u8;

        if let Some(previous) = reading {
            previous.voltage = voltage;
            // Apply hysteresis before rounding so noise at a boundary does not
            // alternate between adjacent values. Let the endpoints reach 0 and 100.
            if previous.percent != percent
                && now - previous.shown_at >= Duration::from_secs(2)
                && (percent == 0
                    || percent == 100
                    || (estimate - f64::from(previous.percent)).abs() >= 1.5)
            {
                previous.percent = percent;
                previous.shown_at = now;
            }
        } else {
            *reading = Some(Self {
                voltage,
                percent,
                shown_at: now,
            });
        }
    }
}

impl<'a> App<'a> {
    pub fn new(i2c: I2c<'a, Async, Master>, btn_ok: Peri<'a, impl Pin>) -> Self {
        let display = Ssd1306Async::new(
            I2CDisplayInterface::new(i2c),
            DisplaySize128x64,
            DisplayRotation::Rotate0,
        )
        .into_buffered_graphics_mode();
        Self {
            battery_reading: None,
            current_view: View::main_menu(),
            completion_flash_until: None,
            display,
            btn_ok: Button::new(btn_ok),
        }
    }

    pub async fn set_awake(&mut self, awake: bool) {
        self.completion_flash_until = None;
        if awake {
            self.btn_ok.discard_pending_press();
            self.battery_reading = None;
            self.current_view = View::main_menu();
            self.display.init().await.unwrap();
        } else if self.display.set_display_on(false).await.is_err() {
            // Charging can also be used with the display disconnected.
            defmt::warn!("Could not turn off OLED for charging");
        }
    }

    pub async fn scroll(&mut self, delta: i32) {
        if delta != 0 {
            let _ = BUZZER_COMMAND_CHANNEL.try_send(BuzzerCommand::CLICK);
        }
        self.current_view.scroll(delta);
    }

    pub async fn render(&mut self) {
        if self.btn_ok.clicked() {
            self.click().await;
        }

        if matches!(self.current_view, View::Run(_))
            && let Some(reason) = OutputHandler::run_aborted()
        {
            self.current_view = match reason {
                RunAbortReason::LowBattery => View::low_battery_error(),
                RunAbortReason::Stopped => View::main_menu(),
            };
            self.completion_flash_until = None;
        }

        if OutputHandler::take_treatment_completed() && matches!(self.current_view, View::Run(_)) {
            self.display.clear(BinaryColor::On).unwrap();
            self.display.flush().await.unwrap();
            self.completion_flash_until = Some(Instant::now() + Duration::from_millis(800));
        }
        if self
            .completion_flash_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        self.completion_flash_until = None;

        let character_style = MonoTextStyle::new(&FONT_8X13, BinaryColor::On);
        let textbox_style = TextBoxStyleBuilder::new()
            .height_mode(HeightMode::FitToText)
            .alignment(HorizontalAlignment::Justified)
            .paragraph_spacing(6)
            .build();
        self.display.clear_buffer();

        let maybe_title = self.current_view.render(&mut self.display).await;
        let title = maybe_title
            .as_ref()
            .map(|x| x.as_str())
            .unwrap_or("meow :3");
        TextBox::with_textbox_style(
            title,
            Rectangle::new(Point::new(0, 0), Size::new(104, 0)),
            character_style,
            textbox_style,
        )
        .draw(&mut self.display)
        .unwrap();
        self.draw_battery_status();
        self.display.flush().await.unwrap();
    }

    async fn click(&mut self) {
        match &mut self.current_view {
            View::MainMenu(menu) => match menu.selection() {
                0 => {
                    // Start
                    if self.usb_connected() {
                        BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::ERROR).await;
                        self.current_view = View::usb_connected_error();
                    } else {
                        self.current_view = View::Run(RunView::new());
                        OutputHandler::run(RunParams {
                            lye_units: TARGET_LYE_LU.load(Ordering::Relaxed) as f64,
                            max_current_ma: MAX_CURRENT_UA.load(Ordering::Relaxed) as f64 / 1000.0,
                            ramp_time_ms: RAMP_TIME_MS.load(Ordering::Relaxed),
                        })
                        .await;
                    }
                }
                1 => {
                    // Self test
                    BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                    self.current_view = View::self_test_preamble();
                }
                2 => {
                    // Settings
                    BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                    self.current_view = View::settings_menu();
                }
                _ => unreachable!(),
            },
            View::MainMenuError(_) => self.current_view = View::main_menu(),
            View::Run(_) => {
                OutputHandler::abort_run();
                let _ = BUZZER_COMMAND_CHANNEL.try_send(BuzzerCommand::CANCEL);
            }
            View::SelfTestPreamble(_) => {
                BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                self.self_test().await;
            }
            View::SelfTestResults(_) => self.current_view = View::main_menu(),
            View::SettingsMenu(menu) => match menu.selection() {
                0 => {
                    // Electrolysis
                    BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                    self.current_view = View::electrolysis_settings();
                }
                1 => {
                    // About
                    BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                    self.current_view = View::about();
                }
                2 => {
                    // Back
                    BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                    self.current_view = View::main_menu();
                }
                _ => unreachable!(),
            },
            View::ElectrolysisSettings(settings) => {
                if settings.click().await {
                    self.current_view = View::settings_menu();
                }
            }
            View::About(_) => {
                BUZZER_COMMAND_CHANNEL.send(BuzzerCommand::OK).await;
                self.current_view = View::settings_menu();
            }
        }
    }

    async fn self_test(&mut self) {
        OutputHandler::self_test().await;
        self.current_view = match OutputHandler::self_test_results().await {
            Some(results) => View::SelfTestResults(results),
            None => View::main_menu(),
        };
    }

    fn draw_battery_status(&mut self) {
        if let Some(sample) = OutputHandler::battery_voltage() {
            BatteryReading::update(&mut self.battery_reading, sample, Instant::now());
        }

        let mut label = ArrayString::<4>::new();
        if self.usb_connected() {
            label.push_str("CRG");
        } else if let Some(reading) = &self.battery_reading {
            write!(&mut label, "{}%", reading.percent).unwrap();
        } else {
            label.push_str("--%");
        }

        Text::with_text_style(
            &label,
            Point::new(127, 1),
            MonoTextStyle::new(&FONT_6X10, BinaryColor::On),
            TextStyleBuilder::new()
                .alignment(Alignment::Right)
                .baseline(Baseline::Top)
                .build(),
        )
        .draw(&mut self.display)
        .unwrap();
    }

    fn usb_connected(&self) -> bool {
        USB_CONNECTED.load(Ordering::Relaxed)
    }
}

enum View {
    MainMenu(Menu<3>),
    MainMenuError(Dialog),
    Run(RunView),
    SelfTestPreamble(Dialog),
    SelfTestResults(SelfTestResults),
    SettingsMenu(Menu<3>),
    ElectrolysisSettings(Settings),
    About(Dialog),
}

impl View {
    fn main_menu() -> Self {
        Self::MainMenu(Menu::new(["Start", "Self-test", "Settings"]))
    }
    fn usb_connected_error() -> Self {
        Self::MainMenuError(Dialog::new(
            "Cannot start when USB is connected! This is for safety.",
        ))
    }
    fn low_battery_error() -> Self {
        Self::MainMenuError(Dialog::new(
            "Battery must be at least 3.40 V for treatment.",
        ))
    }
    fn self_test_preamble() -> Self {
        Self::SelfTestPreamble(Dialog::new(
            "Disconnect the probe from the body of the device, then press OK\nFor accurate results, run while charging",
        ))
    }
    fn settings_menu() -> Self {
        Self::SettingsMenu(Menu::new(["Electrolysis", "About", "Back"]))
    }
    fn electrolysis_settings() -> Self {
        Self::ElectrolysisSettings(Settings::new())
    }
    fn about() -> Self {
        Self::About(Dialog::new(
            "Zoemaestra's DIY hair electrolysis machine\nhttps://imzoe.me\nBased on n3tcat's design",
        ))
    }

    fn scroll(&mut self, delta: i32) {
        match self {
            Self::MainMenu(menu) | Self::SettingsMenu(menu) => menu.scroll(delta),
            Self::ElectrolysisSettings(settings) => settings.scroll(delta.try_into().unwrap_or(0)),
            _ => {}
        }
    }

    async fn render<E: core::fmt::Debug, D: DrawTarget<Color = BinaryColor, Error = E>>(
        &mut self,
        display: &mut D,
    ) -> Option<ArrayString<12>> {
        match self {
            Self::MainMenu(menu) => {
                menu.render(display);
                Some("Main menu".try_into().unwrap())
            }
            Self::MainMenuError(dialog) => {
                dialog.render(display);
                Some("Wuh-oh!".try_into().unwrap())
            }
            Self::SelfTestPreamble(dialog) => {
                dialog.render(display);
                Some("Self-test".try_into().unwrap())
            }
            Self::SelfTestResults(results) => {
                results.render(display);
                Some("Self-test".try_into().unwrap())
            }
            Self::Run(run_view) => Some(run_view.render(display).await),
            Self::SettingsMenu(menu) => {
                menu.render(display);
                Some("Settings".try_into().unwrap())
            }
            Self::ElectrolysisSettings(settings) => {
                settings.render(display);
                Some("Electrolysis".try_into().unwrap())
            }
            Self::About(dialog) => {
                dialog.render(display);
                Some("About".try_into().unwrap())
            }
        }
    }
}
