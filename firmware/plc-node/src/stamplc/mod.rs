//! The M5Stack StamPLC: an ESP32-S3 with isolated inputs, relays and a screen.
//!
//! | Address | Terminal | What |
//! |---|---|---|
//! | `%IX0.0`–`%IX0.7` | IN1–IN8 | isolated inputs (5–36 V DC): TRUE when powered |
//! | `%IX1.0`–`%IX1.2` | buttons A, B, C | the front buttons: TRUE while pressed |
//! | `%IW0` | | the supply voltage, in millivolts |
//! | `%IW1` | | the board's temperature, in tenths of a degree Celsius |
//! | `%QX0.0`–`%QX0.3` | relays 1–4 | relays: TRUE closes the contact |
//!
//! The inputs and relays sit on an AW9523 I/O chip (I²C 0x59), the buttons, the status light
//! and the screen's backlight on a PI4IOE5V6408 (0x43). The supply is measured by an INA226
//! (0x40) and the temperature by an LM75B (0x48), all on the internal I²C bus (GPIO 13 and 15).
//! The wiring comes from M5Stack's own libraries (M5StamPLC, M5Unified, M5GFX).

mod display;

#[cfg(not(esp_idf_esp_console_usb_serial_jtag))]
compile_error!(
    "the StamPLC needs its console on USB: build with \
     ESP_IDF_SDKCONFIG_DEFAULTS=\"sdkconfig.defaults;sdkconfig.stamplc\" cargo build --features stamplc"
);

use std::time::{Duration, Instant};

use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::mono_font::ascii::{FONT_9X15, FONT_10X20};
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{PrimitiveStyle, PrimitiveStyleBuilder, Rectangle};
use embedded_graphics::text::{Baseline, Text};
use enbygg_plc_node::IoPoint;
use esp_idf_svc::hal::adc::ADC1;
use esp_idf_svc::hal::delay::BLOCK;
use esp_idf_svc::hal::gpio::{Output, PinDriver, Pins};
use esp_idf_svc::hal::i2c::{I2C0, I2cConfig, I2cDriver};
use esp_idf_svc::hal::spi::SPI2;
use esp_idf_svc::hal::uart::UART1;
use esp_idf_svc::hal::units::FromValueType;

use crate::screen::{BoardOptions, Screen};

pub const BOARD: &str = "m5stack-stamplc";

const AW9523: u8 = 0x59;
const PI4IO: u8 = 0x43;
const INA226: u8 = 0x40;
const LM75B: u8 = 0x48;

/// The AW9523 bits of IN1–IN8 (port 0 is bits 0–7, port 1 bits 8–15).
const INPUT_BITS: [u8; 8] = [4, 5, 6, 7, 12, 13, 14, 15];
const INPUTS: [&str; 8] = [
    "%IX0.0", "%IX0.1", "%IX0.2", "%IX0.3", "%IX0.4", "%IX0.5", "%IX0.6", "%IX0.7",
];
/// The relays are AW9523 bits 0–3.
const RELAYS: [&str; 4] = ["%QX0.0", "%QX0.1", "%QX0.2", "%QX0.3"];
/// The buttons on the PI4IOE5V6408 (bit, address), low while pressed.
const BUTTONS: [(u8, &str, &str); 3] = [
    (2, "%IX1.0", "button A"),
    (1, "%IX1.1", "button B"),
    (0, "%IX1.2", "button C"),
];
/// The PI4IOE5V6408's pins for the status light (low = on) and the backlight (low = on).
const LED_BLUE: u8 = 4;
const LED_GREEN: u8 = 5;
const LED_RED: u8 = 6;
const BACKLIGHT: u8 = 7;

/// Reads that must agree before a digital input changes (debouncing, at the loop's ~5 ms).
const STABLE_READS: u8 = 4;
/// Changes smaller than these are noise: millivolts of supply, tenths of a degree.
const SUPPLY_STEP: f64 = 100.0;
const TEMP_STEP: f64 = 5.0;
/// The screen is drawn at most this often.
const DRAW_EVERY: Duration = Duration::from_millis(250);

const RUST: Rgb565 = Rgb565::new(0xB7 >> 3, 0x41 >> 2, 0x0E >> 3);
const GREEN: Rgb565 = Rgb565::new(0x2E >> 3, 0xC4 >> 2, 0x6A >> 3);
const RED: Rgb565 = Rgb565::new(0xF0 >> 3, 0x4A >> 2, 0x3A >> 3);
const GREY: Rgb565 = Rgb565::new(0x80 >> 3, 0x80 >> 2, 0x80 >> 3);
const DIM: Rgb565 = Rgb565::new(0x30 >> 3, 0x30 >> 2, 0x30 >> 3);

struct Debounced {
    addr: &'static str,
    value: bool,
    pending: bool,
    count: u8,
}

impl Debounced {
    fn new(addr: &'static str, value: bool) -> Self {
        Self {
            addr,
            value,
            pending: value,
            count: 0,
        }
    }

    /// The new value once it has been stable for long enough.
    fn update(&mut self, now: bool) -> Option<bool> {
        if now == self.value {
            self.count = 0;
            return None;
        }
        if now != self.pending {
            self.pending = now;
            self.count = 0;
        }
        self.count += 1;
        if self.count >= STABLE_READS {
            self.value = now;
            self.count = 0;
            return Some(now);
        }
        None
    }
}

pub struct Board {
    i2c: I2cDriver<'static>,
    /// IN1–IN8, then the buttons.
    inputs: Vec<Debounced>,
    relays: u8,
    supply: f64,
    temp: f64,
    invert: bool,
    display: Option<display::Display>,
    shown: Option<Screen>,
    dirty: bool,
    last_draw: Instant,
    read_failed: bool,
    // Held high for as long as the node runs: GPIO 3 also resets the I/O chips, GPIO 10 is the
    // SD card's chip select.
    _lcd_reset: PinDriver<'static, Output>,
    _sd_cs: PinDriver<'static, Output>,
    /// The PWR-485 connector: a SIT3088 transceiver on GPIO 0 (TX), 39 (RX) and 46 (DE).
    pub rs485: Option<crate::rs485::Port>,
}

impl Board {
    pub fn new(
        pins: Pins,
        _adc1: ADC1<'static>,
        i2c0: I2C0<'static>,
        spi2: SPI2<'static>,
        uart1: UART1<'static>,
        options: BoardOptions,
    ) -> Result<Self, String> {
        let e = |e: esp_idf_svc::sys::EspError| e.to_string();
        // GPIO 0 is also the boot-mode pin; as the idle-high TX line it stays high, as booting
        // needs.
        let rs485 = match crate::rs485::spawn(
            uart1,
            pins.gpio0,
            pins.gpio39,
            pins.gpio46,
            "PWR-485 (GPIO 0 TX, 39 RX, 46 DE)",
        ) {
            Ok(p) => Some(p),
            Err(err) => {
                log::warn!("{err}");
                None
            }
        };
        let mut lcd_reset = PinDriver::output(pins.gpio3).map_err(e)?;
        lcd_reset.set_high().map_err(e)?;
        let mut sd_cs = PinDriver::output(pins.gpio10).map_err(e)?;
        sd_cs.set_high().map_err(e)?;
        std::thread::sleep(Duration::from_millis(20));

        let config = I2cConfig::new().baudrate(400.kHz().into());
        let i2c = I2cDriver::new(i2c0, pins.gpio13, pins.gpio15, &config).map_err(e)?;
        let mut board = Self {
            i2c,
            inputs: Vec::new(),
            relays: 0,
            supply: f64::NAN,
            temp: f64::NAN,
            invert: options.invert_inputs,
            display: None,
            shown: None,
            dirty: true,
            last_draw: Instant::now(),
            read_failed: false,
            _lcd_reset: lcd_reset,
            _sd_cs: sd_cs,
            rs485,
        };
        board.setup_relays_and_inputs()?;
        if let Err(err) = board.setup_front() {
            log::warn!("buttons and status light: {err}");
        }
        let (raw, buttons) = board.read_digital().unwrap_or((0, 0));
        for (i, addr) in INPUTS.iter().enumerate() {
            let on = board.input_on(raw, i);
            board.inputs.push(Debounced::new(addr, on));
        }
        for (bit, addr, _) in BUTTONS {
            board
                .inputs
                .push(Debounced::new(addr, buttons & (1 << bit) == 0));
        }
        board.read_analog();
        match display::Display::new(
            spi2,
            pins.gpio7,
            pins.gpio8,
            pins.gpio9,
            pins.gpio12,
            pins.gpio6,
            options.flip_display,
        ) {
            Ok(d) => board.display = Some(d),
            Err(err) => log::warn!("screen: {err}"),
        }
        Ok(board)
    }

    /// The relays off, then the AW9523's pins as relays and inputs.
    fn setup_relays_and_inputs(&mut self) -> Result<(), String> {
        let id = self.read(AW9523, 0x10).map_err(|_| {
            "the StamPLC's I/O chip (AW9523, I²C 0x59) does not answer: is this a StamPLC?"
                .to_string()
        })?;
        if id != 0x23 {
            return Err(format!(
                "the chip at I²C 0x59 says it is {id:#04x}, not an AW9523 (0x23)"
            ));
        }
        // Outputs low before any pin becomes an output.
        self.write(AW9523, 0x02, 0x00)?;
        self.write(AW9523, 0x03, 0x00)?;
        // Port 0 push-pull (general control, bit 4).
        let gcr = self.read(AW9523, 0x11)?;
        self.write(AW9523, 0x11, gcr | 0x10)?;
        // All pins plain GPIO, not LED drivers.
        self.write(AW9523, 0x12, 0xFF)?;
        self.write(AW9523, 0x13, 0xFF)?;
        // No interrupts.
        self.write(AW9523, 0x06, 0xFF)?;
        self.write(AW9523, 0x07, 0xFF)?;
        // Direction (1 = input): bits 0–3 relays, everything else inputs.
        self.write(AW9523, 0x04, 0xF0)?;
        self.write(AW9523, 0x05, 0xFF)?;
        Ok(())
    }

    /// The PI4IOE5V6408: buttons in with pull-ups, the backlight on, the status light off.
    fn setup_front(&mut self) -> Result<(), String> {
        self.read(PI4IO, 0x01)?;
        let outputs = (1 << LED_BLUE) | (1 << LED_GREEN) | (1 << LED_RED) | (1 << BACKLIGHT);
        let buttons = 0b0000_0111;
        // Output levels: all low (the light and the backlight are on when low and driven).
        self.update(PI4IO, 0x05, outputs, 0)?;
        // Direction: 1 = output.
        self.update(PI4IO, 0x03, outputs | buttons, outputs)?;
        // Pulls: on for the buttons (up) and the backlight (down).
        self.update(PI4IO, 0x0D, buttons | (1 << BACKLIGHT), buttons)?;
        self.update(
            PI4IO,
            0x0B,
            buttons | (1 << BACKLIGHT),
            buttons | (1 << BACKLIGHT),
        )?;
        // High impedance: the status light off, the backlight and the buttons active.
        let light = (1 << LED_BLUE) | (1 << LED_GREEN) | (1 << LED_RED);
        self.update(PI4IO, 0x07, outputs | buttons, light)?;
        Ok(())
    }

    fn read(&mut self, chip: u8, reg: u8) -> Result<u8, String> {
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(chip, &[reg], &mut buf, BLOCK)
            .map_err(|e| format!("I²C {chip:#04x}: {e}"))?;
        Ok(buf[0])
    }

    fn read16(&mut self, chip: u8, reg: u8) -> Result<u16, String> {
        let mut buf = [0u8; 2];
        self.i2c
            .write_read(chip, &[reg], &mut buf, BLOCK)
            .map_err(|e| format!("I²C {chip:#04x}: {e}"))?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write(&mut self, chip: u8, reg: u8, value: u8) -> Result<(), String> {
        self.i2c
            .write(chip, &[reg, value], BLOCK)
            .map_err(|e| format!("I²C {chip:#04x}: {e}"))
    }

    /// Sets the bits in `mask` to those in `value`, leaving the others.
    fn update(&mut self, chip: u8, reg: u8, mask: u8, value: u8) -> Result<(), String> {
        let old = self.read(chip, reg)?;
        self.write(chip, reg, (old & !mask) | (value & mask))
    }

    /// The AW9523's 16 input bits, and the PI4IOE5V6408's input byte.
    fn read_digital(&mut self) -> Result<(u16, u8), String> {
        let p0 = self.read(AW9523, 0x00)?;
        let p1 = self.read(AW9523, 0x01)?;
        let buttons = self.read(PI4IO, 0x0F).unwrap_or(0xFF);
        Ok((u16::from(p1) << 8 | u16::from(p0), buttons))
    }

    fn input_on(&self, raw: u16, i: usize) -> bool {
        (raw & (1 << INPUT_BITS[i]) != 0) != self.invert
    }

    fn read_analog(&mut self) -> Vec<(String, f64)> {
        let mut changed = Vec::new();
        // INA226 bus voltage: 1.25 mV a step.
        if let Ok(raw) = self.read16(INA226, 0x02) {
            let mv = (f64::from(raw) * 1.25).round();
            if !self.supply.is_finite() || (mv - self.supply).abs() >= SUPPLY_STEP {
                self.supply = mv;
                changed.push(("%IW0".to_string(), mv));
            }
        }
        // LM75B: 11 bits, 0.125 °C a step, in the top of the word.
        if let Ok(raw) = self.read16(LM75B, 0x00) {
            let tenths = (f64::from((raw as i16) >> 5) * 1.25).round();
            if !self.temp.is_finite() || (tenths - self.temp).abs() >= TEMP_STEP {
                self.temp = tenths;
                changed.push(("%IW1".to_string(), tenths));
            }
        }
        if !changed.is_empty() {
            self.dirty = true;
        }
        changed
    }

    /// What the node tells enbygg about its pins.
    pub fn io(&self) -> Vec<IoPoint> {
        let mut out = Vec::new();
        for (i, addr) in INPUTS.iter().enumerate() {
            let n = i + 1;
            out.push(IoPoint::new(addr, &format!("input {n}"), &format!("IN{n}")));
        }
        for (_, addr, name) in BUTTONS {
            out.push(IoPoint::new(addr, name, "front"));
        }
        out.push(IoPoint::new("%IW0", "supply voltage (mV)", "INA226"));
        out.push(IoPoint::new("%IW1", "board temperature (0.1 °C)", "LM75B"));
        for (i, addr) in RELAYS.iter().enumerate() {
            let n = i + 1;
            out.push(IoPoint::new(
                addr,
                &format!("relay {n}"),
                &format!("relay {n}"),
            ));
        }
        out
    }

    /// Every input's value now, for the first scan.
    pub fn snapshot(&self) -> Vec<(String, f64)> {
        let mut v: Vec<(String, f64)> = self
            .inputs
            .iter()
            .map(|p| (p.addr.to_string(), f64::from(u8::from(p.value))))
            .collect();
        if self.supply.is_finite() {
            v.push(("%IW0".into(), self.supply));
        }
        if self.temp.is_finite() {
            v.push(("%IW1".into(), self.temp));
        }
        v
    }

    /// Inputs that changed since the last call.
    pub fn poll(&mut self, analog_too: bool) -> Vec<(String, f64)> {
        let mut changed = Vec::new();
        match self.read_digital() {
            Ok((raw, buttons)) => {
                if self.read_failed {
                    log::info!("the I/O chip answers again");
                    self.read_failed = false;
                }
                for i in 0..INPUTS.len() {
                    let on = self.input_on(raw, i);
                    if let Some(v) = self.inputs[i].update(on) {
                        changed.push((self.inputs[i].addr.to_string(), f64::from(u8::from(v))));
                    }
                }
                for (j, (bit, _, _)) in BUTTONS.iter().enumerate() {
                    let p = &mut self.inputs[INPUTS.len() + j];
                    if let Some(v) = p.update(buttons & (1 << bit) == 0) {
                        changed.push((p.addr.to_string(), f64::from(u8::from(v))));
                    }
                }
            }
            Err(err) => {
                if !self.read_failed {
                    log::error!("cannot read the inputs: {err}");
                    self.read_failed = true;
                }
            }
        }
        if analog_too {
            changed.extend(self.read_analog());
        }
        if !changed.is_empty() {
            self.dirty = true;
        }
        changed
    }

    pub fn set(&mut self, addr: &str, value: f64) {
        let Some(i) = RELAYS.iter().position(|a| *a == addr) else {
            return;
        };
        let bit = 1u8 << i;
        let relays = if value != 0.0 {
            self.relays | bit
        } else {
            self.relays & !bit
        };
        match self.write(AW9523, 0x02, relays) {
            Ok(()) => {
                self.relays = relays;
                self.dirty = true;
            }
            Err(err) => log::error!("{addr}: {err}"),
        }
    }

    /// Draws the screen when something on it changed, at most a few times a second.
    pub fn show(&mut self, screen: &Screen) {
        if self.shown.as_ref() != Some(screen) {
            if self.shown.as_ref().map(|s| &s.state) != Some(&screen.state) {
                self.status_light(&screen.state);
            }
            self.shown = Some(screen.clone());
            self.dirty = true;
        }
        if !self.dirty || self.last_draw.elapsed() < DRAW_EVERY {
            return;
        }
        self.dirty = false;
        self.last_draw = Instant::now();
        let inputs: Vec<bool> = self.inputs.iter().map(|p| p.value).collect();
        let (relays, supply, temp) = (self.relays, self.supply, self.temp);
        if let Some(d) = self.display.as_mut() {
            draw(d, screen, &inputs, relays, supply, temp);
            if let Err(err) = d.flush() {
                log::warn!("screen: {err}");
            }
        }
    }

    /// Green running, red faulted, blue stopped or without a program.
    fn status_light(&mut self, state: &str) {
        let on = match state {
            "running" => LED_GREEN,
            "faulted" => LED_RED,
            _ => LED_BLUE,
        };
        let light = (1 << LED_BLUE) | (1 << LED_GREEN) | (1 << LED_RED);
        if let Err(err) = self.update(PI4IO, 0x07, light, light & !(1 << on)) {
            log::warn!("status light: {err}");
        }
    }
}

fn draw(d: &mut display::Display, s: &Screen, inputs: &[bool], relays: u8, supply: f64, temp: f64) {
    let _ = d.clear(Rgb565::BLACK);
    let big = MonoTextStyle::new(&FONT_10X20, Rgb565::WHITE);
    let text = |c| MonoTextStyle::new(&FONT_9X15, c);
    let at = |x, y| Point::new(x, y);

    // The name on a rust bar.
    let _ = Rectangle::new(at(0, 0), Size::new(240, 24))
        .into_styled(PrimitiveStyle::with_fill(RUST))
        .draw(d);
    let _ = Text::with_baseline(&cut(&s.name, 23), at(4, 2), big, Baseline::Top).draw(d);

    // The program and its state.
    let (word, colour) = match s.state.as_str() {
        "running" => ("Running", GREEN),
        "faulted" => ("Faulted", RED),
        "stopped" => ("Stopped", GREY),
        "no_program" => ("No program", GREY),
        _ => ("Starting", GREY),
    };
    let _ = Text::with_baseline(word, at(4, 29), text(colour), Baseline::Top).draw(d);
    if let Some(p) = &s.program {
        let x = 4 + 9 * (word.len() as i32 + 1);
        let room = 26 - word.len() - 1;
        let _ = Text::with_baseline(&cut(p, room), at(x, 29), text(Rgb565::WHITE), Baseline::Top)
            .draw(d);
    }
    let note = match (&s.error, s.forced) {
        (Some(e), _) => Some((cut(e, 26), RED)),
        (None, n) if n > 0 => Some((
            format!("{n} pin{} forced", if n == 1 { "" } else { "s" }),
            RED,
        )),
        _ => None,
    };
    let net = match (&s.ip, s.broker) {
        (Some(_), true) if !s.secured => ("enbygg: no key set".to_string(), RED),
        (Some(_), true) => ("Connected to enbygg".to_string(), GREY),
        (Some(ip), false) => (format!("{ip}, no enbygg"), GREY),
        (None, _) => ("No Wi-Fi".to_string(), GREY),
    };
    let (line, colour) = note.unwrap_or(net);
    let _ = Text::with_baseline(&line, at(4, 46), text(colour), Baseline::Top).draw(d);

    // The inputs and the relays, as lamps.
    let lamp = |d: &mut display::Display, x: i32, y: i32, on: bool| {
        let style = PrimitiveStyleBuilder::new()
            .fill_color(if on { GREEN } else { DIM })
            .build();
        let _ = Rectangle::new(at(x, y), Size::new(16, 14))
            .into_styled(style)
            .draw(d);
    };
    let _ = Text::with_baseline("In", at(4, 69), text(GREY), Baseline::Top).draw(d);
    for (i, on) in inputs.iter().take(8).enumerate() {
        lamp(d, 58 + 21 * i as i32, 69, *on);
    }
    let _ = Text::with_baseline("Relay", at(4, 90), text(GREY), Baseline::Top).draw(d);
    for i in 0..4 {
        lamp(d, 58 + 21 * i, 90, relays & (1 << i) != 0);
    }
    let pressed: Vec<&str> = ["A", "B", "C"]
        .iter()
        .zip(inputs.iter().skip(8))
        .filter(|(_, on)| **on)
        .map(|(b, _)| *b)
        .collect();
    if !pressed.is_empty() {
        let _ = Text::with_baseline(
            &pressed.join(" "),
            at(150, 90),
            text(Rgb565::WHITE),
            Baseline::Top,
        )
        .draw(d);
    }

    // Supply and temperature.
    let mut info = Vec::new();
    if supply.is_finite() {
        info.push(format!("{:.1} V", supply / 1000.0));
    }
    if temp.is_finite() {
        info.push(format!("{:.1} C", temp / 10.0));
    }
    let _ = Text::with_baseline(&info.join("   "), at(4, 116), text(GREY), Baseline::Top).draw(d);
}

/// At most `n` characters.
fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('~');
        t
    }
}
