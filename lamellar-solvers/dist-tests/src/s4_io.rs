//! Minimal JSON (parse and write) and `.npy` readers for the S4 oracle driver: no dependencies, enough for the
//! oracle's reference files (objects keep their key order) and for C-order little-endian `<f8`, `<c16`, `<i8` arrays.

use lamellar_solvers::c64;
use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// A JSON value. Objects keep the order of their keys.
#[derive(Clone, Debug)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    /// An integer, written without a decimal point (counts: PEs, threads, ranks).
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(v) => v.iter().find(|(kk, _)| kk == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn at(&self, k: &str) -> Result<&Json, String> {
        self.get(k).ok_or_else(|| format!("missing key {k}"))
    }
    pub fn num(&self) -> Result<f64, String> {
        match self {
            Json::Num(x) => Ok(*x),
            Json::Int(i) => Ok(*i as f64),
            j => Err(format!("not a number: {j:?}")),
        }
    }
    pub fn str(&self) -> Result<&str, String> {
        match self {
            Json::Str(s) => Ok(s),
            j => Err(format!("not a string: {j:?}")),
        }
    }
    pub fn arr(&self) -> Result<&[Json], String> {
        match self {
            Json::Arr(v) => Ok(v),
            j => Err(format!("not an array: {:?}", short(j))),
        }
    }
    pub fn obj(&self) -> Result<&[(String, Json)], String> {
        match self {
            Json::Obj(v) => Ok(v),
            j => Err(format!("not an object: {:?}", short(j))),
        }
    }
    pub fn nums(&self) -> Result<Vec<f64>, String> {
        self.arr()?.iter().map(|x| x.num()).collect()
    }
    pub fn obj_of(pairs: Vec<(&str, Json)>) -> Json {
        Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
    pub fn f(x: f64) -> Json {
        Json::Num(x)
    }
    pub fn i(x: i64) -> Json {
        Json::Int(x)
    }
    pub fn list(v: &[f64]) -> Json {
        Json::Arr(v.iter().map(|&x| Json::Num(x)).collect())
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Json::Num(x) => {
                if x.is_nan() {
                    out.push_str("\"nan\"");
                } else if x.is_infinite() {
                    out.push_str(if *x > 0.0 { "\"inf\"" } else { "\"-inf\"" });
                } else {
                    let _ = write!(out, "{x:?}"); // shortest round-trip form
                }
            }
            Json::Str(s) => {
                out.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        c if (c as u32) < 0x20 => {
                            let _ = write!(out, "\\u{:04x}", c as u32);
                        }
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Json::Arr(v) => {
                out.push('[');
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    x.write(out);
                }
                out.push(']');
            }
            Json::Obj(v) => {
                out.push('{');
                for (i, (k, x)) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    Json::Str(k.clone()).write(out);
                    out.push(':');
                    x.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn short(j: &Json) -> String {
    let mut s = String::new();
    j.write(&mut s);
    s.chars().take(80).collect()
}

pub fn parse(text: &str) -> Result<Json, String> {
    let b = text.as_bytes();
    let mut i = 0usize;
    let v = value(b, &mut i)?;
    ws(b, &mut i);
    if i != b.len() {
        return Err(format!("trailing data at {i}"));
    }
    Ok(v)
}

fn ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn value(b: &[u8], i: &mut usize) -> Result<Json, String> {
    ws(b, i);
    let c = *b.get(*i).ok_or("unexpected end")?;
    match c {
        b'{' => {
            *i += 1;
            let mut v = Vec::new();
            ws(b, i);
            if b.get(*i) == Some(&b'}') {
                *i += 1;
                return Ok(Json::Obj(v));
            }
            loop {
                ws(b, i);
                let k = match value(b, i)? {
                    Json::Str(s) => s,
                    _ => return Err(format!("object key at {i}")),
                };
                ws(b, i);
                if b.get(*i) != Some(&b':') {
                    return Err(format!("expected : at {i}"));
                }
                *i += 1;
                v.push((k, value(b, i)?));
                ws(b, i);
                match b.get(*i) {
                    Some(b',') => *i += 1,
                    Some(b'}') => {
                        *i += 1;
                        return Ok(Json::Obj(v));
                    }
                    _ => return Err(format!("expected , or }} at {i}")),
                }
            }
        }
        b'[' => {
            *i += 1;
            let mut v = Vec::new();
            ws(b, i);
            if b.get(*i) == Some(&b']') {
                *i += 1;
                return Ok(Json::Arr(v));
            }
            loop {
                v.push(value(b, i)?);
                ws(b, i);
                match b.get(*i) {
                    Some(b',') => *i += 1,
                    Some(b']') => {
                        *i += 1;
                        return Ok(Json::Arr(v));
                    }
                    _ => return Err(format!("expected , or ] at {i}")),
                }
            }
        }
        b'"' => {
            *i += 1;
            let mut s = String::new();
            loop {
                let c = *b.get(*i).ok_or("unterminated string")?;
                *i += 1;
                match c {
                    b'"' => return Ok(Json::Str(s)),
                    b'\\' => {
                        let e = *b.get(*i).ok_or("bad escape")?;
                        *i += 1;
                        match e {
                            b'n' => s.push('\n'),
                            b't' => s.push('\t'),
                            b'r' => s.push('\r'),
                            b'b' => s.push('\u{8}'),
                            b'f' => s.push('\u{c}'),
                            b'u' => {
                                let h = std::str::from_utf8(b.get(*i..*i + 4).ok_or("bad \\u")?)
                                    .map_err(|e| e.to_string())?;
                                let cp = u32::from_str_radix(h, 16).map_err(|e| e.to_string())?;
                                s.push(char::from_u32(cp).unwrap_or('?'));
                                *i += 4;
                            }
                            c => s.push(c as char),
                        }
                    }
                    _ => {
                        // copy a UTF-8 run
                        let start = *i - 1;
                        let mut end = *i;
                        while end < b.len() && b[end] != b'"' && b[end] != b'\\' {
                            end += 1;
                        }
                        s.push_str(std::str::from_utf8(&b[start..end]).map_err(|e| e.to_string())?);
                        *i = end;
                    }
                }
            }
        }
        b't' if b[*i..].starts_with(b"true") => {
            *i += 4;
            Ok(Json::Bool(true))
        }
        b'f' if b[*i..].starts_with(b"false") => {
            *i += 5;
            Ok(Json::Bool(false))
        }
        b'n' if b[*i..].starts_with(b"null") => {
            *i += 4;
            Ok(Json::Null)
        }
        _ => {
            let start = *i;
            while *i < b.len() && matches!(b[*i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                *i += 1;
            }
            let t = std::str::from_utf8(&b[start..*i]).map_err(|e| e.to_string())?;
            t.parse::<f64>()
                .map(Json::Num)
                .map_err(|_| format!("bad number {t:?} at {start}"))
        }
    }
}

pub fn read_json(p: &Path) -> Result<Json, String> {
    let t = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    parse(&t)
}

// ------------------------------------------------------------------------------------------------ npy

/// An array header: dtype (`<f8`, `<c16`, `<i8`), shape, data offset.
pub struct Npy {
    pub dtype: String,
    pub shape: Vec<usize>,
    offset: u64,
    path: std::path::PathBuf,
}

impl Npy {
    pub fn open(p: &Path) -> Result<Self, String> {
        let mut f = std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
        let mut pre = [0u8; 10];
        f.read_exact(&mut pre).map_err(|e| e.to_string())?;
        if &pre[..6] != b"\x93NUMPY" {
            return Err(format!("{}: not an npy file", p.display()));
        }
        let (hl, start) = if pre[6] == 1 {
            (u16::from_le_bytes([pre[8], pre[9]]) as usize, 10u64)
        } else {
            let mut x = [0u8; 2];
            f.read_exact(&mut x).map_err(|e| e.to_string())?;
            (
                u32::from_le_bytes([pre[8], pre[9], x[0], x[1]]) as usize,
                12u64,
            )
        };
        let mut h = vec![0u8; hl];
        f.read_exact(&mut h).map_err(|e| e.to_string())?;
        let h = String::from_utf8_lossy(&h).to_string();
        if h.contains("'fortran_order': True") {
            return Err("fortran order not supported".into());
        }
        let dt = h
            .split("'descr':")
            .nth(1)
            .and_then(|s| s.split('\'').nth(1))
            .ok_or("no descr")?
            .to_string();
        let sh = h
            .split("'shape':")
            .nth(1)
            .and_then(|s| s.split('(').nth(1))
            .and_then(|s| s.split(')').next())
            .ok_or("no shape")?;
        let shape: Vec<usize> = sh
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<usize>().map_err(|e| e.to_string()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            dtype: dt,
            shape,
            offset: start + hl as u64,
            path: p.to_path_buf(),
        })
    }

    fn row_len(&self) -> usize {
        self.shape.iter().skip(1).product::<usize>()
    }

    fn bytes(&self, rows: std::ops::Range<usize>, esize: usize) -> Result<Vec<u8>, String> {
        let rl = self.row_len();
        let mut f = std::fs::File::open(&self.path).map_err(|e| e.to_string())?;
        f.seek(SeekFrom::Start(
            self.offset + (rows.start * rl * esize) as u64,
        ))
        .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; (rows.end - rows.start) * rl * esize];
        f.read_exact(&mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }

    /// Rows `rows` of a `<f8` array, flattened.
    pub fn f64_rows(&self, rows: std::ops::Range<usize>) -> Result<Vec<f64>, String> {
        if self.dtype != "<f8" {
            return Err(format!("dtype {} is not <f8", self.dtype));
        }
        Ok(self
            .bytes(rows, 8)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c))
            .collect())
    }

    /// Rows `rows` of a `<c16` array, flattened.
    pub fn c64_rows(&self, rows: std::ops::Range<usize>) -> Result<Vec<c64>, String> {
        if self.dtype != "<c16" {
            return Err(format!("dtype {} is not <c16", self.dtype));
        }
        Ok(self
            .bytes(rows, 16)?
            .as_chunks::<16>()
            .0
            .iter()
            .map(|c| {
                c64::new(
                    f64::from_le_bytes(c[..8].try_into().unwrap_or([0; 8])),
                    f64::from_le_bytes(c[8..].try_into().unwrap_or([0; 8])),
                )
            })
            .collect())
    }

    /// The whole `<i8` array, flattened.
    pub fn i64_all(&self) -> Result<Vec<i64>, String> {
        if self.dtype != "<i8" {
            return Err(format!("dtype {} is not <i8", self.dtype));
        }
        Ok(self
            .bytes(0..self.shape[0], 8)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| i64::from_le_bytes(*c))
            .collect())
    }

    pub fn rows(&self) -> usize {
        self.shape.first().copied().unwrap_or(1)
    }

    pub fn cols(&self) -> usize {
        self.shape.get(1).copied().unwrap_or(1)
    }
}
