//! PCI device / driver registry with id-table matching and probe/remove.
//!
//! Mirrors the shape of the Linux PCI core that drivers rely on:
//! `pci_register_driver()` matches the driver's id table against every
//! registered device and calls `probe()` for a match; a device added after
//! the driver is probed immediately. All structures are `#[repr(C)]` and
//! callbacks are `extern "C"`, so the same definitions are the C ABI.

use crate::errno;
use crate::sync::SpinLock;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};

/// PCI id table entry (`struct pci_device_id` equivalent).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciDeviceId {
    pub vendor: u16,
    pub device: u16,
    pub class: u32,
    pub class_mask: u32,
    pub driver_data: usize,
}

unsafe impl Sync for PciDeviceId {}

impl PciDeviceId {
    pub const ANY: u16 = 0xFFFF;

    /// Match one vendor/device pair.
    pub const fn vendor_device(vendor: u16, device: u16, driver_data: usize) -> Self {
        Self {
            vendor,
            device,
            class: 0,
            class_mask: 0,
            driver_data,
        }
    }

    /// Match a PCI class code with mask (`(class & mask) == (dev.class & mask)`).
    pub const fn class(class: u32, class_mask: u32, driver_data: usize) -> Self {
        Self {
            vendor: Self::ANY,
            device: Self::ANY,
            class,
            class_mask,
            driver_data,
        }
    }

    pub fn matches(&self, dev: &PciDevice) -> bool {
        let vendor_ok = self.vendor == Self::ANY || self.vendor == dev.vendor_id;
        let device_ok = self.device == Self::ANY || self.device == dev.device_id;
        let class_ok = self.class_mask == 0
            || (dev.class_code & self.class_mask) == (self.class & self.class_mask);
        vendor_ok && device_ok && class_ok
    }
}

pub type PciProbeFn = unsafe extern "C" fn(*mut PciDevice) -> c_int;
pub type PciRemoveFn = unsafe extern "C" fn(*mut PciDevice);

/// `struct pci_driver` equivalent.
#[repr(C)]
pub struct PciDriver {
    pub name: *const c_char,
    pub ids: *const PciDeviceId,
    pub id_count: usize,
    pub probe: Option<PciProbeFn>,
    pub remove: Option<PciRemoveFn>,
}

unsafe impl Sync for PciDriver {}

impl PciDriver {
    pub fn name_str(&self) -> &str {
        if self.name.is_null() {
            return "<unnamed>";
        }
        unsafe { CStr::from_ptr(self.name) }.to_str().unwrap_or("<invalid>")
    }

    pub fn id_table(&self) -> &[PciDeviceId] {
        if self.ids.is_null() || self.id_count == 0 {
            return &[];
        }
        unsafe { core::slice::from_raw_parts(self.ids, self.id_count) }
    }
}

/// `struct pci_dev` equivalent. Kept `#[repr(C)]` for the C ABI.
#[repr(C)]
pub struct PciDevice {
    /// Assigned by `add_device`, unique in the registry.
    pub id: u32,
    pub bus: u8,
    pub slot: u8,
    pub func: u8,
    pub revision: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class_code: u32,
    pub irq: u32,
    pub bar_addr: [u64; 6],
    pub bar_size: [u64; 6],
    /// Bound driver name, or null when unbound.
    pub driver_name: *const c_char,
    /// 0 when bound, negative errno when the last probe failed.
    pub probe_status: i32,
    pub driver_data: usize,
    /// Driver-private pointer supplied by the probe.
    pub drvdata: *mut c_void,
    /// PCI command register shadow (I/O + memory + bus master bits).
    pub command: u16,
}

impl PciDevice {
    pub fn new(vendor_id: u16, device_id: u16, class_code: u32) -> Self {
        Self {
            id: 0,
            bus: 0,
            slot: 0,
            func: 0,
            revision: 0,
            vendor_id,
            device_id,
            class_code,
            irq: 0,
            bar_addr: [0; 6],
            bar_size: [0; 6],
            driver_name: core::ptr::null(),
            probe_status: 0,
            driver_data: 0,
            drvdata: core::ptr::null_mut(),
            command: 0,
        }
    }

    pub fn is_bound(&self) -> bool {
        !self.driver_name.is_null()
    }

    pub fn bound_driver(&self) -> Option<&str> {
        if self.driver_name.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(self.driver_name) }.to_str().unwrap_or("<invalid>"))
        }
    }
}

/// Platform PCI config-space accessors. Without firmware-installed ops the
/// shim cannot touch real config space; drivers then see `None` / 0xFFFF.
#[derive(Clone, Copy)]
pub struct PciConfigOps {
    pub read32: fn(bus: u8, slot: u8, func: u8, offset: u8) -> u32,
    pub write32: fn(bus: u8, slot: u8, func: u8, offset: u8, value: u32),
}

static CONFIG_OPS: SpinLock<Option<PciConfigOps>> = SpinLock::new(None);

pub fn register_config_ops(ops: Option<PciConfigOps>) {
    *CONFIG_OPS.lock() = ops;
}

pub fn pci_read_config32(dev: &PciDevice, offset: u8) -> u32 {
    match *CONFIG_OPS.lock() {
        Some(ops) => (ops.read32)(dev.bus, dev.slot, dev.func, offset),
        None => 0xFFFF_FFFF,
    }
}

pub fn pci_write_config32(dev: &PciDevice, offset: u8, value: u32) {
    if let Some(ops) = *CONFIG_OPS.lock() {
        (ops.write32)(dev.bus, dev.slot, dev.func, offset, value);
    }
}

/// Read the vendor/device pair from config space offset 0.
pub fn pci_read_vendor_device(dev: &PciDevice) -> (u16, u16) {
    let v = pci_read_config32(dev, 0);
    ((v & 0xFFFF) as u16, ((v >> 16) & 0xFFFF) as u16)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciError {
    AlreadyRegistered,
    TableFull,
}

extern "C" fn pci_enable_device_impl(dev: *mut PciDevice) -> c_int {
    if dev.is_null() {
        return errno::EINVAL;
    }
    let dev = unsafe { &mut *dev };
    dev.command |= 0x0006; // memory space + bus master
    pci_write_config32(dev, 0x04, dev.command as u32);
    0
}

fn registry() -> &'static SpinLock<Registry> {
    static REGISTRY: SpinLock<Registry> = SpinLock::new(Registry {
        devices: Vec::new(),
        drivers: Vec::new(),
        next_id: 1,
    });
    &REGISTRY
}

struct Registry {
    /// Owned `Box<PciDevice>` raw addresses (stable for the box's lifetime).
    devices: Vec<usize>,
    drivers: Vec<&'static PciDriver>,
    next_id: u32,
}

impl Registry {
    fn device(&self, addr: usize) -> &mut PciDevice {
        unsafe { &mut *(addr as *mut PciDevice) }
    }
}

fn matches_any(driver: &PciDriver, device: &PciDevice) -> Option<usize> {
    driver
        .id_table()
        .iter()
        .find(|id| id.matches(device))
        .map(|id| id.driver_data)
}

/// Register a device. If a driver already claims it, `probe` runs before
/// this call returns. The returned pointer stays valid until
/// `remove_device()`.
pub fn add_device(device: PciDevice) -> Result<*mut PciDevice, PciError> {
    let mut boxed = alloc::boxed::Box::new(device);
    let mut pending: Vec<(usize, &'static PciDriver, usize)> = Vec::new();
    let addr;
    {
        let mut reg = registry().lock();
        boxed.id = reg.next_id;
        reg.next_id = reg.next_id.wrapping_add(1);
        addr = (&mut *boxed) as *mut PciDevice as usize;
        if reg.devices.try_reserve(1).is_err() {
            return Err(PciError::TableFull);
        }
        for driver in reg.drivers.iter().copied() {
            if let Some(data) = matches_any(driver, &boxed) {
                pending.push((addr, driver, data));
                break;
            }
        }
        reg.devices.push(addr);
    }
    // Ownership moves to the registry, which frees the box in remove_device.
    let _ = alloc::boxed::Box::into_raw(boxed);
    for (addr, driver, data) in pending {
        run_probe(addr, driver, data);
    }
    Ok(addr as *mut PciDevice)
}

fn run_probe(addr: usize, driver: &'static PciDriver, driver_data: usize) {
    let dev = unsafe { &mut *(addr as *mut PciDevice) };
    dev.driver_data = driver_data;
    let status = match driver.probe {
        Some(probe) => unsafe { probe(dev as *mut PciDevice) },
        None => 0,
    };
    dev.probe_status = status;
    if status == 0 {
        dev.driver_name = driver.name;
    } else {
        dev.driver_name = core::ptr::null();
        crate::lkpi_printk!(
            crate::log::LogLevel::Warning,
            "[baram-lkpi] pci probe {} failed ({})",
            driver.name_str(),
            status
        );
    }
}

pub fn remove_device(dev: *mut PciDevice) -> bool {
    if dev.is_null() {
        return false;
    }
    let addr = dev as usize;
    let found = {
        let mut reg = registry().lock();
        let Some(idx) = reg.devices.iter().position(|a| *a == addr) else {
            return false;
        };
        reg.devices.swap_remove(idx);
        true
    };
    if !found {
        return false;
    }
    let device = unsafe { &mut *dev };
    if device.is_bound() {
        if let Some(driver) = find_driver_by_name(device.bound_driver().unwrap_or("")) {
            if let Some(remove) = driver.remove {
                unsafe { remove(dev) };
            }
        }
    }
    unsafe { drop(alloc::boxed::Box::from_raw(dev)) };
    true
}

pub fn register_driver(driver: &'static PciDriver) -> Result<(), PciError> {
    let mut pending: Vec<(usize, usize)> = Vec::new();
    {
        let mut reg = registry().lock();
        if reg.drivers.iter().any(|d| d.name == driver.name) {
            return Err(PciError::AlreadyRegistered);
        }
        if reg.drivers.try_reserve(1).is_err() {
            return Err(PciError::TableFull);
        }
        reg.drivers.push(driver);
        for addr in reg.devices.iter().copied() {
            let device = reg.device(addr);
            if device.is_bound() {
                continue;
            }
            if let Some(data) = matches_any(driver, device) {
                pending.push((addr, data));
            }
        }
    }
    for (addr, data) in pending {
        run_probe(addr, driver, data);
    }
    Ok(())
}

pub fn unregister_driver(name: &str) -> bool {
    let removed = {
        let mut reg = registry().lock();
        let Some(idx) = reg.drivers.iter().position(|d| d.name_str() == name) else {
            return false;
        };
        reg.drivers.swap_remove(idx)
    };
    let bound: Vec<usize> = {
        let reg = registry().lock();
        reg.devices
            .iter()
            .copied()
            .filter(|addr| reg.device(*addr).bound_driver() == Some(removed.name_str()))
            .collect()
    };
    for addr in bound {
        let dev = unsafe { &mut *(addr as *mut PciDevice) };
        if let Some(remove) = removed.remove {
            unsafe { remove(dev as *mut PciDevice) };
        }
        dev.driver_name = core::ptr::null();
    }
    true
}

fn find_driver_by_name(name: &str) -> Option<&'static PciDriver> {
    let reg = registry().lock();
    reg.drivers.iter().copied().find(|d| d.name_str() == name)
}

pub fn pci_find_device(vendor: u16, device: u16) -> Option<*mut PciDevice> {
    let reg = registry().lock();
    for addr in reg.devices.iter().copied() {
        let dev = reg.device(addr);
        if (vendor == PciDeviceId::ANY || dev.vendor_id == vendor)
            && (device == PciDeviceId::ANY || dev.device_id == device)
        {
            return Some(dev as *mut PciDevice);
        }
    }
    None
}

pub fn device_count() -> usize {
    registry().lock().devices.len()
}

pub fn driver_count() -> usize {
    registry().lock().drivers.len()
}

/// Enable memory space + bus mastering for a device.
pub fn pci_enable_device(dev: *mut PciDevice) -> i32 {
    pci_enable_device_impl(dev)
}

/// Reset registries (tests only).
pub fn reset_for_tests() {
    let mut reg = registry().lock();
    for addr in reg.devices.drain(..) {
        unsafe { drop(alloc::boxed::Box::from_raw(addr as *mut PciDevice)) };
    }
    reg.drivers.clear();
}
