//! Minimal DRM-style 2D framebuffer and blit descriptors.
//!
//! The graphics bring-up needs one thing before a real KMS driver exists: a
//! typed way for a driver to register its framebuffer layout and submit 2D
//! copy / fill / alpha-blend rectangles. That is all this module models.
//! When `DrmDevice::software_blit` is set (host tests, early bring-up), the
//! shim executes the blit on the CPU against the descriptor addresses; a
//! real driver leaves it cleared and lets hardware consume the queue.

use crate::errno;
use crate::sync::SpinLock;
use alloc::vec::Vec;
use core::ffi::c_int;

pub const DRM_FORMAT_XRGB8888: u32 = 1;
pub const DRM_FORMAT_ARGB8888: u32 = 2;

pub const DRM_BLIT_COPY: u32 = 0;
pub const DRM_BLIT_FILL: u32 = 1;
pub const DRM_BLIT_ALPHA_BLEND: u32 = 2;

/// Framebuffer descriptor (`drm_framebuffer` geometry only).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmFbDesc {
    /// Physical/virtual address of the first pixel.
    pub addr: u64,
    pub width: u16,
    pub height: u16,
    /// Bytes per scanline (must be >= width * 4 for 32-bit formats).
    pub stride: u32,
    /// `DRM_FORMAT_*`.
    pub format: u32,
}

impl DrmFbDesc {
    fn validate(&self) -> Result<(), i32> {
        if self.addr == 0 || self.width == 0 || self.height == 0 {
            return Err(errno::EINVAL);
        }
        if self.format != DRM_FORMAT_XRGB8888 && self.format != DRM_FORMAT_ARGB8888 {
            return Err(errno::EINVAL);
        }
        if (self.stride as usize) < self.width as usize * 4 {
            return Err(errno::EINVAL);
        }
        Ok(())
    }
}

/// 2D blit descriptor submitted by a driver.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmBlitDesc {
    pub src: DrmFbDesc,
    pub dst: DrmFbDesc,
    pub src_x: i16,
    pub src_y: i16,
    pub dst_x: i16,
    pub dst_y: i16,
    pub width: u16,
    pub height: u16,
    /// `DRM_BLIT_*`.
    pub op: u32,
    /// Fill colour (0xAARRGGBB) for `DRM_BLIT_FILL`.
    pub color: u32,
}

impl DrmBlitDesc {
    fn validate(&self) -> Result<(), i32> {
        if self.width == 0 || self.height == 0 {
            return Err(errno::EINVAL);
        }
        if self.dst_x < 0 || self.dst_y < 0 {
            return Err(errno::EINVAL);
        }
        self.dst.validate()?;
        if self.op != DRM_BLIT_FILL {
            self.src.validate()?;
            if self.src_x < 0 || self.src_y < 0 {
                return Err(errno::EINVAL);
            }
            if self.src_x as usize + self.width as usize > self.src.width as usize
                || self.src_y as usize + self.height as usize > self.src.height as usize
            {
                return Err(errno::EINVAL);
            }
        }
        if self.dst_x as usize + self.width as usize > self.dst.width as usize
            || self.dst_y as usize + self.height as usize > self.dst.height as usize
        {
            return Err(errno::EINVAL);
        }
        if self.op > DRM_BLIT_ALPHA_BLEND {
            return Err(errno::EINVAL);
        }
        Ok(())
    }
}

/// `drm_device` equivalent (2D subset).
#[repr(C)]
pub struct DrmDevice {
    pub id: u32,
    pub name: [u8; 16],
    /// Current scanout framebuffer (registered with `drm_register_fb`).
    pub fb: DrmFbDesc,
    pub fb_valid: bool,
    /// When set, submitted blits execute on the CPU (tests/bring-up).
    pub software_blit: bool,
    pub blits_submitted: u64,
    pub blits_executed: u64,
    pub last_error: c_int,
}

impl DrmDevice {
    pub fn new(name: &str, width: u16, height: u16) -> Self {
        let mut name_arr = [0u8; 16];
        let bytes = name.as_bytes();
        let n = bytes.len().min(15);
        name_arr[..n].copy_from_slice(&bytes[..n]);
        Self {
            id: 0,
            name: name_arr,
            fb: DrmFbDesc {
                addr: 0,
                width,
                height,
                stride: width as u32 * 4,
                format: DRM_FORMAT_XRGB8888,
            },
            fb_valid: false,
            software_blit: false,
            blits_submitted: 0,
            blits_executed: 0,
            last_error: 0,
        }
    }

    pub fn name_str(&self) -> &str {
        let end = self.name.iter().position(|b| *b == 0).unwrap_or(16);
        core::str::from_utf8(&self.name[..end]).unwrap_or("<invalid>")
    }
}

struct DrmRegistry {
    devices: Vec<usize>,
    queue: Vec<(u32, DrmBlitDesc)>,
    next_id: u32,
}

static REGISTRY: SpinLock<DrmRegistry> = SpinLock::new(DrmRegistry {
    devices: Vec::new(),
    queue: Vec::new(),
    next_id: 1,
});

pub fn register_device(dev: DrmDevice) -> Result<*mut DrmDevice, i32> {
    let mut boxed = alloc::boxed::Box::new(dev);
    let mut reg = REGISTRY.lock();
    boxed.id = reg.next_id;
    reg.next_id = reg.next_id.wrapping_add(1);
    let addr = (&mut *boxed) as *mut DrmDevice as usize;
    reg.devices.try_reserve(1).map_err(|_| errno::ENOMEM)?;
    reg.devices.push(addr);
    let _ = alloc::boxed::Box::into_raw(boxed);
    Ok(addr as *mut DrmDevice)
}

pub fn unregister_device(dev: *mut DrmDevice) -> bool {
    if dev.is_null() {
        return false;
    }
    let addr = dev as usize;
    let mut reg = REGISTRY.lock();
    let Some(idx) = reg.devices.iter().position(|a| *a == addr) else {
        return false;
    };
    reg.devices.swap_remove(idx);
    drop(reg);
    unsafe { drop(alloc::boxed::Box::from_raw(dev)) };
    true
}

pub fn device_count() -> usize {
    REGISTRY.lock().devices.len()
}

pub fn queued_blit_count() -> usize {
    REGISTRY.lock().queue.len()
}

/// Register the scanout framebuffer for a device.
pub fn drm_register_fb(dev: *mut DrmDevice, fb: DrmFbDesc) -> Result<(), i32> {
    if dev.is_null() {
        return Err(errno::ENODEV);
    }
    fb.validate()?;
    unsafe {
        (*dev).fb = fb;
        (*dev).fb_valid = true;
    }
    Ok(())
}

/// Submit a 2D blit descriptor. The descriptor is validated against both
/// framebuffer geometries and appended to the device's queue; when the
/// device has `software_blit` set it is also executed immediately.
pub fn drm_submit_blit(dev: *mut DrmDevice, desc: &DrmBlitDesc) -> Result<(), i32> {
    if dev.is_null() {
        return Err(errno::ENODEV);
    }
    if let Err(e) = desc.validate() {
        unsafe { (*dev).last_error = e };
        return Err(e);
    }
    {
        let mut reg = REGISTRY.lock();
        reg.queue.try_reserve(1).map_err(|_| errno::ENOMEM)?;
        let id = unsafe { (*dev).id };
        reg.queue.push((id, *desc));
    }
    unsafe {
        (*dev).blits_submitted = (*dev).blits_submitted.wrapping_add(1);
        if (*dev).software_blit {
            execute_blit(desc)?;
            (*dev).blits_executed = (*dev).blits_executed.wrapping_add(1);
        }
    }
    Ok(())
}

/// Pop the oldest queued descriptor for a device (driver/hardware consumer).
pub fn drm_take_blit(dev: *mut DrmDevice) -> Option<DrmBlitDesc> {
    if dev.is_null() {
        return None;
    }
    let id = unsafe { (*dev).id };
    let mut reg = REGISTRY.lock();
    let idx = reg.queue.iter().position(|(qid, _)| *qid == id)?;
    Some(reg.queue.remove(idx).1)
}

fn execute_blit(desc: &DrmBlitDesc) -> Result<(), i32> {
    let dst_base = desc.dst.addr as usize as *mut u32;
    let dst_stride = desc.dst.stride as usize / 4;
    match desc.op {
        DRM_BLIT_FILL => {
            for row in 0..desc.height as usize {
                let y = desc.dst_y as usize + row;
                for col in 0..desc.width as usize {
                    let x = desc.dst_x as usize + col;
                    unsafe { *dst_base.add(y * dst_stride + x) = desc.color };
                }
            }
        }
        DRM_BLIT_COPY => {
            let src_base = desc.src.addr as usize as *const u32;
            let src_stride = desc.src.stride as usize / 4;
            for row in 0..desc.height as usize {
                let sy = desc.src_y as usize + row;
                let dy = desc.dst_y as usize + row;
                for col in 0..desc.width as usize {
                    let sx = desc.src_x as usize + col;
                    let dx = desc.dst_x as usize + col;
                    unsafe { *dst_base.add(dy * dst_stride + dx) = *src_base.add(sy * src_stride + sx) };
                }
            }
        }
        DRM_BLIT_ALPHA_BLEND => {
            let src_base = desc.src.addr as usize as *const u32;
            let src_stride = desc.src.stride as usize / 4;
            for row in 0..desc.height as usize {
                let sy = desc.src_y as usize + row;
                let dy = desc.dst_y as usize + row;
                for col in 0..desc.width as usize {
                    let sx = desc.src_x as usize + col;
                    let dx = desc.dst_x as usize + col;
                    unsafe {
                        let sp = *src_base.add(sy * src_stride + sx);
                        let dp = *dst_base.add(dy * dst_stride + dx);
                        let a = (sp >> 24) & 0xff;
                        if a == 0 {
                            continue;
                        }
                        if a >= 255 {
                            *dst_base.add(dy * dst_stride + dx) = sp;
                        } else {
                            let inv = 255 - a;
                            let r = (((sp >> 16) & 0xff) * a + ((dp >> 16) & 0xff) * inv) / 255;
                            let g = (((sp >> 8) & 0xff) * a + ((dp >> 8) & 0xff) * inv) / 255;
                            let b = ((sp & 0xff) * a + (dp & 0xff) * inv) / 255;
                            *dst_base.add(dy * dst_stride + dx) =
                                0xff00_0000 | (r << 16) | (g << 8) | b;
                        }
                    }
                }
            }
        }
        _ => return Err(errno::EINVAL),
    }
    Ok(())
}

/// Reset the registry and queued descriptors (tests only).
pub fn reset_for_tests() {
    let mut reg = REGISTRY.lock();
    for addr in reg.devices.drain(..) {
        unsafe { drop(alloc::boxed::Box::from_raw(addr as *mut DrmDevice)) };
    }
    reg.queue.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_fb_and_validate_bounds() {
        let dev = register_device(DrmDevice::new("lkpi-test-drm", 32, 16)).unwrap();
        let fb = DrmFbDesc {
            addr: 0x1000,
            width: 32,
            height: 16,
            stride: 128,
            format: DRM_FORMAT_XRGB8888,
        };
        assert_eq!(drm_register_fb(dev, fb), Ok(()));
        // Stride smaller than width*4 is rejected.
        let bad = DrmFbDesc { stride: 64, ..fb };
        assert_eq!(drm_register_fb(dev, bad), Err(errno::EINVAL));
        let src = DrmFbDesc { addr: 0x1000, width: 16, height: 16, stride: 64, format: DRM_FORMAT_XRGB8888 };
        let desc = DrmBlitDesc {
            src,
            dst: fb,
            src_x: 0,
            src_y: 0,
            dst_x: 20,
            dst_y: 0,
            width: 16, // 20 + 16 > 32 -> rejected
            height: 4,
            op: DRM_BLIT_COPY,
            color: 0,
        };
        assert_eq!(drm_submit_blit(dev, &desc), Err(errno::EINVAL));
        let ok = DrmBlitDesc { dst_x: 16, ..desc };
        assert_eq!(drm_submit_blit(dev, &ok), Ok(()));
        assert_eq!(queued_blit_count(), 1);
        let taken = drm_take_blit(dev).unwrap();
        assert_eq!(taken, ok);
        assert!(drm_take_blit(dev).is_none());
        unregister_device(dev);
    }

    #[test]
    fn software_blit_fill_and_copy() {
        let mut dst = [0u32; 16 * 8];
        let mut src = [0u32; 8 * 8];
        for (i, p) in src.iter_mut().enumerate() {
            *p = 0xff00_0000 | (i as u32 * 7);
        }
        let dst_desc = DrmFbDesc {
            addr: dst.as_mut_ptr() as u64,
            width: 16,
            height: 8,
            stride: 64,
            format: DRM_FORMAT_XRGB8888,
        };
        let src_desc = DrmFbDesc {
            addr: src.as_mut_ptr() as u64,
            width: 8,
            height: 8,
            stride: 32,
            format: DRM_FORMAT_XRGB8888,
        };
        let mut dev_meta = DrmDevice::new("sw-blit", 16, 8);
        dev_meta.software_blit = true;
        let dev = register_device(dev_meta).unwrap();
        let fill = DrmBlitDesc {
            src: src_desc,
            dst: dst_desc,
            src_x: 0,
            src_y: 0,
            dst_x: 0,
            dst_y: 0,
            width: 16,
            height: 8,
            op: DRM_BLIT_FILL,
            color: 0xff11_2233,
        };
        assert_eq!(drm_submit_blit(dev, &fill), Ok(()));
        assert!(dst.iter().all(|p| *p == 0xff11_2233));
        let copy = DrmBlitDesc {
            src: src_desc,
            dst: dst_desc,
            src_x: 0,
            src_y: 0,
            dst_x: 8,
            dst_y: 0,
            width: 8,
            height: 8,
            op: DRM_BLIT_COPY,
            color: 0,
        };
        assert_eq!(drm_submit_blit(dev, &copy), Ok(()));
        assert_eq!(dst[0 * 16 + 8], src[0]);
        assert_eq!(dst[7 * 16 + 15], src[7 * 8 + 7]);
        assert_eq!(dst[0], 0xff11_2233);
        assert_eq!(unsafe { (*dev).blits_executed }, 2);
        unregister_device(dev);
    }
}
