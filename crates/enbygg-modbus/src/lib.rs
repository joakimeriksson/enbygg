//! Modbus without I/O.
//!
//! Encodes and decodes Modbus PDUs (the function code and its data), and frames them for
//! Modbus TCP ([`tcp`], the 7-byte MBAP header) and Modbus RTU ([`rtu`], unit address and
//! CRC-16). It has no dependencies, needs no `std` and no allocator, and never touches a socket
//! or a serial port: callers own the bytes. That lets one crate serve enbygg's Modbus plugin
//! (also compiled to WebAssembly), test simulators, and firmware on an ESP32.
//!
//! Both sides are here: a client encodes a [`pdu::Request`] and parses the reply with
//! [`pdu::parse_response`]; a server parses requests with [`pdu::parse_request`] and answers
//! with the `pdu::encode_*` helpers.
//!
//! Addresses are the protocol's 0-based addresses. Many manuals number registers from 1
//! ("register 40001", "register 101"); converting is the caller's job, because manuals disagree.

//!
//! With the `profile` feature (which needs `std`) it also has [`profile`]: device profiles, the
//! same for the Modbus plugin and for PLC nodes that poll an RS-485 bus themselves.

#![cfg_attr(not(feature = "profile"), no_std)]

pub mod pdu;
#[cfg(feature = "profile")]
pub mod profile;
pub mod rtu;
pub mod tcp;

pub use pdu::{Bits, Error, Exception, Request, Response, ServerRequest, Table, Words};

#[cfg(test)]
mod tests;
