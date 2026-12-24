//! Minimal network device / socket-buffer skeleton (`net_device`, `sk_buff`).
//!
//! This is the wired→WiFi bring-up base: a driver registers a `NetDevice`
//! with an `xmit` callback and feeds received frames through `netif_rx()`.
//! A loopback device is provided so the HTTP codec and driver skeletons can
//! be exercised end to end on the host (and inside the OS) with no NIC.
//!
//! No Ethernet/ARP/IP stack lives here yet; the framing is opaque bytes.

use crate::errno;
use crate::sync::SpinLock;
use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};

pub const ETH_P_IP: u16 = 0x0800;
pub const ETH_P_ARP: u16 = 0x0806;

/// Packet buffer with kernel-style head/tail handling.
pub struct SkBuff {
    buf: Vec<u8>,
    head: usize,
    len: usize,
    pub protocol: u16,
    pub priority: u32,
    /// Id of the device this buffer was received from / is queued for.
    pub dev_id: u32,
    pub allocated_bytes: usize,
}

impl SkBuff {
    /// Allocate an empty buffer with `size` bytes of storage.
    pub fn alloc(size: usize) -> Option<Self> {
        if size == 0 {
            return None;
        }
        let buf = vec![0u8; size];
        Some(Self {
            buf,
            head: 0,
            len: 0,
            protocol: 0,
            priority: 0,
            dev_id: 0,
            allocated_bytes: size,
        })
    }

    /// Allocate and fill from a byte slice (copies `bytes`).
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        let mut skb = Self::alloc(bytes.len())?;
        if !skb.put_data(bytes) {
            return None;
        }
        Some(skb)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn headroom(&self) -> usize {
        self.head
    }

    pub fn tailroom(&self) -> usize {
        self.buf.len() - self.head - self.len
    }

    pub fn data(&self) -> &[u8] {
        &self.buf[self.head..self.head + self.len]
    }

    /// Reserve `n` bytes of headroom before the packet data.
    pub fn reserve(&mut self, n: usize) -> bool {
        if n > self.buf.len() - self.head - self.len {
            return false;
        }
        self.head += n;
        true
    }

    /// Reserve `n` bytes at the tail without extending the packet (align/tail).
    pub fn put(&mut self, n: usize) -> Option<&mut [u8]> {
        if n > self.tailroom() {
            return None;
        }
        let start = self.head + self.len;
        self.len += n;
        Some(&mut self.buf[start..start + n])
    }

    /// Append bytes to the packet.
    pub fn put_data(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > self.tailroom() {
            return false;
        }
        let start = self.head + self.len;
        self.buf[start..start + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        true
    }

    /// Prepend `n` bytes before the current data (requires headroom).
    pub fn push(&mut self, n: usize) -> Option<&mut [u8]> {
        if n > self.head {
            return None;
        }
        self.head -= n;
        self.len += n;
        Some(&mut self.buf[self.head..self.head + n])
    }

    /// Drop `n` bytes from the front of the packet.
    pub fn pull(&mut self, n: usize) -> bool {
        if n > self.len {
            return false;
        }
        self.head += n;
        self.len -= n;
        true
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct NetStats {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_dropped: u64,
    pub tx_errors: u64,
}

pub const IFF_UP: u32 = 0x1;
pub const IFF_LOOPBACK: u32 = 0x8;

pub type NetXmitFn = unsafe extern "C" fn(*mut NetDevice, *mut SkBuff) -> c_int;

/// `struct net_device` equivalent.
#[repr(C)]
pub struct NetDevice {
    pub id: u32,
    pub name: [u8; 16],
    pub mtu: u32,
    pub mac: [u8; 6],
    pub flags: u32,
    pub stats: NetStats,
    pub xmit: Option<NetXmitFn>,
    pub priv_data: *mut c_void,
}

impl NetDevice {
    pub fn new(name: &str, mtu: u32, xmit: Option<NetXmitFn>) -> Self {
        let mut name_arr = [0u8; 16];
        let bytes = name.as_bytes();
        let n = bytes.len().min(15);
        name_arr[..n].copy_from_slice(&bytes[..n]);
        Self {
            id: 0,
            name: name_arr,
            mtu,
            mac: [0x02, 0, 0, 0, 0, 1],
            flags: IFF_UP,
            stats: NetStats::default(),
            xmit,
            priv_data: core::ptr::null_mut(),
        }
    }

    pub fn name_str(&self) -> &str {
        let end = self.name.iter().position(|b| *b == 0).unwrap_or(16);
        core::str::from_utf8(&self.name[..end]).unwrap_or("<invalid>")
    }

    pub fn is_up(&self) -> bool {
        self.flags & IFF_UP != 0
    }
}

struct NetRegistry {
    devices: Vec<usize>,
    rx_queue: VecDeque<(u32, SkBuff)>,
    next_id: u32,
}

static REGISTRY: SpinLock<NetRegistry> = SpinLock::new(NetRegistry {
    devices: Vec::new(),
    rx_queue: VecDeque::new(),
    next_id: 1,
});

/// Register an interface. The device is moved into the registry and stays
/// valid until `unregister_netdev()`.
pub fn register_netdev(dev: NetDevice) -> Result<*mut NetDevice, i32> {
    let mut boxed = alloc::boxed::Box::new(dev);
    let mut reg = REGISTRY.lock();
    boxed.id = reg.next_id;
    reg.next_id = reg.next_id.wrapping_add(1);
    let addr = (&mut *boxed) as *mut NetDevice as usize;
    reg.devices
        .try_reserve(1)
        .map_err(|_| errno::ENOMEM)?;
    reg.devices.push(addr);
    let _ = alloc::boxed::Box::into_raw(boxed);
    Ok(addr as *mut NetDevice)
}

pub fn unregister_netdev(dev: *mut NetDevice) -> bool {
    if dev.is_null() {
        return false;
    }
    let addr = dev as usize;
    let removed = {
        let mut reg = REGISTRY.lock();
        let Some(idx) = reg.devices.iter().position(|a| *a == addr) else {
            return false;
        };
        reg.devices.swap_remove(idx);
        true
    };
    if removed {
        unsafe { drop(alloc::boxed::Box::from_raw(dev)) };
    }
    true
}

pub fn netdev_count() -> usize {
    REGISTRY.lock().devices.len()
}

pub fn find_netdev(name: &str) -> Option<*mut NetDevice> {
    let reg = REGISTRY.lock();
    reg.devices.iter().copied().find_map(|addr| {
        let dev = unsafe { &*(addr as *const NetDevice) };
        if dev.name_str() == name {
            Some(addr as *mut NetDevice)
        } else {
            None
        }
    })
}

/// Deliver a received frame to the stack (`netif_rx`).
pub fn netif_rx(dev: *mut NetDevice, skb: SkBuff) -> bool {
    if dev.is_null() {
        return false;
    }
    let dev_id = unsafe { (*dev).id };
    unsafe {
        let d = &mut *dev;
        d.stats.rx_packets = d.stats.rx_packets.wrapping_add(1);
        d.stats.rx_bytes = d.stats.rx_bytes.wrapping_add(skb.len() as u64);
    }
    let mut reg = REGISTRY.lock();
    if reg.rx_queue.try_reserve(1).is_err() {
        unsafe { (*dev).stats.rx_dropped = (*dev).stats.rx_dropped.wrapping_add(1) };
        return false;
    }
    reg.rx_queue.push_back((dev_id, skb));
    true
}

/// Pop the next received frame (device id + buffer).
pub fn net_rx_pop() -> Option<(u32, SkBuff)> {
    REGISTRY.lock().rx_queue.pop_front()
}

pub fn net_rx_queue_len() -> usize {
    REGISTRY.lock().rx_queue.len()
}

/// Transmit a buffer through a device (`dev_queue_xmit`). Takes ownership of
/// `skb`; on failure the buffer is freed and an errno is returned.
pub fn dev_queue_xmit(dev: *mut NetDevice, mut skb: SkBuff) -> i32 {
    if dev.is_null() {
        return errno::ENODEV;
    }
    let (up, xmit) = unsafe {
        let d = &mut *dev;
        d.stats.tx_packets = d.stats.tx_packets.wrapping_add(1);
        d.stats.tx_bytes = d.stats.tx_bytes.wrapping_add(skb.len() as u64);
        skb.dev_id = d.id;
        (d.flags & IFF_UP != 0, d.xmit)
    };
    if !up {
        unsafe { (*dev).stats.tx_errors = (*dev).stats.tx_errors.wrapping_add(1) };
        return errno::ENODEV;
    }
    let Some(xmit) = xmit else {
        unsafe { (*dev).stats.tx_errors = (*dev).stats.tx_errors.wrapping_add(1) };
        return errno::ENOTSUPP;
    };
    let rc = unsafe { xmit(dev, &mut skb) };
    // Kernel semantics: `ndo_start_xmit` always takes ownership of the skb
    // (consuming it on success, freeing it on error). The loopback device
    // moves it into the rx queue; forgetting here prevents a double free.
    core::mem::forget(skb);
    if rc != 0 {
        unsafe { (*dev).stats.tx_errors = (*dev).stats.tx_errors.wrapping_add(1) };
    }
    rc
}

/// Loopback transmit: feed the buffer straight back into `netif_rx`.
unsafe extern "C" fn loopback_xmit(dev: *mut NetDevice, skb: *mut SkBuff) -> c_int {
    if dev.is_null() || skb.is_null() {
        return errno::EINVAL;
    }
    let skb = core::ptr::read(skb);
    if netif_rx(dev, skb) {
        0
    } else {
        errno::ENOBUFS
    }
}

/// Create and register a loopback interface named `lo`.
pub fn create_loopback() -> Result<*mut NetDevice, i32> {
    let mut dev = NetDevice::new("lo", 1500, Some(loopback_xmit));
    dev.flags = IFF_UP | IFF_LOOPBACK;
    dev.mac = [0; 6];
    register_netdev(dev)
}

/// Reset the registry (tests only).
pub fn reset_for_tests() {
    let mut reg = REGISTRY.lock();
    for addr in reg.devices.drain(..) {
        unsafe { drop(alloc::boxed::Box::from_raw(addr as *mut NetDevice)) };
    }
    reg.rx_queue.clear();
    reg.next_id = 1;
}

/// Convenience for C callers: copy a NUL-terminated name into a new device.
pub fn device_from_c_name(name: *const c_char, mtu: u32, xmit: Option<NetXmitFn>) -> NetDevice {
    let s = if name.is_null() {
        "eth?"
    } else {
        unsafe { CStr::from_ptr(name) }.to_str().unwrap_or("eth?")
    };
    NetDevice::new(s, mtu, xmit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skb_head_tail_operations() {
        let mut skb = SkBuff::alloc(64).unwrap();
        assert!(skb.reserve(16));
        assert_eq!(skb.headroom(), 16);
        assert!(skb.put_data(b"hello"));
        assert_eq!(skb.data(), b"hello");
        let hdr = skb.push(4).unwrap();
        hdr.copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(skb.data(), &[1, 2, 3, 4, b'h', b'e', b'l', b'l', b'o']);
        assert!(skb.pull(4));
        assert_eq!(skb.data(), b"hello");
        assert_eq!(skb.len(), 5);
        assert!(skb.put(1000).is_none());
    }

    #[test]
    fn loopback_returns_frame_to_rx_queue() {
        let _guard = crate::TEST_LOCK.lock();
        reset_for_tests();
        let lo = create_loopback().unwrap();
        let skb = SkBuff::from_bytes(b"ping-frame").unwrap();
        assert_eq!(dev_queue_xmit(lo, skb), 0);
        let (dev_id, rx) = net_rx_pop().unwrap();
        assert_eq!(dev_id, 1);
        assert_eq!(rx.data(), b"ping-frame");
        let stats = unsafe { (*lo).stats };
        assert_eq!(stats.tx_packets, 1);
        assert_eq!(stats.rx_packets, 1);
        assert_eq!(stats.tx_bytes, 10);
        assert_eq!(stats.rx_bytes, 10);
        reset_for_tests();
    }
}
