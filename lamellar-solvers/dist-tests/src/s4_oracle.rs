//! The S4 oracle driver: runs every case of the oracle's reference files (TSQR / SVD, edge cases, and the
//! application compositions transliterated from the oracle's NumPy baseline) and writes the results JSON that the
//! oracle's checker reads. Every PE runs every case; the TSQR cases (and the ccklp sector TSQRs) are distributed
//! over the PEs; PE 0 writes the file. The local kernels are checked to give the same bits on every PE.
//!
//! ```text
//! solvers-dist s4-oracle <oracle repo root> <results.json> <case|even> [tsqr,edge,physics] [tsqr|tall_svd]
//! ```
//!
//! `case`: the TSQR cases whose `row_blocks` count equals the PE count, with those blocks; `even`: every TSQR case
//! split evenly over the PEs. Environment: `S4_RAYON_THREADS` (rayon pool per PE, default 1), `S4_COMMIT` and
//! `S4_PROVIDER` (recorded in the `implementation` block).

use crate::s4_io::{Json, Npy, read_json};
use lamellar_solvers::c64;
use lamellar_solvers::comm::{Comm, check_agreement};
use lamellar_solvers::dense::{Mat, MatRef, SvdOpts, eigvalsh, gram_smaller, svd};
use lamellar_solvers::entropy::{
    RelEntOpts, SpectrumMethod, block_split, entropy_of_spectrum, relative_entropy, state_spectrum,
};
use lamellar_solvers::scalar::Scalar;
use lamellar_solvers::tsqr::{
    DistTallMat, TallRef, TallSvdOpts, TsqrOpts, tall_svd, tsqr_inplace, tsqr_r,
};
use lamellar_solvers_dist_tests::digest_u64;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

type R<T> = Result<T, String>;

/// The results object, streamed to the file case by case (PE 0; other PEs only count): no case is held after it is
/// written. Written to `<path>.partial` and renamed when complete.
pub struct Sink {
    f: Option<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
    n: usize,
}

impl Sink {
    fn open(path: &Path, me: usize, implementation: &Json) -> R<Self> {
        use std::io::Write;
        let f = if me == 0 {
            let tmp = path.with_extension("partial");
            let mut f = std::io::BufWriter::new(
                std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?,
            );
            let mut s = String::from("{\"implementation\":");
            implementation.write(&mut s);
            s.push_str(",\"results\":{");
            f.write_all(s.as_bytes()).map_err(e2s)?;
            Some(f)
        } else {
            None
        };
        Ok(Self {
            f,
            path: path.to_path_buf(),
            n: 0,
        })
    }

    fn push(&mut self, id: &str, v: &Json) -> R<()> {
        use std::io::Write;
        if let Some(f) = self.f.as_mut() {
            let mut s = String::new();
            if self.n > 0 {
                s.push(',');
            }
            Json::Str(id.to_string()).write(&mut s);
            s.push(':');
            v.write(&mut s);
            f.write_all(s.as_bytes()).map_err(e2s)?;
        }
        self.n += 1;
        Ok(())
    }

    fn finish(self) -> R<usize> {
        use std::io::Write;
        if let Some(mut f) = self.f {
            f.write_all(b"}}\n").map_err(e2s)?;
            f.flush().map_err(e2s)?;
            drop(f);
            std::fs::rename(self.path.with_extension("partial"), &self.path)
                .map_err(|e| format!("{}: {e}", self.path.display()))?;
        }
        Ok(self.n)
    }
}

/// Compensated summation (Neumaier) of several running sums.
struct Neumaier {
    s: Vec<f64>,
    c: Vec<f64>,
}

impl Neumaier {
    fn new(k: usize) -> Self {
        Self {
            s: vec![0.0; k],
            c: vec![0.0; k],
        }
    }

    fn add(&mut self, k: usize, x: f64) {
        let s = self.s[k];
        let t = s + x;
        self.c[k] += if s.abs() >= x.abs() {
            (s - t) + x
        } else {
            (x - t) + s
        };
        self.s[k] = t;
    }

    fn finish(self) -> Vec<f64> {
        self.s.iter().zip(&self.c).map(|(s, c)| s + c).collect()
    }
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub struct Driver {
    root: PathBuf,
    pub me: usize,
    pub np: usize,
    opts: TsqrOpts,
    /// bit patterns of every reported local-kernel number, checked equal on every PE at the end
    bits: Vec<u64>,
    pub timings: Vec<(String, f64)>,
    /// `tall_svd`: sigma, V and U of the TSQR cases from `tall_svd` (U applied by the library), Q from
    /// `tsqr_inplace`; otherwise (`tsqr`) all from `tsqr_inplace` and the small SVD of R.
    pub tall_svd: bool,
}

fn mat_json<S: Scalar>(m: &Mat<S>) -> Json {
    let rows = |f: &dyn Fn(S) -> f64| {
        Json::Arr(
            (0..m.rows())
                .map(|i| Json::list(&m.row(i).iter().map(|&x| f(x)).collect::<Vec<_>>()))
                .collect(),
        )
    };
    if S::IS_REAL {
        rows(&|x: S| x.re())
    } else {
        Json::obj_of(vec![
            ("re", rows(&|x: S| x.re())),
            ("im", rows(&|x: S| x.im())),
        ])
    }
}

/// Offsets of an even split of `m` rows over `np` PEs.
fn even(m: usize, np: usize) -> Vec<usize> {
    (0..=np).map(|p| p * m / np).collect()
}

impl Driver {
    pub fn new(root: &Path, me: usize, np: usize) -> Self {
        Self {
            root: root.to_path_buf(),
            me,
            np,
            opts: TsqrOpts::new().with_par(true),
            bits: Vec::new(),
            timings: Vec::new(),
            tall_svd: false,
        }
    }

    fn npy(&self, desc: &Json) -> R<Npy> {
        Npy::open(&self.root.join(desc.at("file")?.str()?))
    }

    fn note(&mut self, xs: &[f64]) {
        self.bits.extend(xs.iter().map(|x| x.to_bits()));
    }

    /// All local results must agree bitwise across the PEs.
    pub fn agree_bits<C: Comm>(&mut self, comm: &mut C) -> R<u64> {
        let d = digest_u64(&self.bits);
        check_agreement(comm, &[d])
            .map_err(|e| format!("local kernels differ between PEs: {e}"))?;
        Ok(d)
    }

    // ------------------------------------------------------------------------------------------ TSQR group

    pub fn tsqr_group<C: Comm>(&mut self, comm: &mut C, layout: &str, out: &mut Sink) -> R<()> {
        let refj = read_json(&self.root.join("runs/hpc/oracles/s4/reference/tsqr.json"))?;
        for (cid, case) in refj.at("cases")?.obj()? {
            let rb: Vec<usize> = case
                .at("row_blocks")?
                .nums()?
                .iter()
                .map(|&x| x as usize)
                .collect();
            let off = match layout {
                "case" if rb.len() - 1 == self.np => rb,
                "case" => continue,
                _ => even(*rb.last().ok_or("row_blocks")?, self.np),
            };
            let npy = self.npy(case.at("input")?)?;
            let t0 = Instant::now();
            let res = if npy.dtype == "<c16" {
                self.tsqr_case(comm, &npy, |np: &Npy, r| np.c64_rows(r), &off)?
            } else {
                self.tsqr_case(comm, &npy, |np: &Npy, r| np.f64_rows(r), &off)?
            };
            self.timings.push((cid.clone(), t0.elapsed().as_secs_f64()));
            out.push(cid, &res)?;
        }
        Ok(())
    }

    /// One TSQR case. Memory: one `local_rows x n` block (A, overwritten by Q through `tsqr_inplace`); the measures
    /// re-read A from the file in row blocks and form each row of `U = Q U_R` on the fly, so neither a copy of A nor
    /// U is held.
    fn tsqr_case<S: Scalar, C: Comm>(
        &mut self,
        comm: &mut C,
        npy: &Npy,
        read: impl Fn(&Npy, std::ops::Range<usize>) -> R<Vec<S>>,
        off: &[usize],
    ) -> R<Json> {
        let (m, n) = (npy.rows(), npy.cols());
        let (lo, hi) = (off[self.me], off[self.me + 1]);
        let mut dm = DistTallMat::from_local(m as u64, lo as u64..hi as u64, n, read(npy, lo..hi)?)
            .map_err(e2s)?;
        let r = tsqr_inplace(comm, &mut dm, &self.opts).map_err(e2s)?.result;
        let q = dm.local();
        // tall_svd path: sigma, V and U (rows of the library's U block) from tall_svd on a second read of A; its R
        // must equal tsqr_inplace's bit for bit
        let ts = if self.tall_svd {
            let a2 = DistTallMat::from_local(m as u64, lo as u64..hi as u64, n, read(npy, lo..hi)?)
                .map_err(e2s)?;
            let o = TallSvdOpts::new()
                .with_tsqr(self.opts.clone())
                .with_compute_u(true)
                .with_keep_r(true);
            let t = tall_svd(comm, a2, &o).map_err(e2s)?.result;
            let tr = t.r.as_ref().ok_or("tall_svd: no R")?;
            if !lamellar_solvers::scalar::slices_bits_eq(tr.as_slice(), r.as_slice()) {
                return Err("tall_svd R differs from tsqr_inplace R".into());
            }
            Some(t)
        } else {
            None
        };
        let sv = svd(r.as_ref(), &SvdOpts::new()).map_err(e2s)?;
        let (ur, v) = (sv.u.ok_or("no U")?, sv.v.ok_or("no V")?);
        let (sigma, v) = match &ts {
            Some(t) => (t.sigma.clone(), t.v.clone().ok_or("tall_svd: no V")?),
            None => (sv.sigma.clone(), v),
        };
        let ublk = ts.as_ref().and_then(|t| t.u.as_ref()).map(|u| u.local());
        // distributed measures: |A|^2, |A - QR|^2, |A - U S V^H|^2, Q^H Q, U^H U (one all-reduce). The local sums
        // run over up to 1e5 rows: they are compensated (Neumaier), so that the measure is not dominated by its own
        // summation error (a plain sum of 1e5 terms has an error of order sqrt(m) u, comparable to what is measured).
        let w = S::WORDS;
        let mut acc = Neumaier::new(3 + 2 * n * n * w);
        let mut tmp = [0.0f64; 2];
        let mut ui = vec![S::zero(); n];
        const BLOCK: usize = 4096;
        let mut b0 = lo;
        while b0 < hi {
            let b1 = (b0 + BLOCK).min(hi);
            let ablk = read(npy, b0..b1)?;
            for (bi, ai) in ablk.chunks(n).enumerate() {
                let i = b0 - lo + bi;
                let qi = q.row(i);
                match &ublk {
                    Some(ub) => ui.copy_from_slice(ub.row(i)),
                    None => {
                        for (c, uc) in ui.iter_mut().enumerate() {
                            let mut x = S::zero();
                            for (l, &ql) in qi.iter().enumerate() {
                                x += ql * ur.get(l, c);
                            }
                            *uc = x;
                        }
                    }
                }
                for (j, &aij) in ai.iter().enumerate() {
                    acc.add(0, aij.abs2());
                    let mut s = S::zero();
                    let mut t = S::zero();
                    for l in 0..n {
                        s += qi[l] * r.get(l, j);
                        t += ui[l].mul_real(sigma[l]) * v.get(j, l).conj();
                    }
                    acc.add(1, (aij - s).abs2());
                    acc.add(2, (aij - t).abs2());
                }
                for x in 0..n {
                    for y in 0..n {
                        let o = 3 + (x * n + y) * w;
                        (qi[x].conj() * qi[y]).to_words(&mut tmp);
                        for (k, &z) in tmp.iter().take(w).enumerate() {
                            acc.add(o + k, z);
                        }
                        let o2 = 3 + n * n * w + (x * n + y) * w;
                        (ui[x].conj() * ui[y]).to_words(&mut tmp);
                        for (k, &z) in tmp.iter().take(w).enumerate() {
                            acc.add(o2 + k, z);
                        }
                    }
                }
            }
            b0 = b1;
        }
        let mut buf = acc.finish();
        comm.allreduce_sum(&mut buf).map_err(e2s)?;
        let defect = |base: usize| {
            let mut s = 0.0f64;
            for x in 0..n {
                for y in 0..n {
                    let o = base + (x * n + y) * w;
                    let mut z = S::from_words(&buf[o..o + w]);
                    if x == y {
                        z -= S::one();
                    }
                    s += z.abs2();
                }
            }
            s.sqrt()
        };
        let na = buf[0].sqrt();
        // R must be bitwise identical on every PE
        let rb: Vec<u64> = r
            .as_slice()
            .iter()
            .flat_map(|x| [x.re().to_bits(), x.im().to_bits()])
            .collect();
        check_agreement(comm, &[digest_u64(&rb)])
            .map_err(|e| format!("R differs between PEs: {e}"))?;
        let rank = {
            let s1 = sigma.first().copied().unwrap_or(0.0);
            sigma.iter().filter(|&&s| s > 1e-11 * s1).count()
        };
        Ok(Json::obj_of(vec![
            ("sigma", Json::list(&sigma)),
            ("R", mat_json(&r)),
            ("V", mat_json(&v)),
            ("qr_backward", Json::f(buf[1].sqrt() / na)),
            ("qr_orth", Json::f(defect(3))),
            ("svd_backward", Json::f(buf[2].sqrt() / na)),
            ("svd_orth", Json::f(defect(3 + n * n * w))),
            ("rank", Json::i(rank as i64)),
        ]))
    }

    // ------------------------------------------------------------------------------------------ edge group

    fn load_sq_c(&self, desc: &Json) -> R<Mat<c64>> {
        let a = self.npy(desc)?;
        let (r, c) = (a.rows(), a.cols());
        let data = if a.dtype == "<c16" {
            a.c64_rows(0..r)?
        } else {
            a.f64_rows(0..r)?
                .into_iter()
                .map(|x| c64::new(x, 0.0))
                .collect()
        };
        Mat::from_row_major(r, c, data).map_err(e2s)
    }

    fn load_real(&self, desc: &Json) -> R<Mat<f64>> {
        let a = self.npy(desc)?;
        Mat::from_row_major(a.rows(), a.cols(), a.f64_rows(0..a.rows())?).map_err(e2s)
    }

    /// Hermitian input in its own type (real inputs stay real).
    fn eig_of(&self, desc: &Json) -> R<Vec<f64>> {
        let a = self.npy(desc)?;
        if a.dtype == "<c16" {
            eigvalsh(self.load_sq_c(desc)?.as_ref()).map_err(e2s)
        } else {
            eigvalsh(self.load_real(desc)?.as_ref()).map_err(e2s)
        }
    }

    pub fn edge_group(&mut self, out: &mut Sink) -> R<()> {
        let refj = read_json(&self.root.join("runs/hpc/oracles/s4/reference/edge.json"))?;
        for (cid, case) in refj.at("cases")?.obj()? {
            let kind = case.at("kind")?.str()?;
            let res = match kind {
                "eigvalsh_entropy" => {
                    let ev = self.eig_of(case.at("input")?)?;
                    let s = entropy_of_spectrum(&ev);
                    self.note(&ev);
                    self.note(&[s]);
                    Json::obj_of(vec![("eigvalsh", Json::list(&ev)), ("S", Json::f(s))])
                }
                "relative_entropy" => {
                    let inp = case.at("inputs")?;
                    let (rd, sd) = (inp.at("rho")?, inp.at("sigma")?);
                    let real = self.npy(rd)?.dtype == "<f8" && self.npy(sd)?.dtype == "<f8";
                    let re = if real {
                        let (r, s) = (self.load_real(rd)?, self.load_real(sd)?);
                        relative_entropy(r.as_ref(), s.as_ref(), &RelEntOpts::new())
                    } else {
                        let (r, s) = (self.load_sq_c(rd)?, self.load_sq_c(sd)?);
                        relative_entropy(r.as_ref(), s.as_ref(), &RelEntOpts::new())
                    }
                    .map_err(e2s)?;
                    self.note(&[re.value, re.bregman, re.kernel_weight]);
                    let mut v = vec![("D", Json::f(re.value))];
                    if case.at("fields")?.get("D_bregman").is_some() {
                        v.push(("D_bregman", Json::f(re.bregman)));
                    }
                    Json::obj_of(v)
                }
                "block_split" => {
                    let inp = case.at("inputs")?;
                    let bs: Vec<Mat<c64>> = inp
                        .at("blocks")?
                        .arr()?
                        .iter()
                        .map(|d| self.load_sq_c(d))
                        .collect::<R<_>>()?;
                    let d: Vec<u64> = inp.at("d")?.nums()?.iter().map(|&x| x as u64).collect();
                    let refs: Vec<MatRef<'_, c64>> = bs.iter().map(|b| b.as_ref()).collect();
                    let r = block_split(&refs, &d).map_err(e2s)?;
                    self.note(&r.p);
                    self.note(&r.s_blocks);
                    self.note(&[r.h_p, r.a_mean, r.s_within, r.s_total]);
                    Json::obj_of(vec![
                        ("p", Json::list(&r.p)),
                        ("S_blocks", Json::list(&r.s_blocks)),
                        ("H_p", Json::f(r.h_p)),
                        ("A_mean", Json::f(r.a_mean)),
                        ("S_within", Json::f(r.s_within)),
                        ("S_total", Json::f(r.s_total)),
                    ])
                }
                k => return Err(format!("unknown edge kind {k}")),
            };
            out.push(cid, &res)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------------------------------ physics group

    pub fn physics_group<C: Comm>(&mut self, comm: &mut C, out: &mut Sink) -> R<()> {
        let refj = read_json(&self.root.join("runs/hpc/oracles/s4/reference/physics.json"))?;
        for (cid, case) in refj.at("cases")?.obj()? {
            let t0 = Instant::now();
            let res = match case.at("kind")?.str()? {
                "ringquench_split" => self.ringquench(case)?,
                "entropy_of_matrix" => {
                    let m = self.load_sq_c(case.at("inputs")?.at("M")?)?;
                    let ev = state_spectrum(m.as_ref(), SpectrumMethod::Gram).map_err(e2s)?;
                    let tot: f64 = ev.iter().sum();
                    let lam: Vec<f64> = ev.iter().map(|x| x / tot).collect();
                    let s = entropy_of_spectrum(&lam);
                    self.note(&lam);
                    self.note(&[s]);
                    let mut v = vec![("S", Json::f(s))];
                    if case.at("fields")?.get("spectrum").is_some() {
                        v.push(("spectrum", Json::list(&lam)));
                    }
                    Json::obj_of(v)
                }
                "block_flat_spectrum" => {
                    let sec = case.at("inputs")?.at("sectors")?.arr()?;
                    let col = |k: usize| -> R<Vec<f64>> {
                        sec.iter().map(|s| s.arr()?[k].num()).collect()
                    };
                    let (p, d, m) = (col(1)?, col(2)?, col(3)?);
                    let hp = entropy_of_spectrum(&p);
                    let a: f64 = p.iter().zip(&d).map(|(p, d)| p * d.ln()).sum();
                    let lm: f64 = p.iter().zip(&m).map(|(p, m)| p * m.ln()).sum();
                    let rank: f64 = m.iter().zip(&d).map(|(m, d)| m * d).sum();
                    self.note(&[hp, a, lm]);
                    Json::obj_of(vec![
                        ("S", Json::f(hp + a + lm)),
                        ("H_p", Json::f(hp)),
                        ("A_mean", Json::f(a)),
                        ("logm_mean", Json::f(lm)),
                        ("rank", Json::f(rank)),
                    ])
                }
                "ccklp_sector_split" => self.ccklp(comm, case)?,
                k => return Err(format!("unknown physics kind {k}")),
            };
            self.timings.push((cid.clone(), t0.elapsed().as_secs_f64()));
            out.push(cid, &res)?;
        }
        Ok(())
    }

    /// The sector split of `ringquench.py` (`interval_split`), as in the oracle's NumPy baseline.
    fn ringquench(&mut self, case: &Json) -> R<Json> {
        let inp = case.at("inputs")?;
        let pn = self.npy(inp.at("psi")?)?;
        let psi = pn.c64_rows(0..pn.rows())?;
        let ln = self.npy(inp.at("labels")?)?;
        let lab = ln.i64_all()?;
        let w = ln.cols();
        let n = case.at("params")?.at("n")?.num()? as i64;
        let mut groups: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        for i in 0..psi.len() {
            let l = &lab[i * w..i * w + 3];
            groups
                .entry(l[0] * (n + 1) * (n + 1) + l[1] * (n + 1) + l[2])
                .or_default()
                .push(i);
        }
        let mut spectra: Vec<((i64, i64, i64), Vec<f64>)> = Vec::new();
        let mut p_abj: Vec<((i64, i64, i64), f64)> = Vec::new();
        for idx in groups.values() {
            let l = &lab[idx[0] * w..idx[0] * w + 3];
            let key = (l[0], l[1], l[2]);
            let nr = idx.iter().map(|&i| lab[i * w + 3]).max().unwrap_or(0) as usize + 1;
            let nc = idx.iter().map(|&i| lab[i * w + 4]).max().unwrap_or(0) as usize + 1;
            let mut m = Mat::<c64>::zeros(nr, nc);
            let mut p = 0.0f64;
            for &i in idx {
                let (r, c) = (lab[i * w + 3] as usize, lab[i * w + 4] as usize);
                m.as_mut_slice()[r * nc + c] = psi[i];
                p += psi[i].norm_sqr();
            }
            let g = gram_smaller(m.as_ref());
            let mut ev = eigvalsh(g.as_ref()).map_err(e2s)?;
            ev.reverse();
            for x in ev.iter_mut() {
                *x = x.max(0.0);
            }
            spectra.push((key, ev));
            p_abj.push((key, p));
        }
        let mut p_ab: Vec<((i64, i64), f64)> = Vec::new();
        for &((a, b, _), p) in &p_abj {
            match p_ab.iter_mut().find(|(k, _)| *k == (a, b)) {
                Some((_, v)) => *v += p,
                None => p_ab.push(((a, b), p)),
            }
        }
        let tot: f64 = p_ab.iter().map(|x| x.1).sum();
        let all: Vec<f64> = spectra
            .iter()
            .flat_map(|(_, v)| v.iter().map(|x| x / tot))
            .collect();
        let s = entropy_of_spectrum(&all);
        let h = entropy_of_spectrum(&p_ab.iter().map(|x| x.1 / tot).collect::<Vec<_>>());
        let (mut sb, mut hj) = (0.0f64, 0.0f64);
        for &((a, b), p) in &p_ab {
            if p > 0.0 {
                let ev: Vec<f64> = spectra
                    .iter()
                    .filter(|(k, _)| (k.0, k.1) == (a, b))
                    .flat_map(|(_, v)| v.iter().map(|x| x / p))
                    .collect();
                sb += p * entropy_of_spectrum(&ev);
                let pj: Vec<f64> = p_abj
                    .iter()
                    .filter(|(k, _)| (k.0, k.1) == (a, b))
                    .map(|(_, v)| v / p)
                    .collect();
                hj += p * entropy_of_spectrum(&pj);
            }
        }
        self.note(&[s, h, sb, hj]);
        self.note(&all);
        Ok(Json::obj_of(vec![
            ("S", Json::f(s)),
            ("H_ab", Json::f(h)),
            ("S_bulk", Json::f(sb)),
            ("H_j", Json::f(hj)),
            ("S_q", Json::f(sb - hj)),
            (
                "p_ab",
                Json::Obj(
                    p_ab.iter()
                        .map(|((a, b), v)| (format!("{a},{b}"), Json::f(v / tot)))
                        .collect(),
                ),
            ),
            (
                "block_spectra",
                Json::Obj(
                    spectra
                        .iter()
                        .map(|((a, b, j), v)| (format!("{a},{b},{j}"), Json::list(v)))
                        .collect(),
                ),
            ),
        ]))
    }

    /// The flux-sector split of `ring_ccklp.py` up to its TSQR, as in the oracle's NumPy baseline; each sector's TSQR
    /// is distributed evenly over the PEs (sectors with fewer rows than PEs leave PEs empty).
    fn ccklp<C: Comm>(&mut self, comm: &mut C, case: &Json) -> R<Json> {
        let pr = case.at("params")?;
        let kk = pr.at("K")?.num()? as usize;
        let sectors = pr.at("sectors")?;
        let ln2 = 2f64.ln();
        let (mut ssig, mut aarea, mut sb, mut p0, mut mc2, mut sa) =
            (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0);
        let (mut sig_mu, mut ev_mu, mut rank_mu) = (Vec::new(), Vec::new(), Vec::new());
        for (name, desc) in case.at("inputs")?.obj()? {
            let x = self.load_real(desc)?;
            let sec = sectors.at(name)?;
            let d = sec.at("d")?.num()?;
            let c2 = sec.at("C2")?.num()?;
            let (ny, nc) = (x.rows(), x.cols());
            let r = nc / kk;
            let off = even(ny, self.np);
            let (lo, hi) = (off[self.me], off[self.me + 1]);
            let s: Vec<f64> = if nc == 0 {
                Vec::new()
            } else {
                // R only, from the borrowed rows (no copy of the block)
                let ar = TallRef::new(
                    ny as u64,
                    lo as u64..hi as u64,
                    nc,
                    &x.as_slice()[lo * nc..hi * nc],
                )
                .map_err(e2s)?;
                let r = tsqr_r(comm, ar, &self.opts).map_err(e2s)?.result;
                let opts = SvdOpts::new().with_compute_u(false).with_compute_v(false);
                svd(r.as_ref(), &opts).map_err(e2s)?.sigma
            };
            // Gs = sum_a X_a^T X_a / (d K), X_a = columns a r .. (a + 1) r
            let mut gs = Mat::<f64>::zeros(r, r);
            for i in 0..ny {
                let row = x.row(i);
                for a in 0..kk {
                    for p in 0..r {
                        for q in 0..r {
                            gs.as_mut_slice()[p * r + q] += row[a * r + p] * row[a * r + q];
                        }
                    }
                }
            }
            for v in gs.as_mut_slice() {
                *v /= d * kk as f64;
            }
            let mut ev = eigvalsh(gs.as_ref()).map_err(e2s)?;
            ev.reverse();
            for v in ev.iter_mut() {
                *v = v.max(0.0);
            }
            let s0 = s.first().copied().unwrap_or(0.0);
            let keep: Vec<f64> = if s0 > 0.0 {
                s.iter().copied().filter(|&v| v > 1e-11 * s0).collect()
            } else {
                Vec::new()
            };
            let evsum: f64 = ev.iter().sum();
            ssig += d * entropy_of_spectrum(&ev);
            aarea += d * evsum * d.ln();
            sb += entropy_of_spectrum(&ev.iter().map(|v| d * v).collect::<Vec<_>>());
            if c2 == 0.0 {
                p0 += d * evsum;
            }
            mc2 += c2 * d * evsum;
            let xmax = x.as_slice().iter().fold(0.0f64, |m, v| m.max(v.abs()));
            if xmax >= 1e-13 {
                sa += entropy_of_spectrum(
                    &keep.iter().map(|v| v * v / kk as f64).collect::<Vec<_>>(),
                );
            }
            self.note(&s);
            self.note(&ev);
            sig_mu.push((name.clone(), Json::list(&s)));
            ev_mu.push((name.clone(), Json::list(&ev)));
            rank_mu.push((name.clone(), Json::i(keep.len() as i64)));
        }
        self.note(&[p0, mc2, ssig, aarea, sb, sa]);
        Ok(Json::obj_of(vec![
            ("p_mu0", Json::f(p0)),
            ("C2_mean", Json::f(mc2)),
            ("S_Abar", Json::f(ssig)),
            ("A_mean", Json::f(aarea)),
            ("S_bulk", Json::f(sb)),
            ("Ic_channel_log2", Json::f((sa - sb) / ln2)),
            ("sigma_mu", Json::Obj(sig_mu)),
            ("ev_mu", Json::Obj(ev_mu)),
            ("rank_mu", Json::Obj(rank_mu)),
        ]))
    }
}

/// Run the requested groups and write the results (PE 0).
pub fn run<C: Comm>(comm: &mut C, args: &[String]) -> R<()> {
    let root = PathBuf::from(args.first().ok_or("needs the oracle repository root")?);
    let outp = PathBuf::from(args.get(1).ok_or("needs the results path")?);
    let layout = args
        .get(2)
        .map(String::as_str)
        .unwrap_or("even")
        .to_string();
    let groups = args
        .get(3)
        .cloned()
        .unwrap_or_else(|| "tsqr,edge,physics".into());
    let threads: usize = std::env::var("S4_RAYON_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    // the global pool (the communicator is not Send, so `install` on a local pool is not an option)
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .map_err(e2s)?;
    let (me, np) = (comm.rank(), comm.size());
    let mut dr = Driver::new(&root, me, np);
    let method = args.get(4).map(String::as_str).unwrap_or("tsqr");
    if !["tsqr", "tall_svd"].contains(&method) {
        return Err(format!("method {method}: tsqr or tall_svd"));
    }
    dr.tall_svd = method == "tall_svd";
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "unknown".into());
    let imp = Json::obj_of(vec![
        (
            "name",
            Json::Str("lamellar-solvers s4 (tsqr, dense, entropy)".into()),
        ),
        ("precision", Json::Str("f64".into())),
        ("lamellar_commit", Json::Str(env("S4_COMMIT"))),
        ("provider", Json::Str(env("S4_PROVIDER"))),
        ("device", Json::Str("cpu".into())),
        ("pes", Json::i(np as i64)),
        ("threads", Json::i(threads as i64)),
        ("tsqr_method", Json::Str(method.to_string())),
        ("lamellar_threads", Json::Str(env("LAMELLAR_THREADS"))),
        ("layout", Json::Str(layout.clone())),
        ("chunk_rows", Json::Str("auto".into())),
    ]);
    let mut out = Sink::open(&outp, me, &imp)?;
    let t0 = Instant::now();
    for g in groups.split(',') {
        match g {
            "tsqr" => dr.tsqr_group(comm, &layout, &mut out)?,
            "edge" => dr.edge_group(&mut out)?,
            "physics" => dr.physics_group(comm, &mut out)?,
            g => return Err(format!("unknown group {g}")),
        }
    }
    let wall = t0.elapsed().as_secs_f64();
    let d = dr.agree_bits(comm)?;
    let ncases = out.finish()?;
    if me == 0 {
        let mut t = String::new();
        Json::obj_of(vec![
            ("wall_s", Json::f(wall)),
            (
                "cases",
                Json::Obj(
                    dr.timings
                        .iter()
                        .map(|(k, v)| (k.clone(), Json::f(*v)))
                        .collect(),
                ),
            ),
        ])
        .write(&mut t);
        let tp = outp.with_extension("timings.json");
        std::fs::write(&tp, t).map_err(|e| e.to_string())?;
        println!(
            "  s4-oracle: {ncases} cases, layout {layout}, {np} PEs, {wall:.2}s, local digest {d:016x}"
        );
    }
    Ok(())
}
