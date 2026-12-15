//! ARR-SKCH1: one-sided iterator adapters (`skip`, `step_by`, `chunks`, `zip`) and their combinations yield what the
//! same std adapters yield on a `Vec` of the array's contents, through `into_iter` and `into_stream`, for several
//! array lengths (including empty), skip counts, steps and chunk sizes (including ragged and empty final chunks),
//! unbuffered and buffered, Block and Cyclic, on the whole array and on a sub-array.
//! Driven by `tests/one_sided_adapters.rs`; runs as a launched job (`-- --pes N`). Every PE runs every check on its
//! own; a failed check prints a `FAIL` line, and the PE exits with status 1 after the final barrier. Expected:
//! `ONE_SIDED_ADAPTERS PASSED` on every PE.
use futures_util::StreamExt;
use lamellar::array::iterator::one_sided_iterator::OneSidedIter;
use lamellar::array::prelude::*;
use std::fmt::Debug;

const LENS: &[usize] = &[0, 1, 2, 7, 16, 23];
const SKIPS: &[usize] = &[0, 1, 3, 8, 30];
const STEPS: &[usize] = &[1, 2, 3, 7];
const CHUNKS: &[usize] = &[1, 2, 3, 5, 24];
const BUFS: &[usize] = &[1, 4];

struct Ctx<'a> {
    world: &'a LamellarWorld,
    fails: usize,
    checks: usize,
}

impl Ctx<'_> {
    fn check<T: PartialEq + Debug>(&mut self, what: &str, got: T, want: T) {
        self.checks += 1;
        if got != want {
            self.fails += 1;
            println!(
                "[PE {}] FAIL {what}: got {got:?}, want {want:?}",
                self.world.my_pe()
            );
        }
    }
}

/// The one-sided iterator of `a` (unbuffered for `buf == 1`).
fn os(a: &AtomicArray<usize>, buf: usize) -> OneSidedIter<usize, AtomicArray<usize>> {
    if buf == 1 {
        a.onesided_iter()
    } else {
        a.buffered_onesided_iter(buf)
    }
}

/// Collect `it` both ways (`into_iter` and `into_stream`) and check each against `want`.
macro_rules! both {
    ($ctx:expr, $what:expr, $make:expr, $want:expr) => {{
        let want = $want;
        let got: Vec<_> = $make.into_iter().collect();
        $ctx.check(&format!("{} (into_iter)", $what), got, want.clone());
        let stream = $make.into_stream();
        let got: Vec<_> = $ctx.world.block_on(stream.collect::<Vec<_>>());
        $ctx.check(&format!("{} (into_stream)", $what), got, want);
    }};
}

fn chunked(v: &[usize], k: usize) -> Vec<Vec<usize>> {
    v.chunks(k).map(|c| c.to_vec()).collect()
}

fn run(ctx: &mut Ctx, a: &AtomicArray<usize>, v: &[usize], name: &str) {
    for &buf in BUFS {
        let tag = |s: String| format!("{name} buf {buf}: {s}");
        for &n in SKIPS {
            both!(
                ctx,
                tag(format!("skip({n})")),
                os(a, buf).skip(n),
                v.iter().copied().skip(n).collect::<Vec<_>>()
            );
        }
        for &s in STEPS {
            both!(
                ctx,
                tag(format!("step_by({s})")),
                os(a, buf).step_by(s),
                v.iter().copied().step_by(s).collect::<Vec<_>>()
            );
            for &n in SKIPS {
                both!(
                    ctx,
                    tag(format!("skip({n}).step_by({s})")),
                    os(a, buf).skip(n).step_by(s),
                    v.iter().copied().skip(n).step_by(s).collect::<Vec<_>>()
                );
                both!(
                    ctx,
                    tag(format!("step_by({s}).skip({n})")),
                    os(a, buf).step_by(s).skip(n),
                    v.iter().copied().step_by(s).skip(n).collect::<Vec<_>>()
                );
                // zip of two differently adapted iterators, and adapters over the zip
                let za: Vec<usize> = v.iter().copied().skip(n).collect();
                let zb: Vec<usize> = v.iter().copied().step_by(s).collect();
                let zipped: Vec<(usize, usize)> =
                    za.iter().copied().zip(zb.iter().copied()).collect();
                both!(
                    ctx,
                    tag(format!("skip({n}).zip(step_by({s}))")),
                    os(a, buf).skip(n).zip(os(a, buf).step_by(s)),
                    zipped.clone()
                );
                both!(
                    ctx,
                    tag(format!("skip({n}).zip(step_by({s})).step_by(2)")),
                    os(a, buf).skip(n).zip(os(a, buf).step_by(s)).step_by(2),
                    zipped.iter().copied().step_by(2).collect::<Vec<_>>()
                );
                both!(
                    ctx,
                    tag(format!("zip(step_by({s})).skip({n})")),
                    os(a, buf).zip(os(a, buf).step_by(s)).skip(n),
                    v.iter()
                        .copied()
                        .zip(zb.iter().copied())
                        .skip(n)
                        .collect::<Vec<_>>()
                );
            }
        }
        for &k in CHUNKS {
            both!(
                ctx,
                tag(format!("chunks({k})")),
                os(a, buf).chunks(k),
                chunked(v, k)
            );
            for &n in SKIPS {
                let skipped: Vec<usize> = v.iter().copied().skip(n).collect();
                both!(
                    ctx,
                    tag(format!("skip({n}).chunks({k})")),
                    os(a, buf).skip(n).chunks(k),
                    chunked(&skipped, k)
                );
                both!(
                    ctx,
                    tag(format!("chunks({k}).skip({n})")),
                    os(a, buf).chunks(k).skip(n),
                    chunked(v, k).into_iter().skip(n).collect::<Vec<_>>()
                );
                // re-chunking continues from where the first chunks stand
                both!(
                    ctx,
                    tag(format!("skip({n}).chunks({k}).chunks(2)")),
                    os(a, buf).skip(n).chunks(k).chunks(2),
                    chunked(&skipped, 2)
                );
                // chunks of a zip are cut from its first iterator
                both!(
                    ctx,
                    tag(format!("skip({n}).zip(..).chunks({k})")),
                    os(a, buf).skip(n).zip(os(a, buf)).chunks(k),
                    chunked(&skipped, k)
                );
                both!(
                    ctx,
                    tag(format!("chunks({k}).zip(skip({n}))")),
                    os(a, buf).chunks(k).zip(os(a, buf).skip(n)),
                    chunked(v, k)
                        .into_iter()
                        .zip(skipped.iter().copied())
                        .collect::<Vec<_>>()
                );
            }
            for &s in STEPS {
                let stepped: Vec<usize> = v.iter().copied().step_by(s).collect();
                both!(
                    ctx,
                    tag(format!("step_by({s}).chunks({k})")),
                    os(a, buf).step_by(s).chunks(k),
                    chunked(&stepped, k)
                );
                both!(
                    ctx,
                    tag(format!("chunks({k}).step_by({s})")),
                    os(a, buf).chunks(k).step_by(s),
                    chunked(v, k).into_iter().step_by(s).collect::<Vec<_>>()
                );
                for &n in SKIPS {
                    let sk_st: Vec<usize> = v.iter().copied().skip(n).step_by(s).collect();
                    both!(
                        ctx,
                        tag(format!("skip({n}).step_by({s}).chunks({k})")),
                        os(a, buf).skip(n).step_by(s).chunks(k),
                        chunked(&sk_st, k)
                    );
                    let st_sk: Vec<usize> = v.iter().copied().step_by(s).skip(n).collect();
                    both!(
                        ctx,
                        tag(format!("step_by({s}).skip({n}).chunks({k})")),
                        os(a, buf).step_by(s).skip(n).chunks(k),
                        chunked(&st_sk, k)
                    );
                    both!(
                        ctx,
                        tag(format!("skip({n}).chunks({k}).step_by({s})")),
                        os(a, buf).skip(n).chunks(k).step_by(s),
                        chunked(&v[n.min(v.len())..], k)
                            .into_iter()
                            .step_by(s)
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let mut ctx = Ctx {
        world: &world,
        fails: 0,
        checks: 0,
    };
    for &len in LENS {
        for dist in [Distribution::Block, Distribution::Cyclic] {
            let a = AtomicArray::<usize>::new(&world, len, dist).block();
            a.dist_iter()
                .enumerate()
                .for_each(|(i, e)| e.store(i))
                .block();
            world.barrier();
            let v: Vec<usize> = (0..len).collect();
            run(&mut ctx, &a, &v, &format!("len {len} {dist:?}"));
            if len > 3 {
                let sub = a.sub_array(2..len - 1);
                run(
                    &mut ctx,
                    &sub,
                    &v[2..len - 1],
                    &format!("len {len} {dist:?} sub 2..{}", len - 1),
                );
            }
            world.barrier();
        }
    }
    world.barrier();
    if ctx.fails == 0 {
        println!(
            "[PE {my_pe}] ONE_SIDED_ADAPTERS PASSED ({} checks)",
            ctx.checks
        );
    } else {
        println!(
            "[PE {my_pe}] ONE_SIDED_ADAPTERS FAILED ({} of {} checks)",
            ctx.fails, ctx.checks
        );
    }
    let fails = ctx.fails;
    drop(world);
    if fails > 0 {
        std::process::exit(1);
    }
}
