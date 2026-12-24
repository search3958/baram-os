//! Host benchmark for the LayerSystem compositing hot paths.
//!
//! Run on the host (no UEFI required):
//!
//! ```text
//! RUSTFLAGS="-C target-feature=+avx2" cargo +nightly run --release \
//!     -p baram-core --no-default-features --example layer_bench \
//!     --target x86_64-unknown-linux-musl
//! ```
//!
//! The numbers are host wall-clock measures of the exact routines the
//! compositor executes on every damage rect, so Before/After runs can be
//! compared directly. They are not a frame-time claim for real hardware.

use baram_core::{Color, LayerSystem};
use std::hint::black_box;
use std::time::Instant;

fn bench<F: FnMut()>(name: &str, pixels: u64, iters: u32, mut f: F) {
    // Warm up caches and any lazy squircle tables.
    for _ in 0..3 {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let per_iter = elapsed.as_nanos() as f64 / iters as f64;
    let mpix = pixels as f64 * iters as f64 / elapsed.as_secs_f64() / 1e6;
    println!(
        "{name:40} {:>10.1} us/op  {:>8.1} Mpix/s",
        per_iter / 1000.0,
        mpix
    );
}

fn opaque_layer(w: usize, h: usize, base: u32) -> LayerSystem {
    let mut layer = LayerSystem::new(w, h);
    layer.buf_mut().fill(Color(base).0);
    layer
}

fn main() {
    let (sw, sh) = (1280usize, 720usize);
    let mut dst = LayerSystem::new(sw, sh);
    dst.buf_mut().fill(Color::rgb(0x30, 0x40, 0x50).0);

    // A 900x600 window layer: opaque interior, rounded-card corner pixels
    // left transparent, matching what window layers look like to the compositor.
    let (ww, wh) = (900usize, 600usize);
    let mut win_opaque = opaque_layer(ww, wh, 0xf3f3f3_ff);
    let mut win_alpha_key = win_opaque.buf_ref().to_vec();
    for (x, y) in [(0usize, 0usize), (1, 0), (0, 1), (ww - 1, 0), (0, wh - 1)] {
        win_alpha_key[y * ww + x] = 0;
    }
    let win_keyed = {
        let mut l = LayerSystem::new(ww, wh);
        l.buf_mut().copy_from_slice(&win_alpha_key);
        l
    };

    // Alpha layer (cursor / overlay style): 25% blended pixels.
    let mut alpha_src = LayerSystem::new_transparent(64, 64);
    for (i, px) in alpha_src.buf_mut().iter_mut().enumerate() {
        *px = 0x40_20_10_00 | ((i as u32 * 53) & 0xff);
    }
    let shadow = LayerSystem::new_transparent(ww + 64, wh + 64);

    let iters = 200;
    let win_px = (ww * wh) as u64;

    bench("composit_rect_opaque 900x600", win_px, iters, || {
        dst.composit_rect_opaque(&win_opaque, 100, 60, 0, 0, ww, wh);
        black_box(&mut dst);
    });
    bench("composit_rect 900x600 (opaque src)", win_px, iters, || {
        dst.composit_rect(&win_opaque, 100, 60, 0, 0, ww, wh);
        black_box(&mut dst);
    });
    bench("composit_rect 900x600 (alpha-keyed)", win_px, iters, || {
        dst.composit_rect(&win_keyed, 100, 60, 0, 0, ww, wh);
        black_box(&mut dst);
    });
    bench("composit_rounded 900x600 r=18", win_px, iters, || {
        dst.composit_rounded(&win_opaque, 100, 60, 0, 0, ww, wh, 18);
        black_box(&mut dst);
    });
    bench("composit_rounded 900x600 keyed r=18", win_px, iters, || {
        dst.composit_rounded(&win_keyed, 100, 60, 0, 0, ww, wh, 18);
        black_box(&mut dst);
    });
    bench("composit_shadow_alpha 964x664", (964 * 664) as u64, 50, || {
        dst.composit_shadow_alpha(&shadow, 36, 28, 0, 0, 964, 664);
        black_box(&mut dst);
    });
    bench("composit_rect_global_alpha 964x664 a=128", (964 * 664) as u64, 100, || {
        dst.composit_rect_global_alpha(win_opaque.buf_ref(), ww, wh, 100, 60, 128);
        black_box(&mut dst);
    });
    bench("composit_rect_alpha 64x64", 64 * 64, 2000, || {
        dst.composit_rect_alpha(&alpha_src, 640, 360, 0, 0, 64, 64);
        black_box(&mut dst);
    });
    bench("fill_rounded_rect 600x400 r=18", 600 * 400, 200, || {
        dst.fill_rounded_rect(40, 40, 600, 400, 18, Color::rgb(0x22, 0x33, 0x44));
        black_box(&mut dst);
    });
    let full = vec![0xff66_5544u32; sw * sh];
    bench("copy_from_screen_buffer 1280x720", (sw * sh) as u64, 200, || {
        dst.copy_from_screen_buffer(&full);
        black_box(&mut dst);
    });

    // Representative partial-damage frame: wallpaper restore of a 300x200
    // rect, three overlapping windows, and the taskbar strip.
    src_restore(&mut dst, sw, sh, &full);
    bench("damage frame 300x200 (restore+3win+taskbar)", (sw * sh) as u64, 200, || {
        dst.push_clip(200, 150, 500, 350);
        dst.copy_from_screen_buffer(&full);
        dst.composit_rounded(&win_keyed, 210, 160, 0, 0, ww, wh, 18);
        dst.composit_rounded(&win_opaque, 260, 200, 0, 0, ww, wh, 18);
        dst.composit_rect_opaque(&win_opaque, 300, 220, 0, 0, ww, wh);
        dst.composit_rect_opaque(&win_opaque, 0, sh - 48, 0, 0, sw, 48);
        dst.pop_clip();
        black_box(&mut dst);
    });
}

fn src_restore(dst: &mut LayerSystem, w: usize, h: usize, src: &[u32]) {
    dst.push_clip(0, 0, w, h);
    dst.copy_from_screen_buffer(src);
    dst.pop_clip();
}
