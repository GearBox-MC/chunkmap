//! The save journal: map regions not in their own files yet, many in one file.
//!
//! Every file write costs the game's fsync on the client thread (~18 ms) whatever its size, so
//! while the player moves about, a minute's changed regions go into one segment
//! (`worlds/<world>/pending.<n>.bin`) with one write. The region files themselves are written
//! where a hitch can't be seen (paused, or in a screen) and on leaving; the segments are deleted
//! once they all are. What is left after a crash is read back on the next visit.
//!
//! Kept free of the game API so it can be unit tested.

const MAGIC: &[u8; 4] = b"CMJ1";

/// The file name of segment `n`.
pub fn segment_name(n: u32) -> String {
    format!("pending.{n}.bin")
}

/// The number of a segment's file name, or none for another file.
pub fn segment_number(name: &str) -> Option<u32> {
    let n = name.strip_prefix("pending.")?.strip_suffix(".bin")?.parse().ok()?;
    (segment_name(n) == name).then_some(n)
}

/// A segment holding `entries` (region file path, its bytes).
pub fn encode<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for (path, bytes) in entries {
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

/// The entries of a segment, or none when it is damaged.
pub fn decode(mut data: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, rest) = data.split_at_checked(n)?;
        *data = rest;
        Some(head)
    }
    fn len(data: &mut &[u8]) -> Option<usize> {
        Some(u32::from_le_bytes(take(data, 4)?.try_into().ok()?) as usize)
    }
    if take(&mut data, 4)? != MAGIC {
        return None;
    }
    let mut out = Vec::new();
    while !data.is_empty() {
        let (path_len, bytes_len) = (len(&mut data)?, len(&mut data)?);
        let path = std::str::from_utf8(take(&mut data, path_len)?).ok()?.to_owned();
        out.push((path, take(&mut data, bytes_len)?.to_vec()));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_segment_reads_back() {
        let data = encode([("worlds/a/t.0.-1.bin", &b"abc"[..]), ("worlds/a/t.1.0.bin", &b""[..])]);
        assert_eq!(
            decode(&data).unwrap(),
            vec![("worlds/a/t.0.-1.bin".to_owned(), b"abc".to_vec()), ("worlds/a/t.1.0.bin".to_owned(), Vec::new())]
        );
        assert_eq!(decode(&encode([])).unwrap(), Vec::new());
    }

    #[test]
    fn a_damaged_segment_is_refused() {
        let data = encode([("worlds/a/t.0.0.bin", &b"abc"[..])]);
        // Cut anywhere but right after the magic (an empty segment).
        for n in (0..data.len()).filter(|n| *n != 4) {
            assert!(decode(&data[..n]).is_none(), "cut at {n}");
        }
        assert!(decode(b"CMR3").is_none());
        let mut huge = MAGIC.to_vec();
        huge.extend_from_slice(&[0xFF; 8]);
        assert!(decode(&huge).is_none());
    }

    #[test]
    fn segment_names() {
        assert_eq!(segment_number(&segment_name(12)), Some(12));
        for other in ["pending.bin", "pending.x.bin", "pending.01.bin", "pending.+1.bin", "waypoints.txt"] {
            assert_eq!(segment_number(other), None, "{other}");
        }
    }
}
