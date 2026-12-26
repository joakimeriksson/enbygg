//! The board's pins, as the program sees them: a generic ESP32-S3 profile, or with the
//! `relay1ch` feature the Waveshare ESP32-S3-Relay-1CH.
//!
//! Generic ESP32-S3:
//!
//! | Address | Pin | What |
//! |---|---|---|
//! | `%IX0.0`–`%IX0.3` | GPIO 4–7 | inputs, pulled up: TRUE when closed to ground (a button, a contact) |
//! | `%IW0`, `%IW1` | GPIO 1, 2 (ADC1) | analog inputs in millivolts, 0–3100 |
//! | `%QX0.0`–`%QX0.3` | GPIO 10–13 | outputs: a relay driver, an LED |
//!
//! Waveshare ESP32-S3-Relay-1CH (pins from Waveshare's demo code, `WS_GPIO.h`):
//!
//! | Address | Pin | What |
//! |---|---|---|
//! | `%IX0.0`, `%IX0.1` | GPIO 1, 2 | the side header's IO pins, pulled up: TRUE when closed to ground |
//! | `%IX0.2` | GPIO 0 | the BOOT button: TRUE while pressed |
//! | `%QX0.0` | GPIO 47 | the relay (COM to NO closes) |
//! | RS-485 | GPIO 17 TX, 18 RX, 21 DE | the A+/B- terminals, for Modbus devices |
//!
//! Another board is another table here; the program and enbygg only see the addresses.

use enbygg_plc_node::IoPoint;
use esp_idf_svc::hal::adc::ADC1;
#[cfg(not(feature = "relay1ch"))]
use esp_idf_svc::hal::adc::{
    ADCU1,
    attenuation::DB_12,
    oneshot::config::{AdcChannelConfig, Calibration},
    oneshot::{AdcChannelDriver, AdcDriver},
};
use esp_idf_svc::hal::gpio::{Input, Output, PinDriver, Pins, Pull};
use esp_idf_svc::hal::i2c::I2C0;
use esp_idf_svc::hal::spi::SPI2;
use esp_idf_svc::hal::uart::UART1;

use crate::screen::{BoardOptions, Screen};

#[cfg(not(feature = "relay1ch"))]
pub const BOARD: &str = "esp32s3";
#[cfg(feature = "relay1ch")]
pub const BOARD: &str = "waveshare-esp32s3-relay-1ch";

/// A change smaller than this, in millivolts, is noise.
const ADC_STEP_MV: f64 = 25.0;
/// Reads that must agree before a digital input changes (debouncing, at the loop's ~5 ms).
const STABLE_READS: u8 = 4;

struct DigitalIn {
    addr: &'static str,
    pin: PinDriver<'static, Input>,
    value: bool,
    pending: bool,
    count: u8,
}

struct AnalogIn {
    addr: &'static str,
    /// Millivolts; each channel is a type of its own, so it is kept as a closure.
    read: Box<dyn FnMut() -> Option<u16>>,
    value: f64,
}

struct DigitalOut {
    addr: &'static str,
    pin: PinDriver<'static, Output>,
}

pub struct Board {
    inputs: Vec<DigitalIn>,
    analog: Vec<AnalogIn>,
    outputs: Vec<DigitalOut>,
    invert: bool,
    /// The RS-485 port, on boards that have one.
    pub rs485: Option<crate::rs485::Port>,
}

impl Board {
    pub fn new(
        pins: Pins,
        adc1: ADC1<'static>,
        _i2c0: I2C0<'static>,
        _spi2: SPI2<'static>,
        uart1: UART1<'static>,
        options: BoardOptions,
    ) -> Result<Self, String> {
        let e = |e: esp_idf_svc::sys::EspError| e.to_string();
        let mut inputs = Vec::new();
        let mut input = |addr: &'static str, pin: PinDriver<'static, Input>| {
            let value = pin.is_low() != options.invert_inputs;
            inputs.push(DigitalIn {
                addr,
                pin,
                value,
                pending: value,
                count: 0,
            });
        };
        #[cfg(feature = "relay1ch")]
        {
            let _ = adc1;
            input("%IX0.0", PinDriver::input(pins.gpio1, Pull::Up).map_err(e)?);
            input("%IX0.1", PinDriver::input(pins.gpio2, Pull::Up).map_err(e)?);
            input("%IX0.2", PinDriver::input(pins.gpio0, Pull::Up).map_err(e)?);
            let mut outputs = Vec::new();
            let mut relay = PinDriver::output(pins.gpio47).map_err(e)?;
            relay.set_low().map_err(e)?;
            outputs.push(DigitalOut {
                addr: "%QX0.0",
                pin: relay,
            });
            let rs485 = match crate::rs485::spawn(
                uart1,
                pins.gpio17,
                pins.gpio18,
                pins.gpio21,
                "RS-485 A+/B- (GPIO 17 TX, 18 RX, 21 DE)",
            ) {
                Ok(port) => Some(port),
                Err(err) => {
                    log::warn!("RS-485 port: {err}");
                    None
                }
            };
            Ok(Self {
                inputs,
                analog: Vec::new(),
                outputs,
                invert: options.invert_inputs,
                rs485,
            })
        }
        #[cfg(not(feature = "relay1ch"))]
        {
            let _ = uart1;
            input("%IX0.0", PinDriver::input(pins.gpio4, Pull::Up).map_err(e)?);
            input("%IX0.1", PinDriver::input(pins.gpio5, Pull::Up).map_err(e)?);
            input("%IX0.2", PinDriver::input(pins.gpio6, Pull::Up).map_err(e)?);
            input("%IX0.3", PinDriver::input(pins.gpio7, Pull::Up).map_err(e)?);
            let outs = [
                pins.gpio10.degrade_output(),
                pins.gpio11.degrade_output(),
                pins.gpio12.degrade_output(),
                pins.gpio13.degrade_output(),
            ];
            Self::generic(pins.gpio1, pins.gpio2, outs, adc1, inputs, e, options)
        }
    }

    #[cfg(not(feature = "relay1ch"))]
    #[allow(clippy::too_many_arguments)]
    fn generic(
        gpio1: esp_idf_svc::hal::gpio::Gpio1<'static>,
        gpio2: esp_idf_svc::hal::gpio::Gpio2<'static>,
        outs: [esp_idf_svc::hal::gpio::AnyOutputPin<'static>; 4],
        adc1: ADC1<'static>,
        inputs: Vec<DigitalIn>,
        e: impl Fn(esp_idf_svc::sys::EspError) -> String + Copy,
        options: BoardOptions,
    ) -> Result<Self, String> {
        let adc: &'static AdcDriver<'static, ADCU1> =
            Box::leak(Box::new(AdcDriver::new(adc1).map_err(e)?));
        let config = AdcChannelConfig {
            attenuation: DB_12,
            calibration: Calibration::Curve,
            ..AdcChannelConfig::new()
        };
        let mut a0 = AdcChannelDriver::new(adc, gpio1, &config).map_err(e)?;
        let mut a1 = AdcChannelDriver::new(adc, gpio2, &config).map_err(e)?;
        let analog = vec![
            AnalogIn {
                addr: "%IW0",
                read: Box::new(move || a0.read().ok()),
                value: f64::NAN,
            },
            AnalogIn {
                addr: "%IW1",
                read: Box::new(move || a1.read().ok()),
                value: f64::NAN,
            },
        ];

        let mut outputs = Vec::new();
        let mut output =
            |addr: &'static str, mut pin: PinDriver<'static, Output>| -> Result<(), String> {
                pin.set_low().map_err(e)?;
                outputs.push(DigitalOut { addr, pin });
                Ok(())
            };
        for (addr, pin) in ["%QX0.0", "%QX0.1", "%QX0.2", "%QX0.3"]
            .into_iter()
            .zip(outs)
        {
            output(addr, PinDriver::output(pin).map_err(e)?)?;
        }
        let mut board = Self {
            inputs,
            analog,
            outputs,
            invert: options.invert_inputs,
            rs485: None,
        };
        board.read_analog();
        Ok(board)
    }

    /// What the node tells enbygg about its pins.
    pub fn io(&self) -> Vec<IoPoint> {
        #[cfg(feature = "relay1ch")]
        let gpio = |addr: &str| match addr {
            "%IX0.0" => "GPIO 1 (side header)",
            "%IX0.1" => "GPIO 2 (side header)",
            "%IX0.2" => "GPIO 0 (BOOT button)",
            "%QX0.0" => "GPIO 47 (relay)",
            _ => "",
        };
        #[cfg(not(feature = "relay1ch"))]
        let gpio = |addr: &str| match addr {
            "%IX0.0" => "GPIO 4",
            "%IX0.1" => "GPIO 5",
            "%IX0.2" => "GPIO 6",
            "%IX0.3" => "GPIO 7",
            "%IW0" => "GPIO 1 (ADC, mV)",
            "%IW1" => "GPIO 2 (ADC, mV)",
            "%QX0.0" => "GPIO 10",
            "%QX0.1" => "GPIO 11",
            "%QX0.2" => "GPIO 12",
            "%QX0.3" => "GPIO 13",
            _ => "",
        };
        let mut out = Vec::new();
        for (i, p) in self.inputs.iter().enumerate() {
            out.push(IoPoint::new(
                p.addr,
                &format!("input {}", i + 1),
                gpio(p.addr),
            ));
        }
        for (i, p) in self.analog.iter().enumerate() {
            out.push(IoPoint::new(
                p.addr,
                &format!("analog {}", i + 1),
                gpio(p.addr),
            ));
        }
        for (i, p) in self.outputs.iter().enumerate() {
            out.push(IoPoint::new(
                p.addr,
                &format!("output {}", i + 1),
                gpio(p.addr),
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
        v.extend(self.analog.iter().map(|p| (p.addr.to_string(), p.value)));
        v
    }

    fn read_analog(&mut self) -> Vec<(String, f64)> {
        let mut changed = Vec::new();
        for p in &mut self.analog {
            if let Some(mv) = (p.read)() {
                let mv = f64::from(mv);
                if !p.value.is_finite() || (mv - p.value).abs() >= ADC_STEP_MV {
                    p.value = mv;
                    changed.push((p.addr.to_string(), mv));
                }
            }
        }
        changed
    }

    /// Inputs that changed since the last call: debounced bits, and analog values that moved
    /// by more than the noise.
    pub fn poll(&mut self, analog_too: bool) -> Vec<(String, f64)> {
        let mut changed = Vec::new();
        for p in &mut self.inputs {
            let now = p.pin.is_low() != self.invert;
            if now == p.value {
                p.count = 0;
                continue;
            }
            if now != p.pending {
                p.pending = now;
                p.count = 0;
            }
            p.count += 1;
            if p.count >= STABLE_READS {
                p.value = now;
                p.count = 0;
                changed.push((p.addr.to_string(), f64::from(u8::from(now))));
            }
        }
        if analog_too {
            changed.extend(self.read_analog());
        }
        changed
    }

    pub fn set(&mut self, addr: &str, value: f64) {
        if let Some(p) = self.outputs.iter_mut().find(|p| p.addr == addr) {
            let r = if value != 0.0 {
                p.pin.set_high()
            } else {
                p.pin.set_low()
            };
            if let Err(e) = r {
                log::warn!("{addr}: {e}");
            }
        }
    }

    /// This board has no screen.
    pub fn show(&mut self, _screen: &Screen) {}
}
