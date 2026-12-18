//! The WebAssembly side of the host contract. This is the only `unsafe` in the SDK: moving
//! byte buffers across the guest/host boundary.
//!
//! The module exports (via [`export!`](crate::export)):
//!
//! - `enbygg_abi() -> u32`: [`ABI_VERSION`](crate::ABI_VERSION).
//! - `enbygg_alloc(len) -> ptr` / `enbygg_free(ptr, len)`: buffers the host fills or reads.
//! - `enbygg_manifest() -> u64`: the manifest as JSON, `ptr << 32 | len`.
//! - `enbygg_handle(ptr, len) -> u64`: takes an [`Envelope`](crate::Envelope) as JSON (and
//!   ownership of the buffer), returns the actions as JSON.
//!
//! and imports `enbygg.random(ptr, len)`.
#![allow(unsafe_code)]

use std::cell::RefCell;

use crate::{Action, Envelope, Level, Plugin, dispatch};

#[link(wasm_import_module = "enbygg")]
unsafe extern "C" {
    #[link_name = "random"]
    fn host_random(ptr: *mut u8, len: u32);
}

pub fn fill_random(buf: &mut [u8]) {
    // SAFETY: the host writes exactly `len` bytes at `ptr`, which is `buf`.
    unsafe { host_random(buf.as_mut_ptr(), buf.len() as u32) }
}

pub fn alloc(len: u32) -> u32 {
    let buf = vec![0u8; len as usize].into_boxed_slice();
    Box::into_raw(buf) as *mut u8 as u32
}

/// # Safety
/// `ptr, len` must come from [`alloc`] or from a returned buffer, and be freed once.
pub unsafe fn free(ptr: u32, len: u32) {
    drop(unsafe { take(ptr, len) });
}

unsafe fn take(ptr: u32, len: u32) -> Box<[u8]> {
    // SAFETY: per the callers' contract the buffer was leaked from a `Box<[u8]>` of `len`.
    unsafe {
        Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            ptr as *mut u8,
            len as usize,
        ))
    }
}

fn give(bytes: Vec<u8>) -> u64 {
    let len = bytes.len() as u64;
    let ptr = Box::into_raw(bytes.into_boxed_slice()) as *mut u8 as u32;
    (u64::from(ptr) << 32) | len
}

pub fn manifest<P: Plugin>() -> u64 {
    give(serde_json::to_vec(&P::manifest()).unwrap_or_default())
}

/// # Safety
/// `ptr, len` must be a buffer from [`alloc`] that the host filled; ownership moves here.
pub unsafe fn handle<P: Plugin>(cell: &RefCell<Option<P>>, ptr: u32, len: u32) -> u64 {
    let input = unsafe { take(ptr, len) };
    let actions = match serde_json::from_slice::<Envelope>(&input) {
        Ok(env) => {
            let mut slot = cell.borrow_mut();
            let plugin = slot.get_or_insert_with(P::default);
            dispatch(plugin, env.now_ms, env.event)
        }
        Err(e) => vec![Action::Log {
            level: Level::Error,
            message: format!("plugin could not read an event from the host: {e}"),
        }],
    };
    give(serde_json::to_vec(&actions).unwrap_or_default())
}
