//! The memory protocol with the page: the only `unsafe` in the crate.
#![allow(unsafe_code)]

use crate::handle;

/// Memory for a request of `len` bytes.
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len);
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// Answer the request at `ptr` (`len` bytes of JSON, from [`alloc`], which this frees).
///
/// # Safety
/// `ptr` must come from [`alloc`]`(len)` with `len` bytes written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn run(ptr: *mut u8, len: usize) -> *mut u8 {
    // SAFETY: the caller allocated this buffer with `alloc(len)` and filled it.
    let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
    let answer = handle(&String::from_utf8_lossy(&bytes)).to_string();
    let mut out = Vec::with_capacity(answer.len() + 4);
    out.extend_from_slice(&(answer.len() as u32).to_le_bytes());
    out.extend_from_slice(answer.as_bytes());
    let mut out = out.into_boxed_slice();
    let p = out.as_mut_ptr();
    std::mem::forget(out);
    p
}

/// Free an answer from [`run`].
///
/// # Safety
/// `ptr` must be an answer from [`run`], freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_result(ptr: *mut u8) {
    // SAFETY: `ptr` came from `run`: a boxed slice of length 4 + the length it starts with.
    unsafe {
        let len = u32::from_le_bytes([*ptr, *ptr.add(1), *ptr.add(2), *ptr.add(3)]) as usize + 4;
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
    }
}
