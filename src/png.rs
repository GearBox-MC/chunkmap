//! A small PNG reader for block textures: non-interlaced images of any colour type and bit depth,
//! decoded to RGBA8. Only the top `max_rows` rows are unfiltered (an animated texture's frames are
//! stacked downwards, and the map wants the first).

/// An RGBA8 image.
#[allow(dead_code)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Inflated image data larger than this is refused (a 2048 × 2048 RGBA texture with its filter bytes).
const MAX_RAW: usize = 2048 * (2048 * 8 + 1);

pub fn decode(bytes: &[u8], max_rows: u32) -> Option<Image> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 8 || bytes[..8] != SIG {
        return None;
    }
    let mut pos = 8;
    let (mut width, mut height, mut depth, mut kind, mut interlace) = (0u32, 0u32, 0u8, 0u8, 0u8);
    let mut palette: &[u8] = &[];
    let mut trns: &[u8] = &[];
    let mut idat = Vec::new();
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?) as usize;
        let name = &bytes[pos + 4..pos + 8];
        let body = bytes.get(pos + 8..pos + 8 + len)?;
        match name {
            b"IHDR" if len >= 13 => {
                width = u32::from_be_bytes(body[0..4].try_into().ok()?);
                height = u32::from_be_bytes(body[4..8].try_into().ok()?);
                depth = body[8];
                kind = body[9];
                interlace = body[12];
            }
            b"PLTE" => palette = body,
            b"tRNS" => trns = body,
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        pos += 12 + len;
    }
    if width == 0 || height == 0 || interlace != 0 || width > 2048 {
        return None;
    }
    let channels: usize = match kind {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    if !matches!(depth, 1 | 2 | 4 | 8 | 16) || (kind == 3 && depth == 16) || (kind != 0 && kind != 3 && depth < 8) {
        return None;
    }
    let bits = channels * depth as usize;
    let bpp = bits.div_ceil(8);
    let stride = (width as usize * bits).div_ceil(8);
    let rows = height.min(max_rows.max(1)) as usize;
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, MAX_RAW).ok()?;
    if raw.len() < rows * (stride + 1) {
        return None;
    }

    // Unfilter the rows wanted.
    let mut cur = vec![0u8; stride];
    let mut prev = vec![0u8; stride];
    let mut rgba = Vec::with_capacity(width as usize * rows * 4);
    for r in 0..rows {
        let line = &raw[r * (stride + 1)..(r + 1) * (stride + 1)];
        let filter = line[0];
        cur.copy_from_slice(&line[1..]);
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                4 => paeth(a, b, c),
                _ => return None,
            };
            cur[i] = cur[i].wrapping_add(add);
        }
        for x in 0..width as usize {
            rgba.extend_from_slice(&pixel(&cur, x, kind, depth, channels, palette, trns));
        }
        std::mem::swap(&mut cur, &mut prev);
    }
    Some(Image { width, height: rows as u32, rgba })
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (pa, pb, pc) = ((p - a as i16).abs(), (p - b as i16).abs(), (p - c as i16).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Sample `n` (of `depth` bits) of a row.
fn sample(row: &[u8], n: usize, depth: u8) -> u16 {
    match depth {
        16 => u16::from_be_bytes([row[n * 2], row[n * 2 + 1]]),
        8 => row[n] as u16,
        d => {
            let per = 8 / d as usize;
            let byte = row[n / per];
            let shift = 8 - d as usize * (n % per + 1);
            ((byte >> shift) & ((1u8 << d) - 1)) as u16
        }
    }
}

fn pixel(row: &[u8], x: usize, kind: u8, depth: u8, channels: usize, palette: &[u8], trns: &[u8]) -> [u8; 4] {
    // A sample scaled to 8 bits.
    let to8 = |v: u16| -> u8 {
        match depth {
            16 => (v >> 8) as u8,
            8 => v as u8,
            d => ((v as u32 * 255) / ((1u32 << d) - 1)) as u8,
        }
    };
    let s = |c: usize| sample(row, x * channels + c, depth);
    match kind {
        0 => {
            let v = s(0);
            let clear = trns.len() >= 2 && u16::from_be_bytes([trns[0], trns[1]]) == v;
            let g = to8(v);
            [g, g, g, if clear { 0 } else { 255 }]
        }
        2 => {
            let (r, g, b) = (s(0), s(1), s(2));
            let clear = trns.len() >= 6
                && u16::from_be_bytes([trns[0], trns[1]]) == r
                && u16::from_be_bytes([trns[2], trns[3]]) == g
                && u16::from_be_bytes([trns[4], trns[5]]) == b;
            [to8(r), to8(g), to8(b), if clear { 0 } else { 255 }]
        }
        3 => {
            let i = s(0) as usize;
            let p = palette.get(i * 3..i * 3 + 3).unwrap_or(&[0, 0, 0]);
            [p[0], p[1], p[2], trns.get(i).copied().unwrap_or(255)]
        }
        4 => {
            let g = to8(s(0));
            [g, g, g, to8(s(1))]
        }
        _ => [to8(s(0)), to8(s(1)), to8(s(2)), to8(s(3))],
    }
}
