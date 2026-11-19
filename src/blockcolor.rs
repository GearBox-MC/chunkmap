//! Block colours for the map, worked out on the client from the player's own resources, as
//! JourneyMap and Xaero's map do: the texture on a block's top (from the game's resolved model,
//! `block_sprites`), or for a block with no top face (flowers, grass, fluids) the texture its
//! blockstate and model files name, read from the selected resource packs and averaged over its
//! visible pixels. Tinted faces carry their tint source; the biome colour is applied per column.
//! Nothing here holds a colour of the game's: a resource pack (or a mod's textures) gives its own.

use crate::colors::{FxMap, MC_WATER};
use crate::png;
use mod_api::*;

/// What a face's texture is multiplied by.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tint {
    None,
    Grass,
    Foliage,
    Water,
    Fixed(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlockColor {
    /// 0xRRGGBB, the texture's average.
    pub rgb: u32,
    pub tint: Tint,
}

/// A block whose texture can't be read: a neutral grey (the mod's own choice).
pub const MISSING: BlockColor = BlockColor { rgb: 0x80_8080, tint: Tint::None };

#[derive(Default)]
pub struct Colors {
    /// `block_sprites_version` the cache was built with: a resource reload clears it.
    version: Option<u64>,
    states: FxMap<BlockState, BlockColor>,
    /// Texture name → average colour, none for one that couldn't be read.
    textures: FxMap<String, Option<u32>>,
    pub computed: u64,
    pub missing: u64,
}

impl Colors {
    /// Clears the cache when the resources were reloaded (a resource pack turned on or off).
    /// Returns true when it did.
    pub fn check_reload(&mut self, host: &dyn ClientHost) -> bool {
        let v = host.block_sprites_version();
        if self.version == Some(v) {
            return false;
        }
        let had = self.version.is_some();
        self.version = Some(v);
        self.states.clear();
        self.textures.clear();
        if had {
            log::info!("chunkmap: resources reloaded: block colours are worked out again");
        }
        had
    }

    pub fn get(&self, state: BlockState) -> Option<BlockColor> {
        self.states.get(&state).copied()
    }

    /// The colour of `state` (`name` as `/setblock` writes it), worked out now if it isn't known.
    pub fn compute(&mut self, host: &dyn ClientHost, state: BlockState, name: &str) -> BlockColor {
        if let Some(c) = self.states.get(&state) {
            return *c;
        }
        let c = self.work_out(host, state, name).unwrap_or_else(|| {
            self.missing += 1;
            log::warn!("chunkmap: no texture found for {name}: drawn grey");
            MISSING
        });
        self.computed += 1;
        self.states.insert(state, c);
        c
    }

    fn work_out(&mut self, host: &dyn ClientHost, state: BlockState, name: &str) -> Option<BlockColor> {
        // The top of the game's own model of the state.
        if let Some(Some(sprites)) = host.block_sprites(&[state]).into_iter().next() {
            let top = &sprites.sides[1];
            let area = |f: &FaceSprite| (f.rect[2] - f.rect[0]).abs() * (f.rect[3] - f.rect[1]).abs();
            let mut best: Option<&FaceSprite> = None;
            for f in top {
                if best.is_none_or(|b| area(f) > area(b) + 1e-4) {
                    best = Some(f);
                }
            }
            if let Some(face) = best {
                if let Some(rgb) = self.texture(host, &face.texture) {
                    let tint = match face.tint {
                        None => Tint::None,
                        Some(TintSource::Grass) => Tint::Grass,
                        // The column reads give grass, foliage and water: dry foliage (leaf
                        // litter) takes the foliage colour.
                        Some(TintSource::Foliage) | Some(TintSource::DryFoliage) => Tint::Foliage,
                        Some(TintSource::Water) => Tint::Water,
                        Some(TintSource::Fixed(c)) => Tint::Fixed(c & 0xFF_FFFF),
                        Some(_) => Tint::None,
                    };
                    return Some(BlockColor { rgb, tint });
                }
            }
        }
        // No top face (crossed plants, fluids): the texture the blockstate's model names.
        let block = name.split('[').next().unwrap_or(name);
        let (texture, tinted) = self.model_texture(host, block)?;
        let rgb = self.texture(host, &texture)?;
        let water = host.block_states().map_color(state) == Some(MC_WATER);
        let tint = if water {
            Tint::Water
        } else if tinted {
            Tint::Grass
        } else {
            Tint::None
        };
        Some(BlockColor { rgb, tint })
    }

    /// The average colour of texture `name` (`block/stone`, `mymod:block/x`): its first frame's
    /// visible pixels, weighted by their alpha.
    fn texture(&mut self, host: &dyn ClientHost, name: &str) -> Option<u32> {
        if let Some(c) = self.textures.get(name) {
            return *c;
        }
        let (ns, path) = split_id(name);
        let c = Identifier::from_parts(ns, &format!("textures/{path}.png"))
            .ok()
            .and_then(|id| host.resource(PackType::ClientResources, &id))
            .and_then(|bytes| average(&bytes));
        self.textures.insert(name.to_owned(), c);
        c
    }

    /// The texture a block's model shows (its `particle`, else `cross`, `all`, ...), and whether
    /// any of its elements is tinted. Reads `blockstates/<block>.json` and the models it names.
    fn model_texture(&self, host: &dyn ClientHost, block: &str) -> Option<(String, bool)> {
        let (ns, path) = split_id(block);
        let states = read_json(host, ns, &format!("blockstates/{path}.json"))?;
        let model = first_model(&states)?;
        let mut textures: Vec<(String, String)> = Vec::new();
        let mut tinted = false;
        let mut next = Some(model);
        for _ in 0..16 {
            let Some(m) = next.take() else { break };
            let (mns, mpath) = split_id(&m);
            let Some(json) = read_json(host, mns, &format!("models/{mpath}.json")) else { break };
            if let Some(Json::Obj(t)) = json.get("textures") {
                for (k, v) in t {
                    if let Json::Str(v) = v {
                        if !textures.iter().any(|(k2, _)| k2 == k) {
                            textures.push((k.clone(), v.clone()));
                        }
                    }
                }
            }
            if let Some(Json::Arr(elements)) = json.get("elements") {
                tinted |= elements.iter().any(has_tint);
            }
            next = match json.get("parent") {
                Some(Json::Str(p)) => Some(p.clone()),
                _ => None,
            };
        }
        let lookup = |k: &str| textures.iter().find(|(k2, _)| k2 == k).map(|(_, v)| v.clone());
        let mut tex = ["particle", "cross", "all", "top", "end", "texture", "side"]
            .iter()
            .find_map(|k| lookup(k))
            .or_else(|| textures.first().map(|(_, v)| v.clone()))?;
        for _ in 0..8 {
            match tex.strip_prefix('#') {
                Some(r) => tex = lookup(r)?,
                None => break,
            }
        }
        if tex.starts_with('#') {
            return None;
        }
        Some((tex, tinted))
    }
}

fn split_id(id: &str) -> (&str, &str) {
    match id.split_once(':') {
        Some((ns, path)) => (ns, path),
        None => ("minecraft", id),
    }
}

fn read_json(host: &dyn ClientHost, ns: &str, path: &str) -> Option<Json> {
    let id = Identifier::from_parts(ns, path).ok()?;
    let bytes = host.resource(PackType::ClientResources, &id)?;
    Json::parse(std::str::from_utf8(&bytes).ok()?)
}

/// The first `model` a blockstate file names (a variant's, or a multipart case's).
fn first_model(j: &Json) -> Option<String> {
    match j {
        Json::Obj(fields) => {
            for (k, v) in fields {
                if k == "model" {
                    if let Json::Str(s) = v {
                        return Some(s.clone());
                    }
                }
            }
            fields.iter().find_map(|(_, v)| first_model(v))
        }
        Json::Arr(items) => items.iter().find_map(first_model),
        _ => None,
    }
}

/// An element with a face whose `tintindex` is 0 or more.
fn has_tint(element: &Json) -> bool {
    let Some(Json::Obj(faces)) = element.get("faces") else { return false };
    faces.iter().any(|(_, f)| matches!(f.get("tintindex"), Some(Json::Num(n)) if *n >= 0.0))
}

/// A PNG's average visible colour, its first animation frame (the top square).
fn average(bytes: &[u8]) -> Option<u32> {
    // The width (IHDR's first field) bounds the rows read: one frame.
    let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
    let img = png::decode(bytes, width).filter(|i| i.width > 0)?;
    let px = &img.rgba[..];
    let (mut r, mut g, mut b, mut w) = (0u64, 0u64, 0u64, 0u64);
    for p in px.chunks_exact(4) {
        let a = p[3] as u64;
        if a == 0 {
            continue;
        }
        r += p[0] as u64 * a;
        g += p[1] as u64 * a;
        b += p[2] as u64 * a;
        w += a;
    }
    if w == 0 {
        return None;
    }
    let c = |v: u64| ((v + w / 2) / w).min(255) as u32;
    Some((c(r) << 16) | (c(g) << 8) | c(b))
}

/// The colour a column is drawn with: `c`'s texture multiplied by its tint, the column's biome
/// colours (grass, foliage, water as the server read them; 0 where unknown). Never 0 (unknown).
pub fn apply_tint(c: BlockColor, grass: u32, foliage: u32, water: u32) -> u32 {
    let tint = match c.tint {
        Tint::None => None,
        Tint::Grass => Some(grass),
        Tint::Foliage => Some(foliage),
        Tint::Water => Some(water),
        Tint::Fixed(t) => Some(t),
    };
    let rgb = match tint.map(|t| t & 0xFF_FFFF).filter(|t| *t != 0) {
        Some(t) => {
            let m = |s: u32| (((c.rgb >> s) & 0xFF) * ((t >> s) & 0xFF) + 127) / 255;
            (m(16) << 16) | (m(8) << 8) | m(0)
        }
        None => c.rgb,
    };
    rgb.max(1)
}

// ---- a minimal JSON reader, for blockstate and model files ----

#[allow(dead_code)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(text: &str) -> Option<Json> {
        let mut p = Parser { s: text.as_bytes(), i: 0, depth: 0 };
        p.value()
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: u32,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<Json> {
        self.ws();
        self.depth += 1;
        if self.depth > 64 {
            return None;
        }
        let v = match *self.s.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut fields = Vec::new();
                if !self.eat(b'}') {
                    loop {
                        self.ws();
                        let k = self.string()?;
                        if !self.eat(b':') {
                            return None;
                        }
                        let v = self.value()?;
                        fields.push((k, v));
                        if self.eat(b',') {
                            continue;
                        }
                        if self.eat(b'}') {
                            break;
                        }
                        return None;
                    }
                }
                Json::Obj(fields)
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                if !self.eat(b']') {
                    loop {
                        items.push(self.value()?);
                        if self.eat(b',') {
                            continue;
                        }
                        if self.eat(b']') {
                            break;
                        }
                        return None;
                    }
                }
                Json::Arr(items)
            }
            b'"' => Json::Str(self.string()?),
            b't' => self.word("true", Json::Bool(true))?,
            b'f' => self.word("false", Json::Bool(false))?,
            b'n' => self.word("null", Json::Null)?,
            _ => {
                let start = self.i;
                while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.s[start..self.i]).ok()?;
                Json::Num(t.parse().ok()?)
            }
        };
        self.depth -= 1;
        Some(v)
    }

    fn word(&mut self, w: &str, v: Json) -> Option<Json> {
        if self.s[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Some(v)
        } else {
            None
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.s.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.s.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let hex = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            let ch = char::from_u32(u32::from_str_radix(hex, 16).ok()?).unwrap_or('?');
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        other => out.push(other),
                    }
                }
                _ => out.push(c),
            }
        }
        String::from_utf8(out).ok()
    }
}
