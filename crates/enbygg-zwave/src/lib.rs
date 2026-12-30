//! Z-Wave without I/O.
//!
//! A Z-Wave USB stick (a controller running Silicon Labs' Serial API) is driven over a serial
//! port with small frames. This crate encodes and decodes them, and never touches a port: the
//! caller owns the bytes and the clock, so the same code runs in enbygg's Z-Wave plugin (also as
//! WebAssembly) and in tests.
//!
//! - [`frame`]: the Serial API's framing (SOF, length, type, function, checksum) and its ACK, NAK
//!   and CAN bytes, with a [`frame::Parser`] that splits a byte stream into frames.
//! - [`api`]: the controller functions enbygg uses (version, home ID, node list, node
//!   information, sending a command to a node) and the requests the stick sends on its own
//!   (a node's command, a node information frame, a transmit result).
//! - [`cc`]: command classes, the messages between the controller and the devices: switches,
//!   dimmers, sensors, meters, notifications, batteries, wake-up, multi channel endpoints, and the
//!   encapsulations devices wrap them in (multi channel, supervision, CRC-16, multi command).
//!
//! Security (S0, S2) is not here yet: devices included without security work.
//!
//! Written from the Z-Wave Alliance's public specifications (Serial API host application
//! programming guide, Z-Wave Application Command Class specification), with Z-Wave JS as a
//! reference for how real devices behave.

pub mod api;
pub mod cc;
pub mod frame;

#[cfg(test)]
mod tests;
