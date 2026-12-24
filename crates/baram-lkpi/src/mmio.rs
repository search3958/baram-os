//! `ioremap` / `iounmap` and endian-safe MMIO accessors.
//!
//! On BaramOS during UEFI boot services the identity map is active, so the
//! default mapping backend simply returns the physical address as a
//! pointer. Once the kernel installs its own page tables it registers an
//! `IoremapHook` through `register_ioremap_hook`; every mapping is tracked
//! in a registry so `iounmap` can release it and stray pointers can be
//! detected.

use crate::sync::SpinLock;
use alloc::vec::Vec;

pub type IoremapHook = fn(phys: usize, size: usize) -> *mut u8;
pub type IounmapHook = fn(virt: *mut u8, size: usize);

static HOOKS: SpinLock<Option<(IoremapHook, IounmapHook)>> = SpinLock::new(None);

#[derive(Clone, Copy)]
struct Mapping {
    virt: usize,
    phys: usize,
    size: usize,
}

static MAPPINGS: SpinLock<Vec<Mapping>> = SpinLock::new(Vec::new());

/// Install platform page-table hooks (`None` restores identity mapping).
pub fn register_ioremap_hook(hooks: Option<(IoremapHook, IounmapHook)>) {
    *HOOKS.lock() = hooks;
}

/// Map `size` bytes of device memory starting at `phys`.
/// Returns null for a zero size.
pub fn ioremap(phys: usize, size: usize) -> *mut u8 {
    if size == 0 {
        return core::ptr::null_mut();
    }
    let hook = *HOOKS.lock();
    let virt = match hook {
        Some((map, _)) => map(phys, size),
        None => phys as *mut u8,
    };
    if virt.is_null() {
        return core::ptr::null_mut();
    }
    let mut maps = MAPPINGS.lock();
    if maps.try_reserve(1).is_ok() {
        maps.push(Mapping {
            virt: virt as usize,
            phys,
            size,
        });
    }
    virt
}

/// Unmap a region previously returned by `ioremap`. Returns `false` for an
/// unknown or null pointer (the call is then a safe no-op).
pub fn iounmap(virt: *mut u8) -> bool {
    if virt.is_null() {
        return false;
    }
    let entry = {
        let mut maps = MAPPINGS.lock();
        let Some(idx) = maps.iter().position(|m| m.virt == virt as usize) else {
            return false;
        };
        maps.swap_remove(idx)
    };
    let hook = *HOOKS.lock();
    if let Some((_, unmap)) = hook {
        unmap(virt, entry.size);
    }
    true
}

/// Returns `(phys, size)` for a live mapping.
pub fn ioremap_lookup(virt: *const u8) -> Option<(usize, usize)> {
    let maps = MAPPINGS.lock();
    maps.iter()
        .find(|m| m.virt == virt as usize)
        .map(|m| (m.phys, m.size))
}

/// True if `virt` points into a region returned by `ioremap`.
pub fn is_ioremapped(virt: *const u8) -> bool {
    ioremap_lookup(virt).is_some()
}

#[inline]
pub unsafe fn ioread8(addr: *const u8) -> u8 {
    core::ptr::read_volatile(addr)
}

#[inline]
pub unsafe fn ioread16(addr: *const u16) -> u16 {
    core::ptr::read_volatile(addr)
}

#[inline]
pub unsafe fn ioread32(addr: *const u32) -> u32 {
    core::ptr::read_volatile(addr)
}

#[inline]
pub unsafe fn ioread64(addr: *const u64) -> u64 {
    core::ptr::read_volatile(addr)
}

#[inline]
pub unsafe fn iowrite8(addr: *mut u8, value: u8) {
    core::ptr::write_volatile(addr, value)
}

#[inline]
pub unsafe fn iowrite16(addr: *mut u16, value: u16) {
    core::ptr::write_volatile(addr, value)
}

#[inline]
pub unsafe fn iowrite32(addr: *mut u32, value: u32) {
    core::ptr::write_volatile(addr, value)
}

#[inline]
pub unsafe fn iowrite64(addr: *mut u64, value: u64) {
    core::ptr::write_volatile(addr, value)
}

/// Little-endian MMIO read/write helpers (`readl` / `writel`).
#[inline]
pub unsafe fn readl(addr: *const u32) -> u32 {
    u32::from_le(ioread32(addr))
}

#[inline]
pub unsafe fn writel(value: u32, addr: *mut u32) {
    iowrite32(addr, value.to_le())
}

/// Full memory barrier usable before/after DMA doorbells.
#[inline]
pub fn mmio_mb() {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_map_and_tracking() {
        let mut backing = [0u32; 4];
        let phys = backing.as_mut_ptr() as usize;
        let virt = ioremap(phys, 16);
        assert_eq!(virt as usize, phys);
        assert!(is_ioremapped(virt));
        assert_eq!(ioremap_lookup(virt), Some((phys, 16)));
        unsafe {
            writel(0xDEAD_BEEF, virt as *mut u32);
            assert_eq!(readl(virt as *const u32), 0xDEAD_BEEF);
            assert_eq!(backing[0], 0xDEAD_BEEF);
        }
        assert!(iounmap(virt));
        assert!(!is_ioremapped(virt));
        assert!(!iounmap(virt));
        assert!(ioremap(phys, 0).is_null());
    }

    static mut MAPPED_PHYS: usize = 0;
    static mut UNMAPPED_SIZE: usize = 0;

    fn test_map(phys: usize, size: usize) -> *mut u8 {
        unsafe { MAPPED_PHYS = phys + size };
        (phys + 0x1000) as *mut u8
    }

    fn test_unmap(_virt: *mut u8, size: usize) {
        unsafe { UNMAPPED_SIZE = size };
    }

    #[test]
    fn hook_receives_requests() {
        register_ioremap_hook(Some((test_map, test_unmap)));
        let virt = ioremap(0x1000, 64);
        assert_eq!(virt as usize, 0x2000);
        assert_eq!(unsafe { MAPPED_PHYS }, 0x1040);
        assert!(iounmap(virt));
        assert_eq!(unsafe { UNMAPPED_SIZE }, 64);
        register_ioremap_hook(None);
    }
}
