//! `.npy` arrays (format versions 1-3, little-endian, C order) and stored (uncompressed) `.npz` members: header
//! parsing, row reads at an offset (so each PE reads only its rows), and writers.
//!
//! An `.npz` file is a zip archive of `.npy` members; `numpy.savez` stores them uncompressed (method 0) and with
//! zip64 sizes. The member is found through the central directory (zip64 end record when present), and its data
//! is read in place; compressed members (`savez_compressed`) are refused.

use crate::error::{LsedaError, io_err};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Element types of the arrays this crate reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dtype {
    /// `|u1`
    U8,
    /// `<i4`
    I32,
    /// `<u4`
    U32,
    /// `<i8`
    I64,
    /// `<f4`
    F32,
    /// `<f8`
    F64,
}

impl Dtype {
    /// Bytes per element.
    pub fn size(self) -> usize {
        match self {
            Dtype::U8 => 1,
            Dtype::I32 | Dtype::U32 | Dtype::F32 => 4,
            Dtype::I64 | Dtype::F64 => 8,
        }
    }

    fn parse(descr: &str) -> Option<Self> {
        Some(match descr {
            "|u1" | "<u1" | "u1" | "|b1" => Dtype::U8,
            "<i4" => Dtype::I32,
            "<u4" => Dtype::U32,
            "<i8" => Dtype::I64,
            "<f4" => Dtype::F32,
            "<f8" => Dtype::F64,
            _ => return None,
        })
    }

    fn descr(self) -> &'static str {
        match self {
            Dtype::U8 => "|u1",
            Dtype::I32 => "<i4",
            Dtype::U32 => "<u4",
            Dtype::I64 => "<i8",
            Dtype::F32 => "<f4",
            Dtype::F64 => "<f8",
        }
    }

    /// Element `k` of `raw` as f64 (exact for every type but large i64).
    #[inline]
    fn get_f64(self, raw: &[u8], k: usize) -> f64 {
        let s = k * self.size();
        let b = &raw[s..s + self.size()];
        match self {
            Dtype::U8 => b[0] as f64,
            Dtype::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Dtype::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Dtype::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Dtype::I64 => i64::from_le_bytes(b.try_into().unwrap_or([0; 8])) as f64,
            Dtype::F64 => f64::from_le_bytes(b.try_into().unwrap_or([0; 8])),
        }
    }

    /// Element `k` of `raw` as i64 (integers exactly; floats truncated).
    #[inline]
    fn get_i64(self, raw: &[u8], k: usize) -> i64 {
        let s = k * self.size();
        let b = &raw[s..s + self.size()];
        match self {
            Dtype::U8 => b[0] as i64,
            Dtype::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
            Dtype::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
            Dtype::I64 => i64::from_le_bytes(b.try_into().unwrap_or([0; 8])),
            Dtype::F32 | Dtype::F64 => self.get_f64(raw, k) as i64,
        }
    }
}

/// An array on disk: its element type, shape and where its data starts.
#[derive(Clone, Debug)]
pub struct NpyArray {
    /// the file (an `.npy`, or the `.npz` holding the member)
    pub path: PathBuf,
    /// element type
    pub dtype: Dtype,
    /// shape (C order)
    pub shape: Vec<usize>,
    /// byte offset of element 0 in `path`
    pub data_offset: u64,
}

impl NpyArray {
    /// Open an `.npy` file.
    pub fn open(path: &Path) -> Result<Self, LsedaError> {
        let mut f = BufReader::new(File::open(path).map_err(|e| io_err(path, e))?);
        let (dtype, shape, hlen) = read_header(&mut f, path)?;
        Ok(Self {
            path: path.to_path_buf(),
            dtype,
            shape,
            data_offset: hlen,
        })
    }

    /// Open member `name` (without `.npy`) of a stored `.npz` file.
    pub fn open_npz(path: &Path, name: &str) -> Result<Self, LsedaError> {
        let off = npz_member_offset(path, &format!("{name}.npy"))?;
        let mut f = File::open(path).map_err(|e| io_err(path, e))?;
        f.seek(SeekFrom::Start(off)).map_err(|e| io_err(path, e))?;
        let mut r = BufReader::new(f);
        let (dtype, shape, hlen) = read_header(&mut r, path)?;
        Ok(Self {
            path: path.to_path_buf(),
            dtype,
            shape,
            data_offset: off + hlen,
        })
    }

    /// Rows (first axis length).
    pub fn rows(&self) -> usize {
        self.shape.first().copied().unwrap_or(1)
    }

    /// Elements per row (product of the other axes).
    pub fn row_len(&self) -> usize {
        self.shape.iter().skip(1).product()
    }

    fn row_bytes(&self) -> usize {
        self.row_len() * self.dtype.size()
    }

    /// Raw bytes of rows `ids` (each row once, in the order given; reads are issued in increasing file order).
    fn read_raw(&self, ids: &[u64]) -> Result<Vec<u8>, LsedaError> {
        let rb = self.row_bytes();
        let mut out = vec![0u8; ids.len() * rb];
        let mut f = BufReader::with_capacity(
            1 << 20,
            File::open(&self.path).map_err(|e| io_err(&self.path, e))?,
        );
        let mut order: Vec<usize> = (0..ids.len()).collect();
        order.sort_unstable_by_key(|&k| ids[k]);
        let mut at: Option<u64> = None;
        for k in order {
            let r = ids[k];
            if r >= self.rows() as u64 {
                return Err(LsedaError::InvalidArgument(format!(
                    "row {r} of {} in {}",
                    self.rows(),
                    self.path.display()
                )));
            }
            let pos = self.data_offset + r * rb as u64;
            if at != Some(pos) {
                f.seek(SeekFrom::Start(pos))
                    .map_err(|e| io_err(&self.path, e))?;
            }
            f.read_exact(&mut out[k * rb..(k + 1) * rb])
                .map_err(|e| io_err(&self.path, e))?;
            at = Some(pos + rb as u64);
        }
        Ok(out)
    }

    /// Rows `ids` converted to f32 (`ids.len() * row_len()` values, row-major, in the order of `ids`).
    pub fn read_rows_f32(&self, ids: &[u64]) -> Result<Vec<f32>, LsedaError> {
        let raw = self.read_raw(ids)?;
        if self.dtype == Dtype::F32 {
            return Ok(raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect());
        }
        let m = ids.len() * self.row_len();
        Ok((0..m).map(|k| self.dtype.get_f64(&raw, k) as f32).collect())
    }

    /// Rows `ids` converted to i64.
    pub fn read_rows_i64(&self, ids: &[u64]) -> Result<Vec<i64>, LsedaError> {
        let raw = self.read_raw(ids)?;
        let m = ids.len() * self.row_len();
        Ok((0..m).map(|k| self.dtype.get_i64(&raw, k)).collect())
    }

    /// The whole array as f32.
    pub fn read_all_f32(&self) -> Result<Vec<f32>, LsedaError> {
        let ids: Vec<u64> = (0..self.rows() as u64).collect();
        self.read_rows_f32(&ids)
    }

    /// The whole array as i64.
    pub fn read_all_i64(&self) -> Result<Vec<i64>, LsedaError> {
        let ids: Vec<u64> = (0..self.rows() as u64).collect();
        self.read_rows_i64(&ids)
    }
}

fn fmt_err(path: &Path, what: &str) -> LsedaError {
    LsedaError::Format(format!("{}: {what}", path.display()))
}

/// Parse an `.npy` header at the reader's position: (dtype, shape, header length in bytes).
fn read_header<R: Read>(r: &mut R, path: &Path) -> Result<(Dtype, Vec<usize>, u64), LsedaError> {
    let mut pre = [0u8; 8];
    r.read_exact(&mut pre).map_err(|e| io_err(path, e))?;
    if &pre[..6] != b"\x93NUMPY" {
        return Err(fmt_err(path, "not an .npy array"));
    }
    let (hl, fixed) = if pre[6] == 1 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).map_err(|e| io_err(path, e))?;
        (u16::from_le_bytes(b) as usize, 10u64)
    } else {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).map_err(|e| io_err(path, e))?;
        (u32::from_le_bytes(b) as usize, 12u64)
    };
    let mut h = vec![0u8; hl];
    r.read_exact(&mut h).map_err(|e| io_err(path, e))?;
    let h = String::from_utf8_lossy(&h).to_string();
    let field = |key: &str| -> Option<String> {
        let at = h.find(&format!("'{key}'"))? + key.len() + 2;
        let rest = h[at..].trim_start().strip_prefix(':')?.trim_start();
        Some(rest.to_string())
    };
    let descr = field("descr").ok_or_else(|| fmt_err(path, "no descr"))?;
    let descr = descr.trim_start_matches('\'');
    let descr = &descr[..descr.find('\'').ok_or_else(|| fmt_err(path, "descr"))?];
    let dtype =
        Dtype::parse(descr).ok_or_else(|| fmt_err(path, &format!("unsupported dtype {descr}")))?;
    let fo = field("fortran_order").ok_or_else(|| fmt_err(path, "no fortran_order"))?;
    if fo.starts_with("True") {
        return Err(fmt_err(path, "Fortran order is not supported"));
    }
    let sh = field("shape").ok_or_else(|| fmt_err(path, "no shape"))?;
    let sh = &sh[sh.find('(').ok_or_else(|| fmt_err(path, "shape"))? + 1
        ..sh.find(')').ok_or_else(|| fmt_err(path, "shape"))?];
    let shape = sh
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<usize>().map_err(|_| fmt_err(path, "shape")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((dtype, shape, fixed + hl as u64))
}

fn le16(b: &[u8], at: usize) -> u64 {
    u16::from_le_bytes([b[at], b[at + 1]]) as u64
}
fn le32(b: &[u8], at: usize) -> u64 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as u64
}
fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Offset of the data of stored member `member` in zip file `path`.
fn npz_member_offset(path: &Path, member: &str) -> Result<u64, LsedaError> {
    let mut f = File::open(path).map_err(|e| io_err(path, e))?;
    let len = f.seek(SeekFrom::End(0)).map_err(|e| io_err(path, e))?;
    let tail_len = len.min(65536 + 22);
    f.seek(SeekFrom::Start(len - tail_len))
        .map_err(|e| io_err(path, e))?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail).map_err(|e| io_err(path, e))?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| fmt_err(path, "no zip end record"))?;
    let mut entries = le16(&tail, eocd + 10);
    let mut cd_size = le32(&tail, eocd + 12);
    let mut cd_off = le32(&tail, eocd + 16);
    // zip64 end record, through its locator just before the end record
    if eocd >= 20 && tail[eocd - 20..eocd - 16] == [0x50, 0x4b, 0x06, 0x07] {
        let z64 = le64(&tail, eocd - 20 + 8);
        f.seek(SeekFrom::Start(z64)).map_err(|e| io_err(path, e))?;
        let mut r = [0u8; 56];
        f.read_exact(&mut r).map_err(|e| io_err(path, e))?;
        if r[..4] != [0x50, 0x4b, 0x06, 0x06] {
            return Err(fmt_err(path, "bad zip64 end record"));
        }
        entries = le64(&r, 32);
        cd_size = le64(&r, 40);
        cd_off = le64(&r, 48);
    }
    f.seek(SeekFrom::Start(cd_off))
        .map_err(|e| io_err(path, e))?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd).map_err(|e| io_err(path, e))?;
    let mut p = 0usize;
    for _ in 0..entries {
        if p + 46 > cd.len() || cd[p..p + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(fmt_err(path, "bad central directory"));
        }
        let method = le16(&cd, p + 10);
        let usize32 = le32(&cd, p + 24);
        let csize32 = le32(&cd, p + 20);
        let (nl, xl, cl) = (
            le16(&cd, p + 28) as usize,
            le16(&cd, p + 30) as usize,
            le16(&cd, p + 32) as usize,
        );
        let mut lho = le32(&cd, p + 42);
        let name = String::from_utf8_lossy(&cd[p + 46..p + 46 + nl]).to_string();
        if name == member {
            if method != 0 {
                return Err(fmt_err(
                    path,
                    "compressed npz members are not supported (use numpy.savez)",
                ));
            }
            if lho == 0xFFFF_FFFF {
                // zip64 extra: the 0xFFFFFFFF fields in order (usize, csize, offset)
                let mut x = p + 46 + nl;
                let xe = x + xl;
                while x + 4 <= xe {
                    let (id, sz) = (le16(&cd, x), le16(&cd, x + 2) as usize);
                    if id == 1 {
                        let mut q = x + 4;
                        if usize32 == 0xFFFF_FFFF {
                            q += 8;
                        }
                        if csize32 == 0xFFFF_FFFF {
                            q += 8;
                        }
                        lho = le64(&cd, q);
                    }
                    x += 4 + sz;
                }
            }
            f.seek(SeekFrom::Start(lho)).map_err(|e| io_err(path, e))?;
            let mut lh = [0u8; 30];
            f.read_exact(&mut lh).map_err(|e| io_err(path, e))?;
            if lh[..4] != [0x50, 0x4b, 0x03, 0x04] {
                return Err(fmt_err(path, "bad local header"));
            }
            return Ok(lho + 30 + le16(&lh, 26) + le16(&lh, 28));
        }
        p += 46 + nl + xl + cl;
    }
    Err(fmt_err(path, &format!("no member {member}")))
}

/// Element types that can be written to `.npy`.
pub trait NpyElem: Copy {
    /// numpy type string
    const DTYPE: Dtype;
    /// little-endian bytes
    fn put(self, out: &mut Vec<u8>);
}
macro_rules! npy_elem {
    ($t:ty, $d:expr) => {
        impl NpyElem for $t {
            const DTYPE: Dtype = $d;
            fn put(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
        }
    };
}
npy_elem!(u8, Dtype::U8);
npy_elem!(i32, Dtype::I32);
npy_elem!(u32, Dtype::U32);
npy_elem!(i64, Dtype::I64);
npy_elem!(f32, Dtype::F32);
npy_elem!(f64, Dtype::F64);

/// The bytes of an `.npy` file (format 1.0, C order).
pub fn npy_bytes<T: NpyElem>(shape: &[usize], data: &[T]) -> Result<Vec<u8>, LsedaError> {
    let count: usize = shape.iter().product();
    if count != data.len() {
        return Err(LsedaError::InvalidArgument(format!(
            "npy shape {shape:?} holds {count}, data {}",
            data.len()
        )));
    }
    let sh = match shape.len() {
        1 => format!("({},)", shape[0]),
        _ => format!(
            "({})",
            shape
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let mut h = format!(
        "{{'descr': '{}', 'fortran_order': False, 'shape': {sh}, }}",
        T::DTYPE.descr()
    );
    let total = 10 + h.len() + 1;
    h.push_str(&" ".repeat((64 - total % 64) % 64));
    h.push('\n');
    let mut out = Vec::with_capacity(10 + h.len() + data.len() * T::DTYPE.size());
    out.extend_from_slice(b"\x93NUMPY\x01\x00");
    out.extend_from_slice(&(h.len() as u16).to_le_bytes());
    out.extend_from_slice(h.as_bytes());
    for &v in data {
        v.put(&mut out);
    }
    Ok(out)
}

/// Write an `.npy` file.
pub fn write_npy<T: NpyElem>(path: &Path, shape: &[usize], data: &[T]) -> Result<(), LsedaError> {
    let b = npy_bytes(shape, data)?;
    let mut f = File::create(path).map_err(|e| io_err(path, e))?;
    f.write_all(&b).map_err(|e| io_err(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_npy() {
        let dir = std::env::temp_dir().join(format!("lseda-npy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.npy");
        let v: Vec<f32> = (0..12).map(|i| i as f32 * 0.5).collect();
        write_npy(&p, &[4, 3], &v).unwrap();
        let a = NpyArray::open(&p).unwrap();
        assert_eq!(a.shape, vec![4, 3]);
        assert_eq!(
            a.read_rows_f32(&[2, 0]).unwrap(),
            vec![3.0, 3.5, 4.0, 0.0, 0.5, 1.0]
        );
        let q = dir.join("b.npy");
        write_npy(&q, &[5], &[1i64, -2, 3, 4, 5]).unwrap();
        assert_eq!(
            NpyArray::open(&q).unwrap().read_all_i64().unwrap(),
            vec![1, -2, 3, 4, 5]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
