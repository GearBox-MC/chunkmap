//! Container files: 4 × 4 map regions (`t.X.Z.bin`, 8 × 8 chunks each) in one file
//! (`p.X.Z.bin`, 32 × 32 chunks). The game allows a mod 4096 files and folders in all, which one
//! file a region used up after some 8000 × 8000 blocks. A container is a list of region names and
//! their packed bytes, coded as [`crate::journal`] codes them.
//!
//! Kept free of the game API so it can be unit tested.

use crate::client::{pack_region, unpack_region, PACKED_MAGIC, TILE_BYTES, TILE_MAGIC};

const SHIFT: i32 = 2;

pub fn region_name(rx: i32, rz: i32) -> String {
    format!("t.{rx}.{rz}.bin")
}

/// The position in a map file's name: `<kind>.X.Z.bin`.
pub fn parse(kind: &str, name: &str) -> Option<(i32, i32)> {
    let (x, z) = name.strip_prefix(kind)?.strip_prefix('.')?.strip_suffix(".bin")?.split_once('.')?;
    Some((x.parse().ok()?, z.parse().ok()?))
}

/// The container file a region file's contents belong in, both by path.
pub fn container_path(region: &str) -> Option<String> {
    let (dir, name) = region.rsplit_once('/')?;
    let (rx, rz) = parse("t", name)?;
    Some(format!("{dir}/p.{}.{}.bin", rx >> SHIFT, rz >> SHIFT))
}

/// The paths of the regions a container file can hold.
pub fn region_paths(container: &str) -> Vec<String> {
    let Some((dir, name)) = container.rsplit_once('/') else { return Vec::new() };
    let Some((px, pz)) = parse("p", name) else { return Vec::new() };
    let side = 1 << SHIFT;
    (0..side * side)
        .map(|i| format!("{dir}/{}", region_name(px * side + i % side, pz * side + i / side)))
        .collect()
}

/// The indexes of a packed region's tiles.
fn indexes(packed: &[u8]) -> Option<&[u8]> {
    if packed.get(..4)? != PACKED_MAGIC {
        return None;
    }
    packed.get(6..6 + u16::from_le_bytes([packed[4], packed[5]]) as usize)
}

/// A region's packed bytes with the tiles only its older copy has added: a tile, once explored,
/// is never dropped. (The newer copy lacks them when it was packed before the older was read.)
pub fn merge(newer: Vec<u8>, older: &[u8]) -> Vec<u8> {
    let Some(old_idx) = indexes(older) else { return newer };
    let Some(new_idx) = indexes(&newer) else { return older.to_vec() };
    if old_idx.iter().all(|i| new_idx.contains(i)) {
        return newer;
    }
    let (Some(new_raw), Some(old_raw)) = (unpack_region(&newer), unpack_region(older)) else { return newer };
    let mut raw = new_raw;
    let mut count = new_idx.len() as u16;
    for tile in old_raw[6..].chunks_exact(1 + TILE_BYTES).filter(|t| !new_idx.contains(&t[0])) {
        raw.extend_from_slice(tile);
        count += 1;
    }
    raw[..4].copy_from_slice(TILE_MAGIC);
    raw[4..6].copy_from_slice(&count.to_le_bytes());
    pack_region(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(tiles: &[(u8, u8)]) -> Vec<u8> {
        let mut raw = TILE_MAGIC.to_vec();
        raw.extend_from_slice(&(tiles.len() as u16).to_le_bytes());
        for (idx, v) in tiles {
            raw.push(*idx);
            raw.extend((0..TILE_BYTES).map(|i| v.wrapping_add((i % 7) as u8)));
        }
        pack_region(&raw)
    }

    #[test]
    fn names_and_containers() {
        assert_eq!(parse("t", "t.-3.12.bin"), Some((-3, 12)));
        for other in ["p.1.2.bin", "t.1.bin", "t.1.2.bin.5-6.tmp", "t.a.2.bin"] {
            assert_eq!(parse("t", other), None, "{other}");
        }
        assert_eq!(container_path("w/d/t.-1.5.bin").unwrap(), "w/d/p.-1.1.bin");
        assert_eq!(container_path("w/d/p.0.0.bin"), None);
    }

    #[test]
    fn every_region_of_a_container_belongs_to_it() {
        for c in ["w/d/p.0.0.bin", "w/d/p.-2.3.bin"] {
            let regions = region_paths(c);
            assert_eq!(regions.len(), 16);
            assert!(regions.iter().all(|r| container_path(r).as_deref() == Some(c)));
        }
    }

    #[test]
    fn merging_keeps_every_tile_and_the_newer_copy() {
        let (new, old) = (region(&[(1, 10), (2, 20)]), region(&[(2, 99), (3, 30)]));
        assert_eq!(merge(new, &old), region(&[(1, 10), (2, 20), (3, 30)]));
    }

    #[test]
    fn merging_with_nothing_new_or_damage() {
        let new = region(&[(1, 10), (2, 20)]);
        assert_eq!(merge(new.clone(), &region(&[(1, 5)])), new);
        assert_eq!(merge(new.clone(), b"junk"), new);
        assert_eq!(merge(new.clone(), &region(&[(9, 5)])[..200]), new);
        assert_eq!(merge(b"junk".to_vec(), &new), new);
    }
}
