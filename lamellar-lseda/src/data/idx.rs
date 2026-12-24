//! IDX files (the MNIST distribution format): a big-endian header `0x0000 <type> <ndim>`, `ndim` big-endian u32
//! dimensions, then the elements in C order. Only unsigned bytes (type `0x08`) are read, which is what MNIST and
//! Fashion-MNIST use.

use crate::error::{LsedaError, io_err};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// An IDX array of unsigned bytes on disk.
#[derive(Clone, Debug)]
pub struct IdxArray {
    /// the file
    pub path: PathBuf,
    /// dimensions (first = rows)
    pub shape: Vec<usize>,
    data_offset: u64,
}

impl IdxArray {
    /// Open an IDX file of unsigned bytes.
    pub fn open(path: &Path) -> Result<Self, LsedaError> {
        let mut f = BufReader::new(File::open(path).map_err(|e| io_err(path, e))?);
        let mut m = [0u8; 4];
        f.read_exact(&mut m).map_err(|e| io_err(path, e))?;
        if m[0] != 0 || m[1] != 0 || m[2] != 0x08 || m[3] == 0 {
            return Err(LsedaError::Format(format!(
                "{}: not an unsigned-byte IDX file",
                path.display()
            )));
        }
        let mut shape = Vec::with_capacity(m[3] as usize);
        for _ in 0..m[3] {
            let mut b = [0u8; 4];
            f.read_exact(&mut b).map_err(|e| io_err(path, e))?;
            shape.push(u32::from_be_bytes(b) as usize);
        }
        Ok(Self {
            path: path.to_path_buf(),
            data_offset: 4 + 4 * shape.len() as u64,
            shape,
        })
    }

    /// Rows.
    pub fn rows(&self) -> usize {
        self.shape.first().copied().unwrap_or(0)
    }

    /// Elements per row.
    pub fn row_len(&self) -> usize {
        self.shape.iter().skip(1).product()
    }

    /// Rows `ids` as f32 (row-major, in the order of `ids`).
    pub fn read_rows_f32(&self, ids: &[u64]) -> Result<Vec<f32>, LsedaError> {
        let rl = self.row_len();
        let mut f = BufReader::with_capacity(
            1 << 20,
            File::open(&self.path).map_err(|e| io_err(&self.path, e))?,
        );
        let mut out = vec![0f32; ids.len() * rl];
        let mut row = vec![0u8; rl];
        let mut order: Vec<usize> = (0..ids.len()).collect();
        order.sort_unstable_by_key(|&k| ids[k]);
        for k in order {
            if ids[k] >= self.rows() as u64 {
                return Err(LsedaError::InvalidArgument(format!(
                    "row {} of {}",
                    ids[k],
                    self.rows()
                )));
            }
            f.seek(SeekFrom::Start(self.data_offset + ids[k] * rl as u64))
                .map_err(|e| io_err(&self.path, e))?;
            f.read_exact(&mut row).map_err(|e| io_err(&self.path, e))?;
            for (o, &b) in out[k * rl..(k + 1) * rl].iter_mut().zip(&row) {
                *o = b as f32;
            }
        }
        Ok(out)
    }
}
