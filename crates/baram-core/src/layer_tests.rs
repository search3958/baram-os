//! Host tests for the compositor hot paths. They pin the AVX2 runtime paths
//! to the scalar reference so the optimized blit/shadow/blend loops cannot
//! drift from the original pixel semantics.

use super::*;
use crate::color::Color;

fn lcg(state: &mut u64) -> u32 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (*state >> 32) as u32
}

#[test]
fn keyed_blit_avx2_matches_scalar() {
    let mut seed = 0x1234_5678_9abc_def0u64;
    for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 63, 64, 65, 333] {
        let mut src = alloc::vec::Vec::with_capacity(len);
        for i in 0..len {
            let mut v = lcg(&mut seed) | 0x0100_0000;
            if i % 11 == 3 || i % 37 == 0 {
                v = Color::TRANSPARENT.0;
            }
            src.push(v);
        }
        let dst_init: alloc::vec::Vec<u32> = (0..len).map(|_| lcg(&mut seed)).collect();
        let mut a = dst_init.clone();
        let mut b = dst_init.clone();
        blit_row_keyed(&src, &mut a, false);
        #[cfg(target_arch = "x86_64")]
        if avx2_available() {
            blit_row_keyed(&src, &mut b, true);
            assert_eq!(a, b, "len {len}");
        }
        for i in 0..len {
            if src[i] == 0 {
                assert_eq!(a[i], dst_init[i], "transparent pixel must leave dst");
            } else {
                assert_eq!(a[i], src[i]);
            }
        }
    }
}

#[test]
fn shadow_alpha_avx2_matches_scalar() {
    let mut seed = 0xdead_beef_cafe_f00du64;
    for len in [0usize, 1, 5, 8, 13, 32, 257] {
        let mut src = alloc::vec::Vec::with_capacity(len);
        let mut dst_init = alloc::vec::Vec::with_capacity(len);
        for _ in 0..len {
            let a = lcg(&mut seed) % 256;
            src.push(a);
            dst_init.push(0xff00_0000 | (lcg(&mut seed) & 0x00ff_ffff));
        }
        let mut a = dst_init.clone();
        let mut b = dst_init.clone();
        shadow_alpha_row(&src, &mut a, false);
        #[cfg(target_arch = "x86_64")]
        if avx2_available() {
            shadow_alpha_row(&src, &mut b, true);
            assert_eq!(a, b, "len {len}");
        }
        for i in 0..len {
            let alpha = src[i] & 0xff;
            if alpha == 0 {
                assert_eq!(a[i], dst_init[i]);
            } else {
                let inv = 255 - alpha;
                let bg = dst_init[i];
                let r = ((bg >> 16) & 0xff) * inv / 255;
                let g = ((bg >> 8) & 0xff) * inv / 255;
                let b = (bg & 0xff) * inv / 255;
                assert_eq!(a[i], 0xff00_0000 | (r << 16) | (g << 8) | b);
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
#[test]
fn avx2_alpha_blend_matches_scalar() {
    if !avx2_available() {
        return;
    }
    let mut seed = 0x0bad_5eed_1357_9bdfu64;
    let len = 61usize;
    for alpha in [0u8, 1, 37, 128, 254, 255] {
        let src: alloc::vec::Vec<u32> = (0..len)
            .map(|_| 0xff00_0000 | (lcg(&mut seed) & 0x00ff_ffff))
            .collect();
        let dst_init: alloc::vec::Vec<u32> = (0..len)
            .map(|_| 0xff00_0000 | (lcg(&mut seed) & 0x00ff_ffff))
            .collect();
        let mut avx = dst_init.clone();
        for row in [&src[..8.min(len)], &src[..len]] {
            let mut d = dst_init.clone();
            let mut n = row.len();
            unsafe { blend_global_alpha_avx2(row.as_ptr(), d.as_mut_ptr(), n, alpha) };
            let mut s = dst_init.clone();
            for i in 0..n {
                s[i] = blend_u32(s[i], row[i], alpha as u32);
            }
            assert_eq!(d, s, "global alpha {alpha} len {n}");
            n = 0;
            let _ = n;
        }
        {
            let mut d = dst_init.clone();
            unsafe { blend_alpha_avx2(src.as_ptr(), d.as_mut_ptr(), len) };
            let mut s = dst_init.clone();
            for i in 0..len {
                let a = src[i] >> 24;
                if a != 0 {
                    s[i] = blend_u32(s[i], src[i], a);
                }
            }
            assert_eq!(d, s);
            avx.clear();
        }
    }
}

#[test]
fn composit_rect_skips_transparent_and_keeps_bounds() {
    let mut dst = LayerSystem::new(64, 64);
    dst.buf_mut().fill(Color::rgb(1, 2, 3).0);
    let mut src = LayerSystem::new(20, 20);
    src.buf_mut().fill(Color::rgb(200, 100, 50).0);
    src.buf_mut()[5 * 20 + 5] = Color::TRANSPARENT.0;
    src.buf_mut()[6 * 20 + 5] = Color::TRANSPARENT.0;
    dst.composit_rect(&src, 10, 10, 0, 0, 20, 20);
    assert_eq!(dst.get_pixel(14, 14), Color::rgb(200, 100, 50));
    // Transparent source pixels (5,5) and (5,6) land at (15,15) and (15,16)
    // and leave the destination untouched.
    assert_eq!(dst.get_pixel(15, 15), Color::rgb(1, 2, 3));
    assert_eq!(dst.get_pixel(15, 16), Color::rgb(1, 2, 3));
    assert_eq!(dst.get_pixel(16, 17), Color::rgb(200, 100, 50));
    // Outside the blit rect nothing changed.
    assert_eq!(dst.get_pixel(9, 10), Color::rgb(1, 2, 3));
    assert_eq!(dst.get_pixel(30, 10), Color::rgb(1, 2, 3));
}

#[test]
fn composit_rounded_matches_rect_for_opaque_interior() {
    let mut a = LayerSystem::new(120, 90);
    let mut b = LayerSystem::new(120, 90);
    a.buf_mut().fill(Color::rgb(9, 9, 9).0);
    b.buf_mut().fill(Color::rgb(9, 9, 9).0);
    let mut win = LayerSystem::new(80, 60);
    win.buf_mut().fill(Color::rgb(240, 241, 242).0);
    // Transparent corners, like a window layer.
    for y in 0..16 {
        for x in 0..16 {
            if x + y < 16 {
                win.buf_mut()[y * 80 + x] = Color::TRANSPARENT.0;
            }
        }
    }
    a.composit_rounded(&win, 20, 10, 0, 0, 80, 60, 16);
    b.composit_rect(&win, 20, 10, 0, 0, 80, 60);
    // Interior rows (away from top/bottom corner bands) are identical; the
    // rounded path only differs where the squircle edge clips the corners.
    for y in 10 + 16..10 + 60 - 16 {
        for x in 20..20 + 80 {
            assert_eq!(
                a.get_pixel(x, y),
                b.get_pixel(x, y),
                "mismatch at ({x},{y})"
            );
        }
    }
    // The transparent corner stays background.
    assert_eq!(a.get_pixel(20, 10), Color::rgb(9, 9, 9));
    assert_eq!(a.get_pixel(20 + 40, 10 + 30), Color::rgb(240, 241, 242));
}

#[test]
fn shadow_alpha_composites_over_destination() {
    let mut dst = LayerSystem::new(32, 8);
    dst.buf_mut().fill(Color::rgb(200, 200, 200).0);
    let mut shadow = LayerSystem::new_transparent(32, 8);
    for px in shadow.buf_mut().iter_mut() {
        *px = 51; // alpha 51 / 255 => dst * 204 / 255 = 160
    }
    dst.composit_shadow_alpha(&shadow, 0, 0, 0, 0, 32, 8);
    let expect = 200u32 * 204 / 255;
    assert_eq!(dst.get_pixel(5, 5), Color::rgb(expect as u8, expect as u8, expect as u8));
}
