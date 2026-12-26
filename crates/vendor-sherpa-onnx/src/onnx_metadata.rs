//! Reads `model_type` from an ONNX file's top-level `metadata_props` without loading the graph.
//!
//! sherpa-onnx builds a full ONNX Runtime session of the streaming transducer encoder only to read
//! this string when `model_type` is empty, drops the session, and builds it again. Passing the hint
//! skips the throwaway session. Any doubt returns `None`, which is the old behaviour.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// `ModelProto.metadata_props` (`StringStringEntryProto`: key = 1, value = 2).
const METADATA_PROPS_FIELD: u64 = 14;
/// Larger metadata entries are skipped; real `model_type` entries are a few bytes.
const MAX_ENTRY_BYTES: u64 = 64 * 1024;
/// The only values sherpa-onnx's `OnlineTransducerModel::Create` accepts without opening a session.
const KNOWN_MODEL_TYPES: [&str; 5] = [
    "conformer",
    "ebranchformer",
    "lstm",
    "zipformer",
    "zipformer2",
];

/// The encoder's `model_type` when it is one of the five known values, else `None`.
pub(crate) fn online_transducer_model_type(encoder: &Path) -> Option<String> {
    let file = File::open(encoder).ok()?;
    let len = file.metadata().ok()?.len();
    model_type_from_reader(BufReader::new(file), len)
}

fn read_varint<R: Read>(r: &mut R) -> Option<u64> {
    let mut value = 0u64;
    for i in 0..10 {
        let mut b = [0u8; 1];
        r.read_exact(&mut b).ok()?;
        value |= u64::from(b[0] & 0x7f).checked_shl(7 * i)?;
        if b[0] & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn skip<R: Read + Seek>(r: &mut R, n: u64, remaining: u64) -> Option<()> {
    if n > remaining {
        return None;
    }
    r.seek(SeekFrom::Current(i64::try_from(n).ok()?)).ok()?;
    Some(())
}

fn model_type_from_reader<R: Read + Seek>(mut r: R, len: u64) -> Option<String> {
    loop {
        let pos = r.stream_position().ok()?;
        if pos >= len {
            return None;
        }
        let tag = read_varint(&mut r)?;
        let (field, wire) = (tag >> 3, tag & 7);
        let remaining = len.saturating_sub(r.stream_position().ok()?);
        match wire {
            0 => {
                read_varint(&mut r)?;
            }
            1 => skip(&mut r, 8, remaining)?,
            5 => skip(&mut r, 4, remaining)?,
            2 => {
                let n = read_varint(&mut r)?;
                let remaining = len.saturating_sub(r.stream_position().ok()?);
                if n > remaining {
                    return None;
                }
                if field == METADATA_PROPS_FIELD && n <= MAX_ENTRY_BYTES {
                    let mut buf = vec![0u8; usize::try_from(n).ok()?];
                    r.read_exact(&mut buf).ok()?;
                    if let Some(v) = parse_entry(&buf) {
                        return Some(v);
                    }
                } else {
                    skip(&mut r, n, remaining)?;
                }
            }
            _ => return None,
        }
    }
}

/// Parses one `StringStringEntryProto`; `Some` only for key `model_type` with a known value.
fn parse_entry(buf: &[u8]) -> Option<String> {
    let mut cur = std::io::Cursor::new(buf);
    let len = buf.len() as u64;
    let (mut key, mut value): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    while cur.position() < len {
        let tag = read_varint(&mut cur)?;
        if tag & 7 != 2 {
            return None;
        }
        let n = read_varint(&mut cur)?;
        let start = usize::try_from(cur.position()).ok()?;
        let end = start.checked_add(usize::try_from(n).ok()?)?;
        let bytes = buf.get(start..end)?;
        match tag >> 3 {
            1 => key = Some(bytes),
            2 => value = Some(bytes),
            _ => {}
        }
        cur.set_position(end as u64);
    }
    if key? != b"model_type" {
        return None;
    }
    let value = std::str::from_utf8(value?).ok()?;
    KNOWN_MODEL_TYPES
        .contains(&value)
        .then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return out;
            }
            out.push(b | 0x80);
        }
    }

    fn field(num: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = varint((num << 3) | 2);
        out.extend(varint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    fn entry(key: &str, value: &str) -> Vec<u8> {
        let mut p = field(1, key.as_bytes());
        p.extend(field(2, value.as_bytes()));
        field(14, &p)
    }

    fn graph() -> Vec<u8> {
        field(7, &vec![0xAB; 1 << 20])
    }

    fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("nwr-onnx-meta-{}-{name}.onnx", std::process::id()));
        File::create(&path).unwrap().write_all(bytes).unwrap();
        path
    }

    fn read(name: &str, bytes: &[u8]) -> Option<String> {
        let path = write_temp(name, bytes);
        let out = online_transducer_model_type(&path);
        let _ = std::fs::remove_file(&path);
        out
    }

    #[test]
    fn metadata_after_graph() {
        let mut b = graph();
        b.extend(entry("model_type", "zipformer2"));
        assert_eq!(read("after", &b).as_deref(), Some("zipformer2"));
    }

    #[test]
    fn metadata_before_graph() {
        let mut b = entry("other", "x");
        b.extend(entry("model_type", "zipformer"));
        b.extend(graph());
        assert_eq!(read("before", &b).as_deref(), Some("zipformer"));
    }

    #[test]
    fn unknown_value_is_none() {
        assert_eq!(read("unknown", &entry("model_type", "foo")), None);
    }

    #[test]
    fn missing_key_is_none() {
        let mut b = graph();
        b.extend(entry("version", "zipformer2"));
        assert_eq!(read("nokey", &b), None);
    }

    #[test]
    fn empty_file_is_none() {
        assert_eq!(read("empty", &[]), None);
    }

    #[test]
    fn truncated_length_is_none() {
        let mut b = entry("model_type", "zipformer2");
        b.truncate(b.len() - 3);
        assert_eq!(read("trunc", &b), None);
        let mut c = varint((7 << 3) | 2);
        c.push(0x80); // varint cut off
        assert_eq!(read("trunc-varint", &c), None);
    }

    #[test]
    fn huge_length_is_none_without_allocating() {
        for field_num in [14u64, 7] {
            let mut b = varint((field_num << 3) | 2);
            b.extend(varint(u64::MAX));
            assert_eq!(read(&format!("huge{field_num}"), &b), None);
        }
    }

    #[test]
    fn missing_file_is_none() {
        let p = std::env::temp_dir().join("nwr-onnx-meta-does-not-exist.onnx");
        assert_eq!(online_transducer_model_type(&p), None);
    }
}
