//! The StamPLC's 1.14" screen: an ST7789V2, 240 × 135, on SPI (SCLK 7, MOSI 8, CS 12, DC 6).
//!
//! Drawn into a frame in memory, sent whole when it changed. The reset line (GPIO 3) is shared
//! with the I/O chips, so the panel is reset with its own command, never with the pin.

use std::convert::Infallible;
use std::time::Duration;

use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::pixelcolor::raw::RawU16;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use esp_idf_svc::hal::gpio::{Gpio6, Gpio7, Gpio8, Gpio9, Gpio12, Output, PinDriver};
use esp_idf_svc::hal::spi::config::{Config, DriverConfig};
use esp_idf_svc::hal::spi::{Dma, SPI2, SpiDeviceDriver, SpiDriver};
use esp_idf_svc::hal::units::FromValueType;

const W: usize = 240;
const H: usize = 135;
/// The panel's window in the controller's 240 × 320 memory, turned to landscape.
const X_OFFSET: u16 = 40;
/// Bytes sent in one go.
const CHUNK: usize = 4000;

pub struct Display {
    spi: SpiDeviceDriver<'static, SpiDriver<'static>>,
    dc: PinDriver<'static, Output>,
    frame: Vec<u8>,
    y_offset: u16,
}

impl Display {
    pub fn new(
        spi2: SPI2<'static>,
        sclk: Gpio7<'static>,
        mosi: Gpio8<'static>,
        miso: Gpio9<'static>,
        cs: Gpio12<'static>,
        dc: Gpio6<'static>,
        flip: bool,
    ) -> Result<Self, String> {
        let e = |e: esp_idf_svc::sys::EspError| e.to_string();
        let bus = DriverConfig::new().dma(Dma::Auto(CHUNK + 96));
        let config = Config::new().baudrate(40.MHz().into());
        let spi =
            SpiDeviceDriver::new_single(spi2, sclk, mosi, Some(miso), Some(cs), &bus, &config)
                .map_err(e)?;
        let dc = PinDriver::output(dc).map_err(e)?;
        let mut d = Self {
            spi,
            dc,
            frame: vec![0; W * H * 2],
            // Landscape, as M5GFX sets it up: MX|MV, or MY|MV turned the other way.
            y_offset: if flip { 52 } else { 53 },
        };
        let madctl = if flip { 0xA0 } else { 0x60 };
        d.command(0x01, &[])?; // software reset
        std::thread::sleep(Duration::from_millis(150));
        d.command(0x11, &[])?; // out of sleep
        std::thread::sleep(Duration::from_millis(120));
        d.command(0x3A, &[0x55])?; // 16 bits a pixel
        d.command(0x36, &[madctl])?;
        d.command(0x21, &[])?; // colours inverted, as this panel needs
        d.command(0x13, &[])?; // normal display
        std::thread::sleep(Duration::from_millis(10));
        d.flush()?;
        d.command(0x29, &[])?; // on
        Ok(d)
    }

    fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), String> {
        let e = |e: esp_idf_svc::sys::EspError| e.to_string();
        self.dc.set_low().map_err(e)?;
        self.spi.write(&[cmd]).map_err(e)?;
        if !data.is_empty() {
            self.dc.set_high().map_err(e)?;
            self.spi.write(data).map_err(e)?;
        }
        Ok(())
    }

    /// Sends the whole frame.
    pub fn flush(&mut self) -> Result<(), String> {
        let x0 = X_OFFSET;
        let x1 = X_OFFSET + W as u16 - 1;
        let y0 = self.y_offset;
        let y1 = self.y_offset + H as u16 - 1;
        let [a, b] = x0.to_be_bytes();
        let [c, d] = x1.to_be_bytes();
        self.command(0x2A, &[a, b, c, d])?;
        let [a, b] = y0.to_be_bytes();
        let [c, d] = y1.to_be_bytes();
        self.command(0x2B, &[a, b, c, d])?;
        self.command(0x2C, &[])?;
        let e = |e: esp_idf_svc::sys::EspError| e.to_string();
        self.dc.set_high().map_err(e)?;
        for chunk in self.frame.chunks(CHUNK) {
            self.spi.write(chunk).map_err(e)?;
        }
        Ok(())
    }
}

impl OriginDimensions for Display {
    fn size(&self) -> Size {
        Size::new(W as u32, H as u32)
    }
}

impl DrawTarget for Display {
    type Color = Rgb565;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as usize) < W && (p.y as usize) < H {
                let i = (p.y as usize * W + p.x as usize) * 2;
                let [hi, lo] = RawU16::from(c).into_inner().to_be_bytes();
                self.frame[i] = hi;
                self.frame[i + 1] = lo;
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let area = area.intersection(&self.bounding_box());
        let [hi, lo] = RawU16::from(color).into_inner().to_be_bytes();
        for y in area.rows() {
            for x in area.columns() {
                let i = (y as usize * W + x as usize) * 2;
                self.frame[i] = hi;
                self.frame[i + 1] = lo;
            }
        }
        Ok(())
    }
}
