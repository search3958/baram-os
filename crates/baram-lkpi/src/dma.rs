//! `dma_alloc_coherent` / `dma_free_coherent`.
//!
//! Without an IOMMU the UEFI identity map makes the CPU pointer and the DMA
//! address equal; the default backend therefore allocates page-aligned
//! memory with `alloc` and reports the same address to the device. A real
//! backend (bounce buffers, IOMMU domain, `AllocatePages`) can be plugged in
//! through `register_dma_ops`.

use crate::sync::SpinLock;
use alloc::vec::Vec;
use alloc::alloc::{alloc_zeroed, dealloc};
use core::alloc::Layout;
use core::ptr;

pub const DMA_PAGE_SIZE: usize = 4096;

/// Backend hooks. `alloc` returns `(cpu_ptr, dma_addr)` or `(null, 0)`;
/// `free` releases a block previously returned by `alloc`.
pub struct DmaOps {
    pub alloc: fn(dev: *mut crate::pci::PciDevice, size: usize) -> (*mut u8, u64),
    pub free: fn(dev: *mut crate::pci::PciDevice, cpu: *mut u8, dma: u64, size: usize),
}

static OPS: SpinLock<Option<&'static DmaOps>> = SpinLock::new(None);

#[derive(Clone, Copy)]
struct DmaRecord {
    cpu: usize,
    dma: u64,
    size: usize,
    dev: usize,
}

static DMA_RECORDS: SpinLock<Vec<DmaRecord>> = SpinLock::new(Vec::new());

pub fn register_dma_ops(ops: Option<&'static DmaOps>) {
    *OPS.lock() = ops;
}

fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

fn default_alloc(_dev: *mut crate::pci::PciDevice, size: usize) -> (*mut u8, u64) {
    if size == 0 {
        return (ptr::null_mut(), 0);
    }
    let aligned = match align_up(size, DMA_PAGE_SIZE) {
        v if v > 0 && v <= isize::MAX as usize => v,
        _ => return (ptr::null_mut(), 0),
    };
    let Ok(layout) = Layout::from_size_align(aligned, DMA_PAGE_SIZE) else {
        return (ptr::null_mut(), 0);
    };
    let p = unsafe { alloc_zeroed(layout) };
    if p.is_null() {
        (ptr::null_mut(), 0)
    } else {
        (p, p as u64)
    }
}

fn default_free(_dev: *mut crate::pci::PciDevice, cpu: *mut u8, _dma: u64, size: usize) {
    if cpu.is_null() || size == 0 {
        return;
    }
    let aligned = align_up(size, DMA_PAGE_SIZE);
    if let Ok(layout) = Layout::from_size_align(aligned, DMA_PAGE_SIZE) {
        unsafe { dealloc(cpu, layout) };
    }
}

/// Allocate a cache-coherent DMA buffer. Returns `(cpu_ptr, dma_addr)`.
/// The buffer is zeroed (like Linux `dma_zalloc_coherent` users expect).
pub fn dma_alloc_coherent(
    dev: *mut crate::pci::PciDevice,
    size: usize,
) -> (*mut u8, u64) {
    if size == 0 {
        return (ptr::null_mut(), 0);
    }
    let ops = *OPS.lock();
    let (cpu, dma) = match ops {
        Some(ops) => (ops.alloc)(dev, size),
        None => default_alloc(dev, size),
    };
    if cpu.is_null() {
        crate::log::printk_str("[baram-lkpi] dma_alloc_coherent: allocation failed\n");
        return (ptr::null_mut(), 0);
    }
    let mut records = DMA_RECORDS.lock();
    if records.try_reserve(1).is_ok() {
        records.push(DmaRecord {
            cpu: cpu as usize,
            dma,
            size,
            dev: dev as usize,
        });
    }
    (cpu, dma)
}

/// Release a buffer from `dma_alloc_coherent`. Unknown pointers are rejected
/// without touching memory.
pub fn dma_free_coherent(
    dev: *mut crate::pci::PciDevice,
    cpu: *mut u8,
    dma: u64,
    size: usize,
) -> bool {
    if cpu.is_null() {
        return true;
    }
    let record = {
        let mut records = DMA_RECORDS.lock();
        let Some(idx) = records.iter().position(|r| r.cpu == cpu as usize) else {
            crate::log::printk_str("[baram-lkpi] dma_free_coherent: unknown buffer ignored\n");
            return false;
        };
        records.swap_remove(idx)
    };
    let ops = *OPS.lock();
    match ops {
        Some(ops) => (ops.free)(dev, cpu, dma, record.size.max(size)),
        None => default_free(dev, cpu, dma, record.size.max(size)),
    }
    true
}

/// Number of live coherent mappings (diagnostics/tests).
pub fn dma_live_count() -> usize {
    DMA_RECORDS.lock().len()
}

/// Physical address of a kmalloc'd buffer for non-coherent streaming DMA.
/// With the identity map this is just the virtual address.
pub fn dma_map_single(cpu: *mut u8, _size: usize) -> u64 {
    cpu as u64
}

pub fn dma_unmap_single(_dma: u64, _size: usize) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coherent_alloc_is_aligned_zeroed_and_tracked() {
        let before = dma_live_count();
        let (cpu, dma) = dma_alloc_coherent(ptr::null_mut(), 3000);
        assert!(!cpu.is_null());
        assert_eq!(cpu as u64, dma);
        assert_eq!(cpu as usize % DMA_PAGE_SIZE, 0);
        unsafe {
            for i in 0..3000 {
                assert_eq!(*cpu.add(i), 0);
            }
            *cpu.add(2999) = 0x5a;
        }
        assert_eq!(dma_live_count(), before + 1);
        assert!(dma_free_coherent(ptr::null_mut(), cpu, dma, 3000));
        assert_eq!(dma_live_count(), before);
        // Double free is rejected safely.
        assert!(!dma_free_coherent(ptr::null_mut(), cpu, dma, 3000));
    }
}
