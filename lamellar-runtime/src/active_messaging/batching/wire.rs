// Compact record codec shared by the stream/adaptive batchers.
//
// A frame is a packed (unaligned) sequence of records. Each record starts with a
// 4-byte little-endian word: body_len:24 | flags:4 | kind:4, followed by body_len
// bytes of body. All multi-byte fields are little-endian.
//
//   AM / RETURN_AM: am_id u32 | req_id u64 | [sub_id u64] | team_addr u64 | payload
//   DATA:           req_id u64 | [sub_id u64] | darc_len u32 | darcs | payload
//   UNITS:          count u32 | count x (req_id u64 | sub_id varint)
//   PAD:            body ignored (ring-wrap filler)
//
// [sub_id] is omitted when F_SUB0 is set (sub_id == 0, the common case).

use crate::active_messaging::ReqId;
use crate::active_messaging::registered_active_message::AmId;
use crate::active_messaging::{WireBuf, WireBufFull};

pub(crate) const REC_HDR_LEN: usize = 4;
pub(crate) const MAX_REC_BODY: usize = (1 << 24) - 1;

pub(crate) const KIND_AM: u8 = 1;
pub(crate) const KIND_RETURN_AM: u8 = 2;
pub(crate) const KIND_DATA: u8 = 3;
pub(crate) const KIND_UNITS: u8 = 4;
pub(crate) const KIND_PAD: u8 = 5;

pub(crate) const F_SUB0: u8 = 1;

#[inline(always)]
fn hdr_word(kind: u8, flags: u8, body_len: usize) -> u32 {
    // a longer body would spill into the flag and kind bits and corrupt the record (and with it the frame), so this is a
    // hard check rather than a debug one: AM and data records are capped by `too_big`, but units records are not
    let len = u32::try_from(body_len)
        .ok()
        .filter(|&l| l < 1 << 24)
        .unwrap_or_else(|| {
            panic!("AM batch record body of {body_len} bytes exceeds the 24-bit length field (max {MAX_REC_BODY})")
        });
    len | ((flags as u32 & 0xf) << 24) | ((kind as u32) << 28)
}

#[inline(always)]
fn sub_flags(req_id: &ReqId) -> u8 {
    if req_id.sub_id == 0 { F_SUB0 } else { 0 }
}

#[inline(always)]
fn req_len(req_id: &ReqId) -> usize {
    if req_id.sub_id == 0 { 8 } else { 16 }
}

#[inline(always)]
fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

/// Request-id fields of a record.
#[inline(always)]
fn put_req(c: &mut WireBuf<'_>, req_id: &ReqId) {
    c.put(&(req_id.id as u64).to_le_bytes());
    if req_id.sub_id != 0 {
        c.put(&(req_id.sub_id as u64).to_le_bytes());
    }
}

#[inline(always)]
fn put_varint(c: &mut WireBuf<'_>, mut v: u64) {
    while v >= 0x80 {
        c.put(&[(v as u8) | 0x80]);
        v >>= 7;
    }
    c.put(&[v as u8]);
}

/// Total encoded size (header included) of an AM / return-AM record.
#[inline(always)]
pub(crate) fn am_rec_len(req_id: &ReqId, payload_len: usize) -> usize {
    REC_HDR_LEN + 4 + req_len(req_id) + 8 + payload_len
}

/// Total encoded size (header included) of a data record.
#[inline(always)]
pub(crate) fn data_rec_len(req_id: &ReqId, darc_len: usize, payload_len: usize) -> usize {
    REC_HDR_LEN + req_len(req_id) + 4 + darc_len + payload_len
}

/// Total encoded size (header included) of a units record holding `reqs`.
pub(crate) fn units_rec_len<'a>(reqs: impl Iterator<Item = &'a ReqId>) -> usize {
    REC_HDR_LEN + 4 + reqs.map(|r| 8 + varint_len(r.sub_id as u64)).sum::<usize>()
}

/// Appends a record of at most `rec_len` bytes that `enc` writes in place into `buf`'s spare capacity (not
/// zero-filled first: that would be a memset per AM). `enc` returns whether it wrote a record; if so, the bytes it
/// wrote (counted by the [`WireBuf`] itself) become part of `buf`, otherwise `buf` is left as it was.
#[inline(always)]
pub(crate) fn append(
    buf: &mut Vec<u8>,
    rec_len: usize,
    enc: impl FnOnce(&mut WireBuf<'_>) -> bool,
) -> bool {
    buf.reserve(rec_len);
    let start = buf.len();
    let written = {
        let mut c = WireBuf::new(&mut buf.spare_capacity_mut()[..rec_len]);
        if !enc(&mut c) {
            return false;
        }
        c.len()
    };
    // SAFETY: `reserve` made the capacity at least `start + rec_len`, and `written <= rec_len` bytes after `start`
    // are initialized: a `WireBuf` counts exactly the prefix it has written, and it writes only initialized bytes.
    unsafe { buf.set_len(start + written) };
    true
}

/// Encodes an AM (`ret == false`) or return-AM record into `c`, whose capacity must be exactly the record's
/// `am_rec_len`; `fill` writes the payload in place. Returns `false` (the record is unusable) if `fill` failed,
/// for example because the payload outgrew the slot. If `fill` wrote less than the slot holds, the header carries
/// the true length and `c.len()` is the record's real size.
#[inline(always)]
pub(crate) fn enc_am(
    c: &mut WireBuf<'_>,
    ret: bool,
    am_id: AmId,
    req_id: &ReqId,
    team_addr: usize,
    fill: impl FnOnce(&mut WireBuf<'_>) -> Result<(), WireBufFull>,
) -> bool {
    let kind = if ret { KIND_RETURN_AM } else { KIND_AM };
    let flags = sub_flags(req_id);
    let body_len = c.capacity() - REC_HDR_LEN;
    c.put(&hdr_word(kind, flags, body_len).to_le_bytes());
    c.put(&(am_id as u32).to_le_bytes());
    put_req(c, req_id);
    c.put(&(team_addr as u64).to_le_bytes());
    if fill(c).is_err() {
        return false;
    }
    if c.remaining() != 0 {
        // the payload came out shorter than sized (BE-AM2): record the length actually written
        c.patch(
            0,
            &hdr_word(kind, flags, c.len() - REC_HDR_LEN).to_le_bytes(),
        );
    }
    true
}

/// Makes the record of `c.len()` bytes at the start of a fixed-size slot (a stream ring slot, which cannot shrink)
/// fill the whole slot, after an encoder wrote less than the slot holds. With room for a PAD record, the gap becomes
/// one (zeroed body); otherwise the record's body is widened over the gap, with zero bytes (the gap is at most 3
/// bytes, and the AM payload decoders ignore trailing bytes). If `ok` is false the record is unusable and the whole
/// slot becomes a PAD record.
pub(crate) fn seal_slot(c: &mut WireBuf<'_>, ok: bool) {
    if !ok {
        c.clear();
        c.fill_zero();
        c.patch(0, &pad_hdr(c.capacity()));
        return;
    }
    let used = c.len();
    let gap = c.remaining();
    if gap == 0 {
        return;
    }
    if gap >= REC_HDR_LEN {
        c.fill_zero();
        c.patch(used, &pad_hdr(gap));
    } else {
        let w = u32::from_le_bytes(
            *c.written()
                .first_chunk::<REC_HDR_LEN>()
                .expect("record header written"),
        );
        let body = u32::try_from(c.capacity() - REC_HDR_LEN)
            .expect("a record body fits its 24-bit length");
        let widened = (w & !0x00ff_ffff) | body;
        c.fill_zero();
        c.patch(0, &widened.to_le_bytes());
    }
}

/// Encodes a data (remote result) record into `c` (capacity exactly `data_rec_len`).
#[inline(always)]
pub(crate) fn enc_data(c: &mut WireBuf<'_>, req_id: &ReqId, darcs: &[u8], payload: &[u8]) -> bool {
    let body_len = c.capacity() - REC_HDR_LEN;
    c.put(&hdr_word(KIND_DATA, sub_flags(req_id), body_len).to_le_bytes());
    put_req(c, req_id);
    c.put(&(darcs.len() as u32).to_le_bytes());
    c.put(darcs);
    c.put(payload);
    true
}

/// Encodes one units record for `reqs` (non-empty) into `c` (capacity exactly `units_rec_len`).
#[inline(always)]
pub(crate) fn enc_units(c: &mut WireBuf<'_>, reqs: &[ReqId]) -> bool {
    debug_assert!(!reqs.is_empty());
    let body_len = c.capacity() - REC_HDR_LEN;
    c.put(&hdr_word(KIND_UNITS, 0, body_len).to_le_bytes());
    c.put(&(reqs.len() as u32).to_le_bytes());
    for r in reqs {
        c.put(&(r.id as u64).to_le_bytes());
        put_varint(c, r.sub_id as u64);
    }
    true
}

/// Header word of a PAD record spanning `rec_len` (>= REC_HDR_LEN) bytes.
#[inline(always)]
pub(crate) fn pad_hdr(rec_len: usize) -> [u8; REC_HDR_LEN] {
    hdr_word(KIND_PAD, 0, rec_len - REC_HDR_LEN).to_le_bytes()
}

/// Appends an AM (`ret == false`) or return-AM (`ret == true`) record.
pub(crate) fn put_am(
    buf: &mut Vec<u8>,
    ret: bool,
    am_id: AmId,
    req_id: &ReqId,
    team_addr: usize,
    payload: &[u8],
) {
    append(buf, am_rec_len(req_id, payload.len()), |c| {
        enc_am(c, ret, am_id, req_id, team_addr, |p| p.try_extend(payload))
    });
}

/// Appends a data (remote result) record.
#[cfg_attr(not(test), allow(dead_code))] // Vec encoders used by the codec tests
pub(crate) fn put_data(buf: &mut Vec<u8>, req_id: &ReqId, darcs: &[u8], payload: &[u8]) {
    append(buf, data_rec_len(req_id, darcs.len(), payload.len()), |c| {
        enc_data(c, req_id, darcs, payload)
    });
}

/// Appends one units record carrying every req id in `reqs` (must be non-empty).
#[cfg_attr(not(test), allow(dead_code))] // Vec encoders used by the codec tests
pub(crate) fn put_units(buf: &mut Vec<u8>, reqs: &[ReqId]) {
    append(buf, units_rec_len(reqs.iter()), |c| enc_units(c, reqs));
}

#[inline(always)]
fn rd_u32(b: &[u8], i: &mut usize) -> u32 {
    let v = u32::from_le_bytes(
        *b[*i..]
            .first_chunk::<4>()
            .expect("truncated batch wire record"),
    );
    *i += 4;
    v
}

#[inline(always)]
fn rd_u64(b: &[u8], i: &mut usize) -> u64 {
    let v = u64::from_le_bytes(
        *b[*i..]
            .first_chunk::<8>()
            .expect("truncated batch wire record"),
    );
    *i += 8;
    v
}

#[inline(always)]
fn rd_varint(b: &[u8], i: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let byte = b[*i];
        *i += 1;
        v |= ((byte & 0x7f) as u64) << shift;
        if byte < 0x80 {
            return v;
        }
        shift += 7;
    }
}

#[inline(always)]
fn rd_req(b: &[u8], i: &mut usize, flags: u8) -> ReqId {
    let id = rd_u64(b, i) as usize;
    let sub_id = if flags & F_SUB0 != 0 {
        0
    } else {
        rd_u64(b, i) as usize
    };
    ReqId { id, sub_id }
}

pub(crate) enum Record<'a> {
    Am {
        ret: bool,
        am_id: AmId,
        req_id: ReqId,
        team_addr: usize,
        payload: &'a [u8],
    },
    Data {
        req_id: ReqId,
        darcs: &'a [u8],
        payload: &'a [u8],
    },
    Units(UnitsIter<'a>),
    Pad,
}

pub(crate) struct UnitsIter<'a> {
    body: &'a [u8],
    pos: usize,
    remaining: u32,
}

impl Iterator for UnitsIter<'_> {
    type Item = ReqId;
    #[inline]
    fn next(&mut self) -> Option<ReqId> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let id = rd_u64(self.body, &mut self.pos) as usize;
        let sub_id = rd_varint(self.body, &mut self.pos) as usize;
        Some(ReqId { id, sub_id })
    }
}

/// Decodes every record in a frame, in order.
pub(crate) struct RecordIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> RecordIter<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        RecordIter { data, pos: 0 }
    }
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Record<'a>;
    fn next(&mut self) -> Option<Record<'a>> {
        if self.pos + REC_HDR_LEN > self.data.len() {
            debug_assert_eq!(self.pos, self.data.len(), "trailing bytes in stream frame");
            return None;
        }
        let w = rd_u32(self.data, &mut self.pos);
        let body_len = (w & 0x00ff_ffff) as usize;
        let flags = ((w >> 24) & 0xf) as u8;
        let kind = (w >> 28) as u8;
        let body = &self.data[self.pos..self.pos + body_len];
        self.pos += body_len;
        let mut i = 0;
        Some(match kind {
            KIND_AM | KIND_RETURN_AM => {
                let am_id = rd_u32(body, &mut i) as AmId;
                let req_id = rd_req(body, &mut i, flags);
                let team_addr = rd_u64(body, &mut i) as usize;
                Record::Am {
                    ret: kind == KIND_RETURN_AM,
                    am_id,
                    req_id,
                    team_addr,
                    payload: &body[i..],
                }
            }
            KIND_DATA => {
                let req_id = rd_req(body, &mut i, flags);
                let darc_len = rd_u32(body, &mut i) as usize;
                let darcs = &body[i..i + darc_len];
                Record::Data {
                    req_id,
                    darcs,
                    payload: &body[i + darc_len..],
                }
            }
            KIND_UNITS => {
                let remaining = rd_u32(body, &mut i);
                Record::Units(UnitsIter {
                    body,
                    pos: i,
                    remaining,
                })
            }
            KIND_PAD => Record::Pad,
            k => panic!("[LAMELLAR ERROR] unknown stream record kind {k}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut buf = Vec::new();
        let r0 = ReqId {
            id: 0xdead_beef,
            sub_id: 0,
        };
        let r1 = ReqId { id: 7, sub_id: 300 };
        put_am(&mut buf, false, 5, &r0, 0x1000, b"hello");
        put_am(&mut buf, true, 9, &r1, 0x2000, b"");
        put_data(&mut buf, &r1, b"dd", b"payload");
        put_units(&mut buf, &[r0, r1]);
        let exp = am_rec_len(&r0, 5)
            + am_rec_len(&r1, 0)
            + data_rec_len(&r1, 2, 7)
            + units_rec_len([r0, r1].iter());
        assert_eq!(buf.len(), exp);

        let recs: Vec<_> = RecordIter::new(&buf).collect();
        assert_eq!(recs.len(), 4);
        match &recs[0] {
            Record::Am {
                ret,
                am_id,
                req_id,
                team_addr,
                payload,
            } => {
                assert!(!ret);
                assert_eq!(
                    (*am_id, req_id.id, req_id.sub_id, *team_addr),
                    (5, 0xdead_beef, 0, 0x1000)
                );
                assert_eq!(*payload, b"hello");
            }
            _ => panic!(),
        }
        match &recs[1] {
            Record::Am {
                ret,
                am_id,
                req_id,
                payload,
                ..
            } => {
                assert!(ret);
                assert_eq!((*am_id, req_id.id, req_id.sub_id), (9, 7, 300));
                assert!(payload.is_empty());
            }
            _ => panic!(),
        }
        match &recs[2] {
            Record::Data {
                req_id,
                darcs,
                payload,
            } => {
                assert_eq!((req_id.id, req_id.sub_id), (7, 300));
                assert_eq!((*darcs, *payload), (&b"dd"[..], &b"payload"[..]));
            }
            _ => panic!(),
        }
        match recs.into_iter().nth(3).unwrap() {
            Record::Units(it) => {
                let v: Vec<_> = it.map(|r| (r.id, r.sub_id)).collect();
                assert_eq!(v, vec![(0xdead_beef, 0), (7, 300)]);
            }
            _ => panic!(),
        }
    }

    fn am_payloads(buf: &[u8]) -> Vec<Option<Vec<u8>>> {
        // Some(payload) per AM record, None per PAD record
        RecordIter::new(buf)
            .map(|r| match r {
                Record::Am { payload, .. } => Some(payload.to_vec()),
                Record::Pad => None,
                _ => panic!("unexpected record"),
            })
            .collect()
    }

    // BE-AM2: an AM payload shorter than sized shrinks its record (Vec path), and the next record still parses.
    #[test]
    fn am_payload_shorter_than_sized() {
        let r = ReqId { id: 3, sub_id: 0 };
        let mut buf = Vec::new();
        assert!(append(&mut buf, am_rec_len(&r, 10), |c| {
            enc_am(c, false, 1, &r, 0, |p| p.try_extend(b"abc"))
        }));
        assert_eq!(buf.len(), am_rec_len(&r, 3));
        put_am(&mut buf, false, 2, &r, 0, b"next");
        assert_eq!(
            am_payloads(&buf),
            vec![Some(b"abc".to_vec()), Some(b"next".to_vec())]
        );
        // the normal path is byte-identical to `put_am`
        let mut a = Vec::new();
        put_am(&mut a, false, 1, &r, 0, b"abc");
        assert_eq!(&buf[..a.len()], &a[..]);
    }

    // BE-AM2: an AM payload that outgrows its slot leaves the buffer unchanged.
    #[test]
    fn am_payload_longer_than_sized() {
        let r = ReqId { id: 3, sub_id: 9 };
        let mut buf = Vec::new();
        put_am(&mut buf, false, 2, &r, 0, b"first");
        let before = buf.clone();
        assert!(!append(&mut buf, am_rec_len(&r, 2), |c| {
            enc_am(c, false, 1, &r, 0, |p| p.try_extend(b"too long"))
        }));
        assert_eq!(buf, before);
    }

    // BE-AM2, stream ring slots (fixed size): a shorter record is followed by a PAD record, or widened with zeros
    // when the gap is too small for a PAD header; a failed record becomes one PAD record.
    #[test]
    fn seal_fixed_slot() {
        let r = ReqId { id: 5, sub_id: 0 };
        for (sized, written) in [(20usize, 4usize), (6, 4), (5, 4), (4, 4)] {
            let len = am_rec_len(&r, sized);
            let mut slot = vec![0xeeu8; len];
            {
                let mut c = WireBuf::from_init(&mut slot);
                let ok = enc_am(&mut c, false, 1, &r, 0, |p| {
                    p.try_extend(&b"wxyz"[..written])
                });
                seal_slot(&mut c, ok);
                assert_eq!(c.len(), len);
            }
            let recs = am_payloads(&slot);
            let gap = sized - written;
            if gap >= REC_HDR_LEN {
                assert_eq!(recs, vec![Some(b"wxyz".to_vec()), None]);
            } else {
                let mut want = b"wxyz".to_vec();
                want.resize(sized, 0);
                assert_eq!(recs, vec![Some(want)]);
            }
        }
        let len = am_rec_len(&r, 2);
        let mut slot = vec![0xeeu8; len];
        {
            let mut c = WireBuf::from_init(&mut slot);
            let ok = enc_am(&mut c, false, 1, &r, 0, |p| p.try_extend(b"too long"));
            assert!(!ok);
            seal_slot(&mut c, ok);
        }
        assert_eq!(am_payloads(&slot), vec![None]);
        assert!(slot[REC_HDR_LEN..].iter().all(|b| *b == 0));
    }
}
