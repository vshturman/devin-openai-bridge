//! Minimal protobuf + Connect framing helpers.
use std::io::{Read, Write};

pub fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n > 127 {
        out.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn tag(field: u32, wire: u8, out: &mut Vec<u8>) {
    varint(((field as u64) << 3) | wire as u64, out);
}

pub fn put_varint(out: &mut Vec<u8>, field: u32, n: u64) {
    tag(field, 0, out);
    varint(n, out);
}

pub fn put_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    tag(field, 2, out);
    varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

pub fn put_str(out: &mut Vec<u8>, field: u32, s: &str) {
    put_bytes(out, field, s.as_bytes());
}

pub fn put_f64(out: &mut Vec<u8>, field: u32, v: f64) {
    tag(field, 1, out);
    out.extend_from_slice(&v.to_le_bytes());
}

#[derive(Debug, Clone, Copy)]
pub enum Val<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

impl<'a> Val<'a> {
    pub fn bytes(self) -> Option<&'a [u8]> {
        match self {
            Val::Bytes(b) => Some(b),
            _ => None,
        }
    }
    pub fn str(self) -> Option<String> {
        self.bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

fn read_varint(buf: &[u8], i: &mut usize) -> Result<u64, String> {
    let mut res = 0u64;
    for shift in (0..70).step_by(7) {
        let b = *buf.get(*i).ok_or("truncated varint")?;
        *i += 1;
        if shift < 64 {
            res |= ((b & 0x7f) as u64) << shift;
        }
        if b & 0x80 == 0 {
            return Ok(res);
        }
    }
    Err("oversized varint".into())
}

/// Decode all fields of a message. Fixed32/64 are returned as raw bytes.
pub fn fields(buf: &[u8]) -> Result<Vec<(u32, Val<'_>)>, String> {
    let (mut i, mut out) = (0, vec![]);
    while i < buf.len() {
        let t = read_varint(buf, &mut i)?;
        let num = (t >> 3) as u32;
        if num == 0 {
            return Err("invalid protobuf tag".into());
        }
        let take = |i: &mut usize, n: usize| -> Result<&[u8], String> {
            let end = i
                .checked_add(n)
                .filter(|e| *e <= buf.len())
                .ok_or("truncated field")?;
            let s = &buf[*i..end];
            *i = end;
            Ok(s)
        };
        let v = match t & 7 {
            0 => Val::Varint(read_varint(buf, &mut i)?),
            1 => Val::Bytes(take(&mut i, 8)?),
            2 => {
                let n = read_varint(buf, &mut i)? as usize;
                Val::Bytes(take(&mut i, n)?)
            }
            5 => Val::Bytes(take(&mut i, 4)?),
            w => return Err(format!("unsupported wire type {w}")),
        };
        out.push((num, v));
    }
    Ok(out)
}

const MAX_FRAME: usize = 64 * 1024 * 1024;

pub fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b).expect("write to Vec");
    e.finish().expect("finish gzip")
}

fn gunzip(b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(b)
        .take(MAX_FRAME as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("bad gzip frame: {e}"))?;
    if out.len() > MAX_FRAME {
        return Err("frame too large".into());
    }
    Ok(out)
}

/// Connect streaming envelope: flags(1) + len(4, BE) + payload.
pub fn frame(body: &[u8], compress: bool) -> Vec<u8> {
    let payload = if compress { gzip(body) } else { body.to_vec() };
    let mut out = vec![compress as u8];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend(payload);
    out
}

pub enum Frame {
    Data(Vec<u8>),
    /// End-of-stream trailer (JSON); `Some` carries a server error message.
    End(Option<String>),
}

/// Pop one complete frame off the front of `buf`, if available.
pub fn next_frame(buf: &mut Vec<u8>) -> Result<Option<Frame>, String> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let flags = buf[0];
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if flags & !3 != 0 {
        return Err(format!("unsupported Connect frame flags {flags}"));
    }
    if len > MAX_FRAME {
        return Err("stream frame too large".into());
    }
    if buf.len() < 5 + len {
        return Ok(None);
    }
    let raw: Vec<u8> = buf.drain(..5 + len).skip(5).collect();
    let payload = if flags & 1 != 0 { gunzip(&raw)? } else { raw };
    if flags & 2 == 0 {
        return Ok(Some(Frame::Data(payload)));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&payload).map_err(|e| format!("bad trailer: {e}"))?;
    let err = v.get("error").map(|e| {
        ["message", "code"]
            .iter()
            .find_map(|k| e.get(k).and_then(|x| x.as_str()))
            .unwrap_or("Devin stream error")
            .to_string()
    });
    Ok(Some(Frame::End(err)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_roundtrip() {
        let mut m = vec![];
        put_str(&mut m, 3, "hi");
        put_varint(&mut m, 5, 300);
        let f = fields(&m).unwrap();
        assert_eq!(f[0].0, 3);
        assert_eq!(f[0].1.str().unwrap(), "hi");
        assert!(matches!(f[1], (5, Val::Varint(300))));
        assert!(fields(&m[..m.len() - 1]).is_err());
    }

    #[test]
    fn frames() {
        for c in [false, true] {
            let mut buf = frame(b"abc", c);
            buf.extend(
                frame(br#"{"error":{"message":"boom"}}"#, false)
                    .iter()
                    .enumerate()
                    .map(|(i, b)| if i == 0 { 2 } else { *b }),
            );
            assert!(matches!(next_frame(&mut buf).unwrap(), Some(Frame::Data(d)) if d == b"abc"));
            assert!(
                matches!(next_frame(&mut buf).unwrap(), Some(Frame::End(Some(e))) if e == "boom")
            );
            assert!(next_frame(&mut buf).unwrap().is_none());
        }
        let mut partial = frame(b"abc", false);
        partial.pop();
        assert!(next_frame(&mut partial).unwrap().is_none());
    }
}
