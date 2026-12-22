//! Readers and writers for the S1 oracle driver: uncompressed `.npz` archives (the oracle's CSR inputs, whole and
//! row-partitioned) and `.npy` output of the eigenvector blocks. No dependencies: a stored-only zip reader and the
//! C-order little-endian `<f8`, `<c16`, `<i8` arrays of `s4_io`.

use lamellar_solvers::c64;
use lamellar_solvers::sparse::CsrMatrix;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

type R<T> = Result<T, String>;

/// One array of an archive: dtype, shape and its raw little-endian bytes.
pub struct Arr {
    pub dtype: String,
    #[allow(dead_code)] // kept for callers that check it
    pub shape: Vec<usize>,
    data: Vec<u8>,
}

fn u16_at(b: &[u8], o: usize) -> R<usize> {
    b.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
        .ok_or_else(|| "zip: truncated".to_string())
}

fn u32_at(b: &[u8], o: usize) -> R<usize> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
        .ok_or_else(|| "zip: truncated".to_string())
}

/// Parse one `.npy` image.
fn parse_npy(b: &[u8]) -> R<Arr> {
    if b.len() < 10 || &b[..6] != b"\x93NUMPY" {
        return Err("not an npy image".into());
    }
    let (hl, start) = if b[6] == 1 {
        (u16_at(b, 8)?, 10)
    } else {
        (u32_at(b, 8)?, 12)
    };
    let h = b.get(start..start + hl).ok_or("npy: truncated header")?;
    let h = String::from_utf8_lossy(h).to_string();
    if h.contains("'fortran_order': True") {
        return Err("npy: fortran order not supported".into());
    }
    let dtype = h
        .split("'descr':")
        .nth(1)
        .and_then(|s| s.split('\'').nth(1))
        .ok_or("npy: no descr")?
        .to_string();
    let sh = h
        .split("'shape':")
        .nth(1)
        .and_then(|s| s.split('(').nth(1))
        .and_then(|s| s.split(')').next())
        .ok_or("npy: no shape")?;
    let shape: Vec<usize> = sh
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<usize>().map_err(|e| e.to_string()))
        .collect::<R<_>>()?;
    // other dtypes (the `format` string of a CSR archive) are kept without their data
    let esize = match dtype.as_str() {
        "<f8" | "<i8" => 8,
        "<c16" => 16,
        _ => 0,
    };
    let len: usize = shape.iter().product::<usize>() * esize;
    let data = b
        .get(start + hl..start + hl + len)
        .ok_or("npy: truncated data")?
        .to_vec();
    Ok(Arr { dtype, shape, data })
}

impl Arr {
    pub fn i64s(&self) -> R<Vec<i64>> {
        if self.dtype != "<i8" {
            return Err(format!("dtype {} is not <i8", self.dtype));
        }
        Ok(self
            .data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| i64::from_le_bytes(*c))
            .collect())
    }

    pub fn f64s(&self) -> R<Vec<f64>> {
        if self.dtype != "<f8" {
            return Err(format!("dtype {} is not <f8", self.dtype));
        }
        Ok(self
            .data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect())
    }

    pub fn c64s(&self) -> R<Vec<c64>> {
        if self.dtype != "<c16" {
            return Err(format!("dtype {} is not <c16", self.dtype));
        }
        Ok(self
            .data
            .as_chunks::<16>()
            .0
            .iter()
            .map(|c| {
                let mut re = [0u8; 8];
                let mut im = [0u8; 8];
                re.copy_from_slice(&c[..8]);
                im.copy_from_slice(&c[8..]);
                c64::new(f64::from_le_bytes(re), f64::from_le_bytes(im))
            })
            .collect())
    }
}

/// Read every array of an uncompressed (stored) `.npz` archive, by name without the `.npy` suffix.
pub fn read_npz(p: &Path) -> R<BTreeMap<String, Arr>> {
    let b = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let err = |m: &str| format!("{}: {m}", p.display());
    // the end of central directory record (no archive comment is expected, but scan for one)
    let lo = b.len().saturating_sub(22 + 65535);
    let eocd = (lo..=b.len().saturating_sub(22))
        .rev()
        .find(|&o| b[o..o + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| err("no zip end record"))?;
    let entries = u16_at(&b, eocd + 10)?;
    let mut off = u32_at(&b, eocd + 16)?;
    if off == 0xFFFF_FFFF {
        return Err(err("zip64 archives are not supported"));
    }
    let mut out = BTreeMap::new();
    for _ in 0..entries {
        if b.get(off..off + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            return Err(err("bad central directory entry"));
        }
        let method = u16_at(&b, off + 10)?;
        let csize = u32_at(&b, off + 20)?;
        let usize_ = u32_at(&b, off + 24)?;
        let nl = u16_at(&b, off + 28)?;
        let el = u16_at(&b, off + 30)?;
        let cl = u16_at(&b, off + 32)?;
        let lh = u32_at(&b, off + 42)?;
        let name =
            String::from_utf8_lossy(b.get(off + 46..off + 46 + nl).ok_or("zip: name")?).to_string();
        if method != 0 {
            return Err(err("compressed npz members are not supported"));
        }
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || lh == 0xFFFF_FFFF {
            return Err(err("zip64 members are not supported"));
        }
        if b.get(lh..lh + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
            return Err(err("bad local header"));
        }
        let lnl = u16_at(&b, lh + 26)?;
        let lel = u16_at(&b, lh + 28)?;
        let start = lh + 30 + lnl + lel;
        let img = b
            .get(start..start + csize)
            .ok_or_else(|| err("truncated member"))?;
        let key = name.strip_suffix(".npy").unwrap_or(&name).to_string();
        out.insert(key, parse_npy(img).map_err(|e| err(&e))?);
        off += 46 + nl + el + cl;
    }
    Ok(out)
}

/// A scalar the CSR readers can produce.
pub trait NpzScalar: Sized + Copy {
    fn take(a: &Arr) -> R<Vec<Self>>;
}

impl NpzScalar for f64 {
    fn take(a: &Arr) -> R<Vec<Self>> {
        a.f64s()
    }
}

impl NpzScalar for c64 {
    fn take(a: &Arr) -> R<Vec<Self>> {
        a.c64s()
    }
}

fn get<'a>(m: &'a BTreeMap<String, Arr>, k: &str) -> R<&'a Arr> {
    m.get(k).ok_or_else(|| format!("npz: no array {k}"))
}

/// Rows `rows` of a whole CSR `.npz` (keys `shape`, `indptr`, `indices`, `data`): the global size and the local rows
/// with global column indices.
pub fn csr_rows<S: NpzScalar>(p: &Path, rows: std::ops::Range<u64>) -> R<(u64, CsrMatrix<S>)> {
    let m = read_npz(p)?;
    let shape = get(&m, "shape")?.i64s()?;
    let indptr = get(&m, "indptr")?.i64s()?;
    let indices = get(&m, "indices")?.i64s()?;
    let vals = S::take(get(&m, "data")?)?;
    let n = *shape.first().ok_or("npz: empty shape")? as u64;
    if shape.len() != 2 || shape[1] as u64 != n || indptr.len() as u64 != n + 1 {
        return Err(format!("{}: not a square CSR", p.display()));
    }
    let (a, b) = (rows.start as usize, rows.end as usize);
    let (s, e) = (indptr[a] as usize, indptr[b] as usize);
    let local = CsrMatrix {
        nrows: b - a,
        ncols: n as usize,
        indptr: indptr[a..=b]
            .iter()
            .map(|&x| (x as usize - s) as u64)
            .collect(),
        indices: indices[s..e]
            .iter()
            .map(|&c| u32::try_from(c).map_err(|e| e.to_string()))
            .collect::<R<_>>()?,
        vals: vals[s..e].to_vec(),
    };
    Ok((n, local))
}

/// One part file of a partitioned layout: its global rows and the local CSR (global columns).
#[allow(dead_code)] // the partitioned inputs (P2)
pub struct Part<S> {
    pub rows: Vec<u64>,
    pub csr: CsrMatrix<S>,
}

/// Read a part file (`indptr`, `indices`, `data`, `rows`, `shape = [nrows_p, n]`).
#[allow(dead_code)] // the partitioned inputs (P2)
pub fn read_part<S: NpzScalar>(p: &Path) -> R<Part<S>> {
    let m = read_npz(p)?;
    let shape = get(&m, "shape")?.i64s()?;
    let indptr = get(&m, "indptr")?.i64s()?;
    let indices = get(&m, "indices")?.i64s()?;
    let rows = get(&m, "rows")?.i64s()?;
    let vals = S::take(get(&m, "data")?)?;
    if shape.len() != 2 || indptr.len() as i64 != shape[0] + 1 || rows.len() as i64 != shape[0] {
        return Err(format!("{}: bad part shape", p.display()));
    }
    Ok(Part {
        rows: rows.iter().map(|&r| r as u64).collect(),
        csr: CsrMatrix {
            nrows: shape[0] as usize,
            ncols: shape[1] as usize,
            indptr: indptr.iter().map(|&x| x as u64).collect(),
            indices: indices
                .iter()
                .map(|&c| u32::try_from(c).map_err(|e| e.to_string()))
                .collect::<R<_>>()?,
            vals,
        },
    })
}

/// Write a C-order `rows x cols` array (`<f8` from `re` alone, `<c16` when `im` is given) as `.npy` version 1.
pub fn write_npy(p: &Path, rows: usize, cols: usize, re: &[f64], im: Option<&[f64]>) -> R<()> {
    let dt = if im.is_some() { "<c16" } else { "<f8" };
    let mut h = format!("{{'descr': '{dt}', 'fortran_order': False, 'shape': ({rows}, {cols}), }}");
    // magic (6) + version (2) + length (2) + header + '\n', padded to a multiple of 64
    while (10 + h.len() + 1) % 64 != 0 {
        h.push(' ');
    }
    h.push('\n');
    let mut buf: Vec<u8> = Vec::with_capacity(10 + h.len() + re.len() * 16);
    buf.extend_from_slice(b"\x93NUMPY\x01\x00");
    buf.extend_from_slice(&(h.len() as u16).to_le_bytes());
    buf.extend_from_slice(h.as_bytes());
    match im {
        None => re
            .iter()
            .for_each(|v| buf.extend_from_slice(&v.to_le_bytes())),
        Some(im) => re.iter().zip(im).for_each(|(a, b)| {
            buf.extend_from_slice(&a.to_le_bytes());
            buf.extend_from_slice(&b.to_le_bytes());
        }),
    }
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let mut f = std::fs::File::create(p).map_err(|e| format!("{}: {e}", p.display()))?;
    f.write_all(&buf).map_err(|e| e.to_string())
}
