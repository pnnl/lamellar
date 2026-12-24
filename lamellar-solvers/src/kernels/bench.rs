//! Kernel microbenchmark (an ignored test): the kernels before the rewrite (`ref`) against the current ones, sizes
//! from in-cache to DRAM-bound, interleaved repetitions. Not a correctness test; run it by name:
//!
//! ```text
//! K2_SIZES=1000,1000000 K2_KS=1,16 K2_REPS=10 K2_THREADS=1 \
//!   cargo test --profile release-dev --lib kernels::bench -- --ignored --nocapture
//! ```
//!
//! One line per measurement: `K2BENCH kernel=.. n=.. k=.. thr=.. variant=.. rep=.. ns=.. bytes=..` (`ns` per call,
//! `bytes` the compulsory traffic of one call). `K2_THREADS` > 1 runs every kernel with `par` on a pool of that size.

use super::reference as old;
use super::{Host, Kernels};
use crate::{VCHUNK, c64};
use rayon::prelude::*;
use std::hint::black_box;
use std::time::Instant;

fn env_list(name: &str, default: &str) -> Vec<usize> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .filter_map(|s| s.trim().parse::<f64>().ok())
        .map(|x| x as usize)
        .collect()
}

fn env_strs(name: &str, default: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The benchmark variants: `ref` (before the rewrite), `a` (the default kernels) and, with `simd-kernels`, `b-lanes`,
/// `b-avx2`, `b-fma` (see `call_simd`).
fn variants() -> Vec<String> {
    let all = if cfg!(feature = "simd-kernels") {
        "ref,a,b-lanes,b-avx2,b-fma"
    } else {
        "ref,a"
    };
    env_strs("K2_VARIANTS", all)
}

/// Seconds of `f` per call: calibrated to about `target` seconds per sample.
fn time_per_call(f: &mut dyn FnMut(), iters: usize) -> f64 {
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    t.elapsed().as_secs_f64() / iters as f64
}

struct Data {
    v: Vec<Vec<c64>>,
    w: Vec<c64>,
    h: Vec<f64>,
    hc: Vec<c64>,
    vf: Vec<Vec<f64>>,
    wf: Vec<f64>,
    hf: Vec<f64>,
    /// the destination of the triad (not one of `vf`)
    tf: Vec<f64>,
}

/// The read-only inputs of a call, borrowed once per kernel (no allocation per call).
struct Ins<'a> {
    vr: Vec<&'a [c64]>,
    vfr: Vec<&'a [f64]>,
}

fn data(n: usize, k: usize) -> Data {
    let val = |i: usize, j: usize| {
        ((i.wrapping_mul(7919) ^ j.wrapping_mul(104_729)) % 1999) as f64 / 1999.0 - 0.5
    };
    let pad = env_list("K2_PAD", "0")[0];
    let v: Vec<Vec<c64>> = (0..k)
        .map(|j| {
            std::iter::repeat_n(c64::new(0.0, 0.0), pad * (j + 1))
                .chain((0..n).map(|i| c64::new(val(i, j), val(i + 3, j + 1))))
                .collect()
        })
        .collect();
    let w: Vec<c64> = (0..n).map(|i| c64::new(val(i, 99), val(i, 98))).collect();
    let vf: Vec<Vec<f64>> = (0..k)
        .map(|j| (0..n).map(|i| val(i, j + 7)).collect())
        .collect();
    let wf: Vec<f64> = (0..n).map(|i| val(i, 97)).collect();
    Data {
        tf: vec![0.0; n],
        h: (0..2 * k).map(|j| 1e-3 * (j as f64 + 1.0)).collect(),
        hc: (0..k).map(|j| c64::new(1e-3 * j as f64, -1e-3)).collect(),
        hf: (0..k).map(|j| 1e-3 * j as f64).collect(),
        v,
        w,
        vf,
        wf,
    }
}

/// One call of `kernel` in `variant` (`None` if the kernel has no such variant).
#[allow(clippy::too_many_arguments)]
fn call(
    kernel: &str,
    variant: &str,
    ins: &Ins<'_>,
    w: &mut [c64],
    wf: &mut [f64],
    tf: &mut [f64],
    (h, hc, hf): (&[f64], &[c64], &[f64]),
    par: bool,
) -> Option<()> {
    let (vr, vfr) = (&ins.vr, &ins.vfr);
    let r = variant == "ref";
    if !r && variant != "a" {
        return call_simd(kernel, variant, ins, w, wf, par);
    }
    match kernel {
        "dots" => {
            black_box(if r {
                old::local_dots(vr, w, par)
            } else {
                super::local_dots(vr, w, par)
            });
        }
        "dots_norm" => {
            black_box(if r {
                old::local_dots_norm(vr, w, par)
            } else {
                super::local_dots_norm(vr, w, par)
            });
        }
        "norm2" => {
            black_box(if r {
                old::local_norm2(w, par)
            } else {
                super::local_norm2(w, par)
            });
        }
        "re_dot" => {
            black_box(if r {
                old::local_re_dot(vr[0], w)
            } else {
                super::local_re_dot(vr[0], w)
            });
        }
        "sub_comb" => {
            if r {
                old::sub_comb(vr, h, w, par)
            } else {
                super::sub_comb(vr, h, w, par)
            }
        }
        "g_dot_c" => {
            black_box(if r {
                old::RefHost.local_dot(vr[0], w, par)
            } else {
                Host.local_dot(vr[0], w, par)
            });
        }
        "g_dot_f" => {
            black_box(if r {
                old::RefHost.local_dot(vfr[0], wf, par)
            } else {
                Host.local_dot(vfr[0], wf, par)
            });
        }
        "g_norm2_f" => {
            black_box(if r {
                old::RefHost.local_norm2(wf, par)
            } else {
                Host.local_norm2(wf, par)
            });
        }
        "g_dots_f" => {
            let mut out = vec![0.0; vfr.len()];
            if r {
                old::RefHost.local_dots(vfr, wf, par, &mut out)
            } else {
                Host.local_dots(vfr, wf, par, &mut out)
            }
            black_box(out);
        }
        "g_add_comb_c" => {
            if r {
                old::RefHost.add_comb(vr, hc, w, par)
            } else {
                Host.add_comb(vr, hc, w, par)
            }
        }
        "g_add_comb_f" => {
            if r {
                old::RefHost.add_comb(vfr, hf, wf, par)
            } else {
                Host.add_comb(vfr, hf, wf, par)
            }
        }
        "g_axpy_c" => {
            let a = c64::new(1e-9, 0.0);
            if r {
                old::RefHost.axpy(a, vr[0], w, par)
            } else {
                Host.axpy(a, vr[0], w, par)
            }
        }
        "g_axpy_f" => {
            if r {
                old::RefHost.axpy(1e-9, vfr[0], wf, par)
            } else {
                Host.axpy(1e-9, vfr[0], wf, par)
            }
        }
        "g_xpay_c" => {
            let a = c64::new(0.5, 0.0);
            if r {
                old::RefHost.xpay(vr[0], a, w, par)
            } else {
                Host.xpay(vr[0], a, w, par)
            }
        }
        "stream_read" => {
            // the bandwidth yardstick: 16 independent f64 sums over the words of v0 (no variants)
            if r {
                return None;
            }
            let sum16 = |s: &[f64]| {
                let mut acc = [0.0f64; 16];
                for c in s.as_chunks::<16>().0 {
                    for (a, &x) in acc.iter_mut().zip(c) {
                        *a += x;
                    }
                }
                acc
            };
            if par {
                // on the pool, by chunks: the per-socket / per-node yardstick
                let parts: Vec<[f64; 16]> = vfr[0].par_chunks(VCHUNK).map(sum16).collect();
                black_box(parts);
            } else {
                black_box(sum16(vfr[0]));
            }
        }
        "stream_triad" => {
            if r {
                return None;
            }
            let triad = |((t, b), c): ((&mut [f64], &[f64]), &[f64])| {
                for ((x, &y), &z) in t.iter_mut().zip(b).zip(c) {
                    *x = y + 1e-9 * z;
                }
            };
            if par {
                tf.par_chunks_mut(VCHUNK)
                    .zip(vfr[0].par_chunks(VCHUNK))
                    .zip(vfr[1].par_chunks(VCHUNK))
                    .for_each(triad);
            } else {
                triad(((&mut *tf, vfr[0]), vfr[1]));
            }
            black_box(&tf);
        }
        _ => return None,
    }
    Some(())
}

/// The fixed-lane-order variants (feature `simd-kernels`): `b-lanes` (safe model, no FMA), `b-avx2` (AVX2 code, no
/// FMA), `b-fma` (AVX2+FMA code); reductions only.
#[cfg(feature = "simd-kernels")]
fn call_simd(
    kernel: &str,
    variant: &str,
    ins: &Ins<'_>,
    w: &mut [c64],
    wf: &mut [f64],
    par: bool,
) -> Option<()> {
    use super::lanes::{Sel, accel_available};
    let sel = match variant {
        "b-lanes" => Sel {
            fma: false,
            accel: false,
        },
        "b-avx2" if accel_available(false) => Sel {
            fma: false,
            accel: true,
        },
        "b-fma" if accel_available(true) => Sel {
            fma: true,
            accel: true,
        },
        _ => return None,
    };
    let s = Some(sel);
    let (vr, vfr) = (&ins.vr, &ins.vfr);
    match kernel {
        "dots" => drop(black_box(super::local_dots_impl(s, vr, w, par, false))),
        "dots_norm" => drop(black_box(super::local_dots_impl(s, vr, w, par, true))),
        "norm2" => _ = black_box(super::local_norm2_with(s, w, par)),
        "re_dot" => _ = black_box(super::local_re_dot_with(s, vr[0], w)),
        "g_dot_c" => _ = black_box(super::gen_dot_with(s, vr[0], w, par, true)),
        "g_dot_f" => _ = black_box(super::gen_dot_with(s, vfr[0], wf, par, true)),
        "g_norm2_f" => _ = black_box(super::gen_norm2_with(s, wf, par)),
        "g_dots_f" => {
            let mut out = vec![0.0; vfr.len()];
            super::gen_dots_with(s, vfr, wf, par, &mut out);
            black_box(out);
        }
        _ => return None,
    }
    Some(())
}

#[cfg(not(feature = "simd-kernels"))]
fn call_simd(_: &str, _: &str, _: &Ins<'_>, _: &mut [c64], _: &mut [f64], _: bool) -> Option<()> {
    None
}

/// Compulsory bytes moved by one call.
fn bytes(kernel: &str, n: usize, k: usize) -> usize {
    let (c, f) = (16 * n, 8 * n);
    match kernel {
        "dots" | "dots_norm" => (k + 1) * c,
        "norm2" => c,
        "re_dot" | "g_dot_c" => 2 * c,
        "sub_comb" | "g_add_comb_c" => (k + 2) * c,
        "g_dot_f" => 2 * f,
        "g_norm2_f" => f,
        "g_dots_f" => (k + 1) * f,
        "g_add_comb_f" => (k + 2) * f,
        "g_axpy_c" | "g_xpay_c" => 3 * c,
        "g_axpy_f" => 3 * f,
        "stream_read" => f,
        "stream_triad" => 3 * f,
        _ => 0,
    }
}

/// Kernels whose cost scales with the vector count (the others run at `k = 1` only).
fn multi(kernel: &str) -> bool {
    matches!(
        kernel,
        "dots" | "dots_norm" | "sub_comb" | "g_dots_f" | "g_add_comb_c" | "g_add_comb_f"
    )
}

#[test]
#[ignore = "benchmark: run by name with --ignored --nocapture"]
fn kernel_bench() {
    let sizes = env_list("K2_SIZES", "1000,10000,100000,1000000,10000000");
    let ks = env_list("K2_KS", "1,4,16,64");
    let reps = env_list("K2_REPS", "10")[0];
    let threads = env_list("K2_THREADS", "1")[0].max(1);
    let max_elems = env_list("K2_MAX_ELEMS", "200000000")[0];
    let target = 0.02;
    let kernels = env_strs(
        "K2_KERNELS",
        "dots,dots_norm,norm2,re_dot,sub_comb,g_dot_c,g_dot_f,g_norm2_f,g_dots_f,g_add_comb_c,g_add_comb_f,g_axpy_c,g_axpy_f,g_xpay_c,stream_read,stream_triad",
    );
    let vars = variants();
    let par = threads > 1;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap();
    pool.install(|| {
        for &n in &sizes {
            for &k in &ks {
                for kernel in &kernels {
                    if (!multi(kernel) && k != ks[0]) || (k + 2) * n > max_elems {
                        continue;
                    }
                    let kk = if multi(kernel) { k } else { 2 };
                    let d = data(n, kk);
                    let ins = Ins {
                        vr: d.v.iter().map(|x| &x[x.len() - n..]).collect(),
                        vfr: d.vf.iter().map(|x| x.as_slice()).collect(),
                    };
                    let (mut w, mut wf, mut tf) = (d.w.clone(), d.wf.clone(), d.tf.clone());
                    let hs = (d.h.as_slice(), d.hc.as_slice(), d.hf.as_slice());
                    let mut run = |v: &str| call(kernel, v, &ins, &mut w, &mut wf, &mut tf, hs, par);
                    // calibrate on the first variant that runs
                    let mut iters = 0;
                    for v in &vars {
                        if run(v).is_some() {
                            let t = time_per_call(&mut || _ = run(v), 1);
                            iters = ((target / t.max(1e-9)) as usize).clamp(1, 1_000_000);
                            break;
                        }
                    }
                    if iters == 0 {
                        continue;
                    }
                    for rep in 0..reps {
                        for v in &vars {
                            if run(v).is_none() {
                                continue;
                            }
                            let t = time_per_call(&mut || _ = run(v), iters);
                            println!(
                                "K2BENCH kernel={kernel} n={n} k={} thr={threads} variant={v} rep={rep} ns={:.1} bytes={}",
                                if multi(kernel) { k } else { 1 },
                                t * 1e9,
                                bytes(kernel, n, if multi(kernel) { k } else { 1 })
                            );
                        }
                    }
                }
            }
        }
    });
}
