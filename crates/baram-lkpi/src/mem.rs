//! `kmalloc` / `kzalloc` / `kfree` with recorded allocation sizes.
//!
//! Design
//! ------
//! * Every block carries a 16-byte aligned header right in front of the
//!   returned pointer (`magic`, `size`, `requested`).
//! * A global live-allocation registry (spinlock-protected) is consulted on
//!   every `kfree`. Freeing a pointer that is not live — a double free, a
//!   pointer from the host allocator, a corrupted pointer — is rejected
//!   *without touching memory*: the call logs through `printk`, bumps
//!   `invalid_free_count`, and returns `false`. This is what "安全解放" means
//!   in the shim: a buggy driver cannot corrupt the kernel heap.
//! * All real memory comes from Rust's `alloc` crate (the OS global
//!   allocator in BaramOS, `std`'s allocator in host tests).

use crate::sync::SpinLock;
use alloc::vec::Vec;
use alloc::alloc::{alloc, dealloc};
use core::alloc::Layout;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

const HEADER_MAGIC: u64 = 0x4C4B_5049_4241_524D; // "LKPIBARM"
const HEADER_ALIGN: usize = 16;

#[repr(C, align(16))]
struct KMemHeader {
    magic: u64,
    size: usize,
}

const HEADER_SIZE: usize = core::mem::size_of::<KMemHeader>();

#[derive(Clone, Copy)]
struct LiveRecord {
    ptr: usize,
    size: usize,
}

static LIVE: SpinLock<Vec<LiveRecord>> = SpinLock::new(Vec::new());

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static FREE_COUNT: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PEAK_BYTES: AtomicU64 = AtomicU64::new(0);
static INVALID_FREES: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the shim allocator counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KMemStats {
    pub allocations: u64,
    pub frees: u64,
    pub live_bytes: u64,
    pub peak_bytes: u64,
    pub live_blocks: u64,
    pub invalid_frees: u64,
}

pub fn stats() -> KMemStats {
    KMemStats {
        allocations: ALLOC_COUNT.load(Ordering::Relaxed),
        frees: FREE_COUNT.load(Ordering::Relaxed),
        live_bytes: LIVE_BYTES.load(Ordering::Relaxed),
        peak_bytes: PEAK_BYTES.load(Ordering::Relaxed),
        live_blocks: LIVE.lock().len() as u64,
        invalid_frees: INVALID_FREES.load(Ordering::Relaxed),
    }
}

/// Kernel-style `kmalloc(size)`: returns a zero-sized-safe block aligned to
/// 16 bytes, or null on failure / absurd size.
pub fn kmalloc(size: usize) -> *mut u8 {
    if size == 0 || size > isize::MAX as usize / 2 {
        return ptr::null_mut();
    }
    let total = match HEADER_SIZE.checked_add(size) {
        Some(t) => t,
        None => return ptr::null_mut(),
    };
    let layout = match Layout::from_size_align(total, HEADER_ALIGN) {
        Ok(l) => l,
        Err(_) => return ptr::null_mut(),
    };
    let base = unsafe { alloc(layout) };
    if base.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        let header = base as *mut KMemHeader;
        (*header).magic = HEADER_MAGIC;
        (*header).size = size;
    }
    let user = unsafe { base.add(HEADER_SIZE) };
    {
        let mut live = LIVE.lock();
        if live.try_reserve(1).is_err() {
            // Without a registry entry we cannot guarantee a safe free.
            drop(live);
            unsafe { dealloc(base, layout) };
            return ptr::null_mut();
        }
        live.push(LiveRecord {
            ptr: user as usize,
            size,
        });
    }
    ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
    let live_bytes = LIVE_BYTES.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
    PEAK_BYTES.fetch_max(live_bytes, Ordering::Relaxed);
    user
}

/// `kzalloc(size)`: `kmalloc` + zero fill.
pub fn kzalloc(size: usize) -> *mut u8 {
    let p = kmalloc(size);
    if !p.is_null() {
        unsafe { ptr::write_bytes(p, 0, size) };
    }
    p
}

/// `kmalloc_array(n, size)`: checked multiplication.
pub fn kmalloc_array(n: usize, size: usize) -> *mut u8 {
    match n.checked_mul(size) {
        Some(total) => kmalloc(total),
        None => ptr::null_mut(),
    }
}

/// Returns the recorded allocation size of a live block, or `None`.
pub fn ksize(ptr: *const u8) -> Option<usize> {
    if ptr.is_null() {
        return None;
    }
    let header = unsafe { (ptr as *const u8).sub(HEADER_SIZE) as *const KMemHeader };
    let valid = unsafe { (*header).magic == HEADER_MAGIC };
    if !valid {
        return None;
    }
    let live = LIVE.lock();
    live.iter()
        .find(|r| r.ptr == ptr as usize)
        .map(|r| r.size)
}

/// `kfree(ptr)`. Null is a no-op (Linux semantics). Any pointer that is not
/// currently live is rejected safely and reported through `printk`.
pub fn kfree(ptr: *mut u8) -> bool {
    if ptr.is_null() {
        return true;
    }
    let size = {
        let mut live = LIVE.lock();
        let Some(index) = live.iter().position(|r| r.ptr == ptr as usize) else {
            drop(live);
            INVALID_FREES.fetch_add(1, Ordering::Relaxed);
            crate::log::printk_str("[baram-lkpi] kfree: pointer is not a live kmalloc block; ignored\n");
            return false;
        };
        let record = live.swap_remove(index);
        record.size
    };
    let base = unsafe { (ptr as *mut u8).sub(HEADER_SIZE) };
    let header = base as *mut KMemHeader;
    let magic = unsafe { (*header).magic };
    unsafe { (*header).magic = 0 };
    if magic != HEADER_MAGIC {
        INVALID_FREES.fetch_add(1, Ordering::Relaxed);
        crate::log::printk_str("[baram-lkpi] kfree: header magic mismatch; heap block leaked instead of corrupting\n");
        return false;
    }
    let total = HEADER_SIZE + size;
    let layout = match Layout::from_size_align(total, HEADER_ALIGN) {
        Ok(l) => l,
        Err(_) => return false,
    };
    unsafe { dealloc(base, layout) };
    FREE_COUNT.fetch_add(1, Ordering::Relaxed);
    LIVE_BYTES.fetch_sub(size as u64, Ordering::Relaxed);
    true
}

/// `krealloc(ptr, new_size)`: shrinks or grows a live block, copying the
/// common part. Returns null on failure and leaves the old block alive.
pub fn krealloc(ptr: *mut u8, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
        return kmalloc(new_size);
    }
    if new_size == 0 {
        let _ = kfree(ptr);
        return ptr::null_mut();
    }
    let Some(old_size) = ksize(ptr) else {
        INVALID_FREES.fetch_add(1, Ordering::Relaxed);
        crate::log::printk_str("[baram-lkpi] krealloc: pointer is not a live kmalloc block\n");
        return ptr::null_mut();
    };
    let new_ptr = kmalloc(new_size);
    if new_ptr.is_null() {
        return ptr::null_mut();
    }
    let copy_len = core::cmp::min(old_size, new_size);
    unsafe { ptr::copy_nonoverlapping(ptr, new_ptr, copy_len) };
    let _ = kfree(ptr);
    new_ptr
}

/// `kstrdup`: duplicate a Rust `&str` into a NUL-terminated kmalloc buffer.
pub fn kstrdup(s: &str) -> *mut u8 {
    let bytes = s.as_bytes();
    let p = kmalloc(bytes.len() + 1);
    if p.is_null() {
        return p;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        *p.add(bytes.len()) = 0;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_write_read_free() {
        let before = stats();
        let p = kmalloc(128);
        assert!(!p.is_null());
        assert_eq!(ksize(p), Some(128));
        unsafe {
            for i in 0..128 {
                *p.add(i) = i as u8;
            }
            for i in 0..128 {
                assert_eq!(*p.add(i), i as u8);
            }
        }
        assert!(kfree(p));
        let after = stats();
        assert_eq!(after.allocations, before.allocations + 1);
        assert_eq!(after.frees, before.frees + 1);
        assert_eq!(after.live_blocks, before.live_blocks);
    }

    #[test]
    fn kzalloc_is_zeroed() {
        let p = kzalloc(64);
        assert!(!p.is_null());
        unsafe {
            for i in 0..64 {
                assert_eq!(*p.add(i), 0);
            }
        }
        assert!(kfree(p));
    }

    #[test]
    fn double_free_and_foreign_pointer_are_rejected() {
        let before = stats();
        let p = kmalloc(32);
        assert!(kfree(p));
        assert!(!kfree(p));
        let mut stack_value = 0u64;
        assert!(!kfree(&mut stack_value as *mut u64 as *mut u8));
        assert!(kfree(ptr::null_mut()));
        let after = stats();
        assert_eq!(after.invalid_frees, before.invalid_frees + 2);
        assert_eq!(after.live_blocks, before.live_blocks);
    }

    #[test]
    fn krealloc_preserves_prefix() {
        let p = kmalloc(16);
        unsafe {
            for i in 0..16 {
                *p.add(i) = (i as u8).wrapping_mul(3);
            }
        }
        let q = krealloc(p, 64);
        assert!(!q.is_null());
        assert_eq!(ksize(q), Some(64));
        unsafe {
            for i in 0..16 {
                assert_eq!(*q.add(i), (i as u8).wrapping_mul(3));
            }
        }
        assert!(kfree(q));
    }

    #[test]
    fn array_allocation_checks_overflow() {
        assert!(kmalloc_array(usize::MAX, 2).is_null());
        let p = kmalloc_array(8, 16);
        assert!(!p.is_null());
        assert_eq!(ksize(p), Some(128));
        assert!(kfree(p));
    }

    #[test]
    fn kstrdup_is_nul_terminated() {
        let p = kstrdup("baram");
        assert!(!p.is_null());
        let s = unsafe { core::slice::from_raw_parts(p, 6) };
        assert_eq!(s, b"baram\0");
        assert!(kfree(p));
    }
}
