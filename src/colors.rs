//! The relief shading the map draws with, and the map colour ids the server tells blocks by
//! (`MapColor` ids only classify: the colours themselves come from the player's resources, see
//! `blockcolor`).

/// `MapColor.NONE`: a block the map doesn't draw (air, glass, ...).
pub const MC_NONE: u8 = 0;
/// `MapColor.WATER`'s id: water, whose depth is shaded.
pub const MC_WATER: u8 = 12;
/// A column's water depth of 255 with no colour: known, with nothing to draw (the void, or no
/// cave floor in reach): drawn black, unlike an unknown column.
pub const VOID_DEPTH: u8 = 255;
const VOID: u32 = 0xFF00_0000;

/// Scales an 0xRRGGBB colour by `f` (clamped per channel).
pub fn scale(rgb: u32, f: f32) -> u32 {
    let c = |s: u32| -> u32 { ((((rgb >> s) & 0xFF) as f32 * f).round().clamp(0.0, 255.0)) as u32 };
    (c(16) << 16) | (c(8) << 8) | c(0)
}

/// Mixes two 0xRRGGBB colours: `t` of `b` over `a`.
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let c = |s: u32| -> u32 {
        let x = ((a >> s) & 0xFF) as f32;
        let y = ((b >> s) & 0xFF) as f32;
        (x + (y - x) * t).round().clamp(0.0, 255.0) as u32
    };
    (c(16) << 16) | (c(8) << 8) | c(0)
}

/// The colour a column is drawn with: relief shading against the column to its north (as a map
/// item shades), or water darkened with depth. `rgb` 0 is an unknown column (transparent), or the
/// void with `depth` 255. In a cave layer (`cave`: its start and depth) lower floors are darker,
/// as Xaero's cave maps shade them.
pub fn shade(rgb: u32, height: i16, north: Option<i16>, depth: u8, checker: bool, cave: Option<(i32, i32)>) -> u32 {
    if rgb == 0 {
        return if depth == VOID_DEPTH { VOID } else { 0 };
    }
    let rgb = match cave {
        Some((start, d)) => {
            let t = ((start - height as i32) as f32 / d.max(1) as f32).clamp(0.0, 1.0);
            scale(rgb, 1.0 - 0.55 * t)
        }
        None => rgb,
    };
    if depth > 0 {
        // Deeper water is darker, with a faint checker between steps as a map item draws it.
        let d = depth.min(24) as f32;
        let mut f = 1.0 - d * 0.022;
        if checker && depth % 4 >= 2 {
            f -= 0.03;
        }
        return 0xFF00_0000 | scale(rgb, f.max(0.45));
    }
    let f = match north {
        Some(n) => {
            let dh = (height - n) as f32;
            if dh > 0.0 {
                1.0 + (dh * 0.06).min(0.18)
            } else if dh < 0.0 {
                1.0 - ((-dh) * 0.07).min(0.25)
            } else {
                1.0
            }
        }
        None => 1.0,
    };
    0xFF00_0000 | scale(rgb, f * 0.94)
}

/// A small, fast hasher for integer keys (FxHash), since map rendering looks tiles up per pixel.
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(*b as u64);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i as u64);
    }
    fn write_i32(&mut self, i: i32) {
        self.write_u64(i as u32 as u64);
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

pub type Fx = std::hash::BuildHasherDefault<FxHasher>;
pub type FxMap<K, V> = std::collections::HashMap<K, V, Fx>;
pub type FxSet<K> = std::collections::HashSet<K, Fx>;
