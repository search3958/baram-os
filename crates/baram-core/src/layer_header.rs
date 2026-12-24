use crate::color::Color;
#[cfg(any(feature = "uefi", feature = "esp32s3"))]
use crate::screen::Screen;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use core::ptr;

#[inline(always)]
fn blend_u32(bg: u32, fg: u32, a: u32) -> u32 {
    if a == 0 {
        return bg;
    }
    if a >= 255 {
        return fg;
    }
    let inv = 255 - a;
    let r = (((fg >> 16) & 0xFF) * a + ((bg >> 16) & 0xFF) * inv) / 255;
    let g = (((fg >> 8) & 0xFF) * a + ((bg >> 8) & 0xFF) * inv) / 255;
    let b = ((fg & 0xFF) * a + (bg & 0xFF) * inv) / 255;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_available() -> bool {
    use core::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};
    use core::sync::atomic::{AtomicU8, Ordering};

    static AVAILABLE: AtomicU8 = AtomicU8::new(0);
    match AVAILABLE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }

    let available = unsafe {
        let leaf1 = __cpuid(1);
        const AVX: u32 = 1 << 28;
        const OSXSAVE: u32 = 1 << 27;
        if leaf1.ecx & (AVX | OSXSAVE) != (AVX | OSXSAVE) {
            false
        } else {
            let osxsave_cr4 = {
                // Reading CR4 is only legal at UEFI's ring 0. Host unit tests
                // and benchmarks run at CPL3, where CPUID.OSXSAVE plus
                // XCR0 is the portable OS-enabled check.
                #[cfg(target_os = "uefi")]
                {
                    let cr4: u32;
                    core::arch::asm!(
                        "mov {0}, cr4",
                        out(reg) cr4,
                        options(nostack, preserves_flags)
                    );
                    (cr4 & (1 << 18)) != 0
                }
                #[cfg(not(target_os = "uefi"))]
                {
                    true
                }
            };
            if !osxsave_cr4 {
                false
            } else if (_xgetbv(0) & 0x6) != 0x6 {
                false
            } else {
                let max_leaf = __cpuid(0).eax;
                if max_leaf < 7 {
                    false
                } else {
                    __cpuid_count(7, 0).ebx & (1 << 5) != 0
                }
            }
        }
    };
    AVAILABLE.store(if available { 2 } else { 1 }, Ordering::Relaxed);
    available
}

/// Runtime AVX2 availability; always false on other architectures.
/// Compile-time + runtime AVX2 availability.
///
/// `x86_64-unknown-uefi` disables SSE/AVX in the target spec and uses the
/// soft-float ABI, so `#[target_feature(enable = "avx2")]` is rejected there
/// and AVX2 intrinsics compiled without the feature degrade to extremely
/// slow un-inlined code. The vector helpers are therefore only used when the
/// crate itself is built with `-C target-feature=+avx2` (a CPU that
/// guarantees AVX2), matching the pre-existing cfg design of this crate.
#[inline]
fn simd_avx2() -> bool {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        avx2_available()
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    {
        false
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
unsafe fn blend_alpha_avx2(src: *const u32, dst: *mut u32, len: usize) {
    use core::arch::x86_64::*;

    let zero = _mm256_setzero_si256();
    let full_alpha = _mm256_set1_epi32(255);
    let mut px = 0usize;

    while px + 8 <= len {
        let sp = _mm256_loadu_si256(src.add(px) as *const __m256i);
        let a = _mm256_srli_epi32(sp, 24);
        let zero_alpha = _mm256_cmpeq_epi32(a, zero);
        if _mm256_movemask_epi8(zero_alpha) == -1 {
            px += 8;
            continue;
        }

        let opaque_alpha = _mm256_cmpeq_epi32(a, full_alpha);
        if _mm256_movemask_epi8(opaque_alpha) == -1 {
            _mm256_storeu_si256(dst.add(px) as *mut __m256i, sp);
            px += 8;
            continue;
        }

        // Mixed-alpha blocks are relatively rare in the compositor. Keep the
        // exact scalar blend here: LLVM's x86 UEFI legalizer crashes on the
        // AVX2 32-bit multiply sequence during fat LTO. Fully transparent and
        // fully opaque blocks still take the 8-pixel AVX2 fast paths above.
        for lane in 0..8 {
            let pixel = *src.add(px + lane);
            let alpha = pixel >> 24;
            if alpha != 0 {
                let old = *dst.add(px + lane);
                *dst.add(px + lane) = blend_u32(old, pixel, alpha);
            }
        }
        px += 8;
    }

    for i in px..len {
        let sp = *src.add(i);
        let a = sp >> 24;
        if a != 0 {
            let old = *dst.add(i);
            *dst.add(i) = blend_u32(old, sp, a);
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
unsafe fn blend_global_alpha_avx2(src: *const u32, dst: *mut u32, len: usize, alpha: u8) {
    use core::arch::x86_64::*;

    let zero = _mm256_setzero_si256();
    let a = _mm256_set1_epi16(alpha as i16);
    let inv = _mm256_set1_epi16((255 - alpha as u16) as i16);
    let one = _mm256_set1_epi16(1);
    let mut px = 0usize;
    while px + 8 <= len {
        let sp = _mm256_loadu_si256(src.add(px) as *const __m256i);
        let dp = _mm256_loadu_si256(dst.add(px) as *const __m256i);
        let sl = _mm256_unpacklo_epi8(sp, zero);
        let sh = _mm256_unpackhi_epi8(sp, zero);
        let dl = _mm256_unpacklo_epi8(dp, zero);
        let dh = _mm256_unpackhi_epi8(dp, zero);
        let sum_l = _mm256_add_epi16(_mm256_mullo_epi16(sl, a), _mm256_mullo_epi16(dl, inv));
        let sum_h = _mm256_add_epi16(_mm256_mullo_epi16(sh, a), _mm256_mullo_epi16(dh, inv));
        let div_l = _mm256_srli_epi16(
            _mm256_add_epi16(_mm256_add_epi16(sum_l, one), _mm256_srli_epi16(sum_l, 8)),
            8,
        );
        let div_h = _mm256_srli_epi16(
            _mm256_add_epi16(_mm256_add_epi16(sum_h, one), _mm256_srli_epi16(sum_h, 8)),
            8,
        );
        let packed = _mm256_packus_epi16(div_l, div_h);
        _mm256_storeu_si256(dst.add(px) as *mut __m256i, packed);
        px += 8;
    }
    for i in px..len {
        *dst.add(i) = blend_u32(*dst.add(i), *src.add(i), alpha as u32);
    }
}

#[inline(always)]
fn div255(x: u32) -> u32 {
    (x + 1 + (x >> 8)) >> 8
}

/// Copy one scanline, skipping `Color::TRANSPARENT` (0x0000_0000) source
/// pixels. Opaque 8-pixel blocks are probed with one AVX2 compare and stored
/// in the same pass, so an opaque window row costs one read and one write
/// instead of the old "scan the whole row, then copy it" two-pass loop.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
unsafe fn blit_row_keyed_avx2(src: *const u32, dst: *mut u32, len: usize) {
    use core::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let mut x = 0usize;
    while x + 8 <= len {
        let sp = _mm256_loadu_si256(src.add(x) as *const __m256i);
        let is_zero = _mm256_cmpeq_epi32(sp, zero);
        if _mm256_movemask_epi8(is_zero) == 0 {
            _mm256_storeu_si256(dst.add(x) as *mut __m256i, sp);
        } else {
            for i in x..x + 8 {
                let p = *src.add(i);
                if p != 0 {
                    *dst.add(i) = p;
                }
            }
        }
        x += 8;
    }
    while x < len {
        let p = *src.add(x);
        if p != 0 {
            *dst.add(x) = p;
        }
        x += 1;
    }
}

#[inline]
fn blit_row_keyed(src: &[u32], dst: &mut [u32], avx2: bool) {
    let len = src.len().min(dst.len());
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    if avx2 {
        unsafe { blit_row_keyed_avx2(src.as_ptr(), dst.as_mut_ptr(), len) };
        return;
    }
    let _ = avx2;
    // Scalar path (default x86_64-unknown-uefi build and non-x86): check
    // four pixels per iteration so the common opaque row takes one branch
    // per four stores.
    let mut i = 0usize;
    while i + 4 <= len {
        let p0 = src[i];
        let p1 = src[i + 1];
        let p2 = src[i + 2];
        let p3 = src[i + 3];
        if p0 != 0 && p1 != 0 && p2 != 0 && p3 != 0 {
            dst[i] = p0;
            dst[i + 1] = p1;
            dst[i + 2] = p2;
            dst[i + 3] = p3;
        } else {
            if p0 != 0 {
                dst[i] = p0;
            }
            if p1 != 0 {
                dst[i + 1] = p1;
            }
            if p2 != 0 {
                dst[i + 2] = p2;
            }
            if p3 != 0 {
                dst[i + 3] = p3;
            }
        }
        i += 4;
    }
    while i < len {
        let p = src[i];
        if p != 0 {
            dst[i] = p;
        }
        i += 1;
    }
}

/// `composit_shadow_alpha` scanline: scale the destination RGB by
/// (255 - alpha) / 255 where the source low byte carries the shadow alpha.
/// Processes eight pixels per vector; lanes with alpha 0 keep the destination
/// untouched exactly like the scalar `continue`.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
unsafe fn shadow_alpha_row_avx2(src: *const u32, dst: *mut u32, len: usize) {
    use core::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let mask_ff = _mm256_set1_epi32(0xff);
    let full = _mm256_set1_epi32(255);
    let opaque_tag = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let one = _mm256_set1_epi32(1);
    let mut x = 0usize;
    while x + 8 <= len {
        let sp = _mm256_loadu_si256(src.add(x) as *const __m256i);
        let a = _mm256_and_si256(sp, mask_ff);
        let is_zero = _mm256_cmpeq_epi32(a, zero);
        if _mm256_movemask_epi8(is_zero) == -1 {
            x += 8;
            continue;
        }
        let inv = _mm256_sub_epi32(full, a);
        let dp = _mm256_loadu_si256(dst.add(x) as *const __m256i);
        let dr = _mm256_and_si256(_mm256_srli_epi32(dp, 16), mask_ff);
        let dg = _mm256_and_si256(_mm256_srli_epi32(dp, 8), mask_ff);
        let db = _mm256_and_si256(dp, mask_ff);
        let rp = _mm256_mullo_epi32(dr, inv);
        let gp = _mm256_mullo_epi32(dg, inv);
        let bp = _mm256_mullo_epi32(db, inv);
        let r = _mm256_srli_epi32(
            _mm256_add_epi32(_mm256_add_epi32(rp, one), _mm256_srli_epi32(rp, 8)),
            8,
        );
        let g = _mm256_srli_epi32(
            _mm256_add_epi32(_mm256_add_epi32(gp, one), _mm256_srli_epi32(gp, 8)),
            8,
        );
        let b = _mm256_srli_epi32(
            _mm256_add_epi32(_mm256_add_epi32(bp, one), _mm256_srli_epi32(bp, 8)),
            8,
        );
        let blended = _mm256_or_si256(
            opaque_tag,
            _mm256_or_si256(_mm256_slli_epi32(r, 16), _mm256_or_si256(_mm256_slli_epi32(g, 8), b)),
        );
        // Keep the original destination pixel wherever alpha == 0.
        let out = _mm256_blendv_epi8(blended, dp, is_zero);
        _mm256_storeu_si256(dst.add(x) as *mut __m256i, out);
        x += 8;
    }
    while x < len {
        let a = *src.add(x) & 0xff;
        if a != 0 {
            let inv = 255 - a;
            let bg = *dst.add(x);
            let r = div255(((bg >> 16) & 0xff) * inv);
            let g = div255(((bg >> 8) & 0xff) * inv);
            let b = div255((bg & 0xff) * inv);
            *dst.add(x) = 0xff00_0000 | (r << 16) | (g << 8) | b;
        }
        x += 1;
    }
}

#[inline]
fn shadow_alpha_row(src: &[u32], dst: &mut [u32], avx2: bool) {
    let len = src.len().min(dst.len());
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    if avx2 {
        unsafe { shadow_alpha_row_avx2(src.as_ptr(), dst.as_mut_ptr(), len) };
        return;
    }
    let _ = avx2;
    for i in 0..len {
        let a = src[i] & 0xFF;
        if a == 0 {
            continue;
        }
        let inv = 255 - a;
        let bg = dst[i];
        let r = div255(((bg >> 16) & 0xFF) * inv);
        let g = div255(((bg >> 8) & 0xFF) * inv);
        let b = div255((bg & 0xFF) * inv);
        dst[i] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
    }
}

enum LayerBuffer {
    Owned(Vec<u32>),
    Borrowed { ptr: *mut u32, len: usize },
}

impl Deref for LayerBuffer {
    type Target = [u32];

    fn deref(&self) -> &[u32] {
        match self {
            Self::Owned(buffer) => buffer,
            Self::Borrowed { ptr, len } => unsafe { core::slice::from_raw_parts(*ptr, *len) },
        }
    }
}

impl DerefMut for LayerBuffer {
    fn deref_mut(&mut self) -> &mut [u32] {
        match self {
            Self::Owned(buffer) => buffer,
            Self::Borrowed { ptr, len } => {
                unsafe { core::slice::from_raw_parts_mut(*ptr, *len) }
            }
        }
    }
}

pub struct LayerSystem {
    pub(crate) width: usize,
    pub(crate) height: usize,
    buf: LayerBuffer,
    frame_count: u64,
    clip_stack: Vec<(usize, usize, usize, usize)>,
    clip: Option<(usize, usize, usize, usize)>,
    dirty: bool,
    dirty_x0: usize,
    dirty_y0: usize,
    dirty_x1: usize,
    dirty_y1: usize,
}


