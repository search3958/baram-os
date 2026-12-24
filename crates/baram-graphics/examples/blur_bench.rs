//! Host benchmark for the blur routines used by the title bar, taskbar glass
//! and wallpaper path.
//!
//! ```text
//! cargo +nightly run --release -p baram-graphics --no-default-features \
//!     --example blur_bench --target x86_64-unknown-linux-musl
//! ```
//!
//! Deliberately built WITHOUT `-C target-feature=+avx2`: that matches the
//! x86_64-unknown-uefi build, where AVX2 must be runtime-dispatched.

use baram_graphics::blur;
use std::hint::black_box;
use std::time::Instant;

fn bench<F: FnMut()>(name: &str, iters: u32, mut f: F) {
    for _ in 0..3 {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let per = start.elapsed().as_nanos() as f64 / iters as f64;
    println!("{name:44} {:>10.1} us/op", per / 1000.0);
}

fn checksum(buf: &[u32]) -> u64 {
    buf.iter().fold(0u64, |acc, &p| {
        acc.wrapping_mul(1099511628211)
            .wrapping_add(p as u64)
    })
}

fn main() {
    let (w, h) = (1280usize, 64usize);
    let src: Vec<u32> = (0..w * h)
        .map(|i| 0xff00_0000 | (((i as u32).wrapping_mul(2654435761)) & 0x00ff_ffff))
        .collect();
    let mut dst = vec![0u32; w * h];

    bench("gaussian blur_r=6 1280x64", 500, || {
        blur::blur_region_to(&src, &mut dst, w, 0, h, 6);
        black_box(&dst);
    });
    println!(
        "  gaussian r=6 output checksum {:016x} (zero = blur produced no pixels)",
        checksum(&dst)
    );

    dst.fill(0);
    bench("box 2-pass blur_r=26 1280x64", 100, || {
        blur::blur_region_to(&src, &mut dst, w, 0, h, 26);
        black_box(&dst);
    });
    println!("  box r=26 output checksum  {:016x}", checksum(&dst));

    dst.fill(0);
    bench("single box blur_r=30 1280x64", 200, || {
        blur::blur_region_to_single_box(&src, &mut dst, w, 0, h, 30);
        black_box(&dst);
    });
    println!("  single box r=30 checksum  {:016x}", checksum(&dst));

    // Full taskbar strip blur (48 px) at r=30, the per-frame glass path.
    let strip_h = 48usize;
    let strip_src = &src[..w * strip_h];
    let mut strip_dst = vec![0u32; w * strip_h];
    bench("taskbar strip 1280x48 r=30 (single box)", 200, || {
        blur::blur_region_to_single_box(strip_src, &mut strip_dst, w, 0, strip_h, 30);
        black_box(&strip_dst);
    });
}
