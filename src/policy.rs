//! The server's rules for claims, force-loading and exploring, kept free of the game API so they
//! can be unit tested: who may change which chunk, the per-player quotas, which force-load
//! tickets are the mod's own, the claim request rate limit and the explore cooldown.

use std::collections::{BTreeMap, BTreeSet};

/// A player's id.
pub type Uuid = u128;

/// Refusal codes sent back to the client (`ClaimSync::refused`).
pub const OK: u8 = 0;
pub const REFUSED_CLAIM_LIMIT: u8 = 1;
pub const REFUSED_FORCE_LIMIT: u8 = 2;
pub const REFUSED_UNAVAILABLE: u8 = 3;
/// Some chunks belong to another player (or to nobody): only an operator may change them.
pub const REFUSED_NOT_OWNER: u8 = 4;
/// Too many requests in a short time.
pub const REFUSED_RATE: u8 = 5;
/// The request named a dimension other than the one the player is in.
pub const REFUSED_DIMENSION: u8 = 6;

pub const ACT_CLAIM: u8 = 0;
pub const ACT_UNCLAIM: u8 = 1;
pub const ACT_FORCE: u8 = 2;
pub const ACT_UNFORCE: u8 = 3;

/// The most chunks one claim request may name (the client sends at most 2048).
pub const MAX_CHUNKS_PER_REQUEST: usize = 2048;

/// Who asks: a player, and whether they are an operator (permission level ≥ 2, or the
/// single-player host with cheats on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Actor {
    pub uuid: Uuid,
    pub op: bool,
}

/// Per-player quotas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_claims: usize,
    pub max_force: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    /// Who claimed it; none for claims saved by 0.1.0 that no player could be given.
    pub owner: Option<Uuid>,
    pub forced: bool,
}

/// A chunk of a dimension.
pub type ChunkKey = (String, i32, i32);

#[derive(Default, Debug, Clone)]
pub struct Claims {
    /// dim → chunk → claim.
    pub map: BTreeMap<String, BTreeMap<(i32, i32), Claim>>,
    /// The chunks this mod forced in the world itself (saved with the claims). Only these are
    /// ever released: a chunk forced by anyone else (`/forceload`) stays forced.
    pub tickets: BTreeSet<ChunkKey>,
}

impl Claims {
    /// (claimed, force-loaded) chunks of `owner`, in every dimension.
    pub fn counts(&self, owner: Uuid) -> (usize, usize) {
        let mut c = (0, 0);
        for m in self.map.values() {
            for cl in m.values() {
                if cl.owner == Some(owner) {
                    c.0 += 1;
                    if cl.forced {
                        c.1 += 1;
                    }
                }
            }
        }
        c
    }

    #[cfg(test)]
    pub fn get(&self, dim: &str, x: i32, z: i32) -> Option<Claim> {
        self.map.get(dim).and_then(|m| m.get(&(x, z))).copied()
    }

    /// Applies one request of `actor` in `dim` (already resolved by the server) to the chunks
    /// (x, z pairs). Returns the first refusal met, [`OK`] if none: the rest is still applied.
    pub fn apply(&mut self, actor: Actor, action: u8, dim: &str, chunks: &[i32], limits: Limits) -> u8 {
        let mut refused = OK;
        let mut refuse = |code: u8| {
            if refused == OK {
                refused = code;
            }
        };
        let (mut claimed, mut forced) = self.counts(actor.uuid);
        let m = self.map.entry(dim.to_owned()).or_default();
        for pair in chunks.chunks_exact(2).take(MAX_CHUNKS_PER_REQUEST) {
            let key = (pair[0], pair[1]);
            let cur = m.get(&key).copied();
            let mine = cur.is_some_and(|c| c.owner == Some(actor.uuid));
            match action {
                ACT_CLAIM => match cur {
                    None => {
                        if claimed >= limits.max_claims {
                            refuse(REFUSED_CLAIM_LIMIT);
                            continue;
                        }
                        m.insert(key, Claim { owner: Some(actor.uuid), forced: false });
                        claimed += 1;
                    }
                    Some(_) if mine => {}
                    // Claimed by someone else (an operator may unclaim it first).
                    Some(_) => refuse(REFUSED_NOT_OWNER),
                },
                ACT_UNCLAIM => match cur {
                    None => {}
                    Some(c) if mine || actor.op => {
                        m.remove(&key);
                        if mine {
                            claimed -= 1;
                            if c.forced {
                                forced -= 1;
                            }
                        }
                    }
                    Some(_) => refuse(REFUSED_NOT_OWNER),
                },
                ACT_FORCE => match cur {
                    // Force-loading a chunk claims it first: only claimed chunks are loaded.
                    None => {
                        if claimed >= limits.max_claims {
                            refuse(REFUSED_CLAIM_LIMIT);
                            continue;
                        }
                        if forced >= limits.max_force {
                            refuse(REFUSED_FORCE_LIMIT);
                            continue;
                        }
                        m.insert(key, Claim { owner: Some(actor.uuid), forced: true });
                        claimed += 1;
                        forced += 1;
                    }
                    Some(c) if mine => {
                        if !c.forced {
                            if forced >= limits.max_force {
                                refuse(REFUSED_FORCE_LIMIT);
                                continue;
                            }
                            m.insert(key, Claim { forced: true, ..c });
                            forced += 1;
                        }
                    }
                    // Another player's chunk counts on their quota: not forced for them.
                    Some(_) => refuse(REFUSED_NOT_OWNER),
                },
                ACT_UNFORCE => match cur {
                    None => {}
                    Some(c) if !c.forced => {}
                    Some(c) if mine || actor.op => {
                        m.insert(key, Claim { forced: false, ..c });
                        if mine {
                            forced -= 1;
                        }
                    }
                    Some(_) => refuse(REFUSED_NOT_OWNER),
                },
                _ => {}
            }
        }
        if m.is_empty() {
            self.map.remove(dim);
        }
        refused
    }

    /// Gives every claim without an owner to `owner` (the single-player host): returns how many.
    pub fn adopt_ownerless(&mut self, owner: Uuid) -> usize {
        let mut n = 0;
        for m in self.map.values_mut() {
            for c in m.values_mut() {
                if c.owner.is_none() {
                    c.owner = Some(owner);
                    n += 1;
                }
            }
        }
        n
    }

    /// The chunks that should be force-loaded.
    pub fn desired_forced(&self) -> BTreeSet<ChunkKey> {
        let mut out = BTreeSet::new();
        for (dim, m) in &self.map {
            for (&(x, z), c) in m {
                if c.forced {
                    out.insert((dim.clone(), x, z));
                }
            }
        }
        out
    }

    /// What to do to the world's forced chunks so they match the claims: (`add`, `release`).
    /// `add`: chunks to force that this mod holds no ticket for yet. `release`: tickets of this
    /// mod no longer wanted. The caller adds a ticket only where the world holds none yet
    /// ([`Claims::added`]) and removes only what is in `release`: never another's ticket.
    pub fn plan_forced(&self) -> (Vec<ChunkKey>, Vec<ChunkKey>) {
        let desired = self.desired_forced();
        let add = desired.difference(&self.tickets).cloned().collect();
        let release = self.tickets.difference(&desired).cloned().collect();
        (add, release)
    }

    /// The mod forced `key` itself: its ticket is the mod's to release.
    pub fn added(&mut self, key: ChunkKey) {
        self.tickets.insert(key);
    }

    /// The mod's ticket of `key` was released.
    pub fn released(&mut self, key: &ChunkKey) {
        self.tickets.remove(key);
    }

    // ---- the claims file ----

    /// The file: `claim <dim> <x> <z> <forced 0|1> <owner hex | ->` and `ticket <dim> <x> <z>`
    /// lines. Lines of 0.1.0 (`<dim> <x> <z> <forced>`) load as ownerless claims; their forced
    /// chunks were forced by 0.1.0 itself (it ran `forceload add` for each at every start), so
    /// they count as the mod's own.
    pub fn parse(text: &str) -> Claims {
        let mut c = Claims::default();
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.is_empty() || parts[0].starts_with('#') {
                continue;
            }
            match parts[0] {
                "claim" if parts.len() >= 6 => {
                    let (Ok(x), Ok(z)) = (parts[2].parse::<i32>(), parts[3].parse::<i32>()) else { continue };
                    if !valid_dim(parts[1]) {
                        continue;
                    }
                    let owner = u128::from_str_radix(parts[5], 16).ok();
                    c.map.entry(parts[1].to_owned()).or_default().insert((x, z), Claim { owner, forced: parts[4] == "1" });
                }
                "ticket" if parts.len() >= 4 => {
                    let (Ok(x), Ok(z)) = (parts[2].parse::<i32>(), parts[3].parse::<i32>()) else { continue };
                    if valid_dim(parts[1]) {
                        c.tickets.insert((parts[1].to_owned(), x, z));
                    }
                }
                _ if parts.len() == 4 => {
                    // 0.1.0.
                    let (Ok(x), Ok(z)) = (parts[1].parse::<i32>(), parts[2].parse::<i32>()) else { continue };
                    if !valid_dim(parts[0]) {
                        continue;
                    }
                    let forced = parts[3] == "1";
                    c.map.entry(parts[0].to_owned()).or_default().insert((x, z), Claim { owner: None, forced });
                    if forced {
                        c.tickets.insert((parts[0].to_owned(), x, z));
                    }
                }
                _ => {}
            }
        }
        c
    }

    pub fn to_text(&self) -> String {
        let mut text = String::from(
            "# chunkmap claims v2\n# claim <dimension> <chunk x> <chunk z> <force-loaded 0|1> <owner uuid | ->\n# ticket <dimension> <chunk x> <chunk z>: a force-load ticket chunkmap added itself\n",
        );
        for (dim, m) in &self.map {
            for ((x, z), c) in m {
                let owner = c.owner.map_or("-".to_owned(), |u| format!("{u:032x}"));
                text.push_str(&format!("claim {dim} {x} {z} {} {owner}\n", u8::from(c.forced)));
            }
        }
        for (dim, x, z) in &self.tickets {
            text.push_str(&format!("ticket {dim} {x} {z}\n"));
        }
        text
    }
}

/// A resource location as the game writes dimension ids: `namespace:path` of `[a-z0-9_.-]` (and
/// `/` in the path). Anything else in the claims file is skipped.
pub fn valid_dim(s: &str) -> bool {
    let Some((ns, path)) = s.split_once(':') else { return false };
    let ok = |c: char, slash: bool| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c) || (slash && c == '/');
    !ns.is_empty() && !path.is_empty() && ns.chars().all(|c| ok(c, false)) && path.chars().all(|c| ok(c, true))
}

/// Claim requests per player: at most `BURST` at once, refilled at one per `REFILL` ticks.
#[derive(Default, Debug)]
pub struct RateLimit {
    /// uuid → (tokens, the tick they were counted at).
    buckets: BTreeMap<Uuid, (u32, u64)>,
}

impl RateLimit {
    pub const BURST: u32 = 8;
    pub const REFILL: u64 = 5;

    /// Whether a request now is allowed (and counts it).
    pub fn allow(&mut self, uuid: Uuid, tick: u64) -> bool {
        let b = self.buckets.entry(uuid).or_insert((Self::BURST, tick));
        let refill = (tick.saturating_sub(b.1) / Self::REFILL) as u32;
        if refill > 0 {
            b.0 = (b.0 + refill).min(Self::BURST);
            b.1 += refill as u64 * Self::REFILL;
        }
        if b.0 == 0 {
            return false;
        }
        b.0 -= 1;
        true
    }

    pub fn forget(&mut self, uuid: Uuid) {
        self.buckets.remove(&uuid);
    }
}

/// The hard cap of one explore request's radius in chunks: (2 × 16 + 1)² = 1089 chunks.
pub const EXPLORE_RADIUS_CAP: i32 = 16;

/// Why an explore request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExploreRefusal {
    /// The player's previous request is still running.
    Busy,
    /// Wait this many more ticks.
    Cooldown(u64),
}

/// One explore request in flight per player, and a cooldown between them (from the end of the
/// previous one). Operators are exempt from the cooldown, not from the one-at-a-time rule.
#[derive(Default, Debug)]
pub struct ExploreGate {
    running: BTreeSet<Uuid>,
    /// uuid → the tick the last request ended.
    last_end: BTreeMap<Uuid, u64>,
}

impl ExploreGate {
    pub fn check(&self, actor: Actor, tick: u64, cooldown: u64) -> Result<(), ExploreRefusal> {
        if self.running.contains(&actor.uuid) {
            return Err(ExploreRefusal::Busy);
        }
        if !actor.op {
            if let Some(&end) = self.last_end.get(&actor.uuid) {
                let ready = end + cooldown;
                if tick < ready {
                    return Err(ExploreRefusal::Cooldown(ready - tick));
                }
            }
        }
        Ok(())
    }

    pub fn started(&mut self, uuid: Uuid) {
        self.running.insert(uuid);
    }

    /// The request ended (done, cancelled, or the player left).
    pub fn ended(&mut self, uuid: Uuid, tick: u64) {
        if self.running.remove(&uuid) {
            self.last_end.insert(uuid, tick);
        }
    }
}

/// The radius an explore request gets: at least 1, at most the configured maximum and never
/// more than [`EXPLORE_RADIUS_CAP`].
pub fn explore_radius(asked: i32, configured_max: i32) -> i32 {
    asked.clamp(1, configured_max.clamp(1, EXPLORE_RADIUS_CAP))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Actor = Actor { uuid: 0xA, op: false };
    const B: Actor = Actor { uuid: 0xB, op: false };
    const OP: Actor = Actor { uuid: 0x0F, op: true };
    const LIM: Limits = Limits { max_claims: 500, max_force: 25 };
    const OW: &str = "minecraft:overworld";

    #[test]
    fn claim_records_owner() {
        let mut c = Claims::default();
        assert_eq!(c.apply(A, ACT_CLAIM, OW, &[1, 2], LIM), OK);
        assert_eq!(c.get(OW, 1, 2), Some(Claim { owner: Some(A.uuid), forced: false }));
    }

    #[test]
    fn non_owner_cannot_unclaim_or_unforce() {
        let mut c = Claims::default();
        c.apply(A, ACT_FORCE, OW, &[0, 0], LIM);
        assert_eq!(c.apply(B, ACT_UNCLAIM, OW, &[0, 0], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.apply(B, ACT_UNFORCE, OW, &[0, 0], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.apply(B, ACT_CLAIM, OW, &[0, 0], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.apply(B, ACT_FORCE, OW, &[0, 0], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.get(OW, 0, 0), Some(Claim { owner: Some(A.uuid), forced: true }));
    }

    #[test]
    fn owner_can_unforce_and_unclaim() {
        let mut c = Claims::default();
        c.apply(A, ACT_FORCE, OW, &[0, 0, 1, 1], LIM);
        assert_eq!(c.counts(A.uuid), (2, 2));
        assert_eq!(c.apply(A, ACT_UNFORCE, OW, &[0, 0], LIM), OK);
        assert_eq!(c.counts(A.uuid), (2, 1));
        assert_eq!(c.apply(A, ACT_UNCLAIM, OW, &[0, 0, 1, 1], LIM), OK);
        assert_eq!(c.counts(A.uuid), (0, 0));
        assert!(c.map.is_empty());
    }

    #[test]
    fn operator_can_remove_others_claims() {
        let mut c = Claims::default();
        c.apply(A, ACT_FORCE, OW, &[0, 0, 5, 5], LIM);
        assert_eq!(c.apply(OP, ACT_UNFORCE, OW, &[0, 0], LIM), OK);
        assert_eq!(c.get(OW, 0, 0).unwrap().forced, false);
        assert_eq!(c.apply(OP, ACT_UNCLAIM, OW, &[5, 5], LIM), OK);
        assert_eq!(c.get(OW, 5, 5), None);
        // The operator's own quota is untouched.
        assert_eq!(c.counts(OP.uuid), (0, 0));
        assert_eq!(c.counts(A.uuid), (1, 0));
    }

    #[test]
    fn quotas_are_per_player() {
        let lim = Limits { max_claims: 3, max_force: 1 };
        let mut c = Claims::default();
        assert_eq!(c.apply(A, ACT_CLAIM, OW, &[0, 0, 0, 1, 0, 2, 0, 3], lim), REFUSED_CLAIM_LIMIT);
        assert_eq!(c.counts(A.uuid), (3, 0));
        // A using up their quota leaves B's whole.
        assert_eq!(c.apply(B, ACT_CLAIM, OW, &[9, 0, 9, 1, 9, 2], lim), OK);
        assert_eq!(c.apply(A, ACT_FORCE, OW, &[0, 0, 0, 1], lim), REFUSED_FORCE_LIMIT);
        assert_eq!(c.counts(A.uuid), (3, 1));
        assert_eq!(c.apply(B, ACT_FORCE, OW, &[9, 0], lim), OK);
        assert_eq!(c.counts(B.uuid), (3, 1));
    }

    #[test]
    fn quota_counts_every_dimension() {
        let lim = Limits { max_claims: 2, max_force: 25 };
        let mut c = Claims::default();
        c.apply(A, ACT_CLAIM, OW, &[0, 0], lim);
        c.apply(A, ACT_CLAIM, "minecraft:the_nether", &[0, 0], lim);
        assert_eq!(c.apply(A, ACT_CLAIM, "minecraft:the_end", &[0, 0], lim), REFUSED_CLAIM_LIMIT);
    }

    #[test]
    fn ownerless_claims_need_an_operator() {
        let mut c = Claims::parse("minecraft:overworld 1 1 1\nminecraft:overworld 2 2 0\n");
        assert_eq!(c.get(OW, 1, 1), Some(Claim { owner: None, forced: true }));
        assert_eq!(c.apply(A, ACT_UNFORCE, OW, &[1, 1], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.apply(A, ACT_UNCLAIM, OW, &[2, 2], LIM), REFUSED_NOT_OWNER);
        assert_eq!(c.apply(OP, ACT_UNCLAIM, OW, &[2, 2], LIM), OK);
        // Ownerless chunks count on nobody's quota.
        assert_eq!(c.counts(A.uuid), (0, 0));
    }

    #[test]
    fn adopt_gives_ownerless_claims_to_host() {
        let mut c = Claims::parse("minecraft:overworld 1 1 1\nminecraft:overworld 2 2 0\n");
        c.apply(B, ACT_CLAIM, OW, &[3, 3], LIM);
        assert_eq!(c.adopt_ownerless(A.uuid), 2);
        assert_eq!(c.counts(A.uuid), (2, 1));
        assert_eq!(c.counts(B.uuid), (1, 0));
        assert_eq!(c.apply(A, ACT_UNCLAIM, OW, &[1, 1], LIM), OK);
    }

    #[test]
    fn legacy_forced_chunks_are_the_mods_own() {
        let c = Claims::parse("# chunkmap claims\nminecraft:overworld 1 1 1\nminecraft:overworld 2 2 0\n");
        assert!(c.tickets.contains(&(OW.to_owned(), 1, 1)));
        assert!(!c.tickets.contains(&(OW.to_owned(), 2, 2)));
        let (add, release) = c.plan_forced();
        assert!(add.is_empty() && release.is_empty());
    }

    #[test]
    fn file_round_trip() {
        let mut c = Claims::default();
        c.apply(A, ACT_FORCE, OW, &[-3, 7], LIM);
        c.apply(B, ACT_CLAIM, "minecraft:the_nether", &[1, -1], LIM);
        c.map.get_mut(OW).unwrap().insert((4, 4), Claim { owner: None, forced: false });
        c.added((OW.to_owned(), -3, 7));
        let back = Claims::parse(&c.to_text());
        assert_eq!(back.map, c.map);
        assert_eq!(back.tickets, c.tickets);
    }

    #[test]
    fn bad_dimension_ids_are_dropped_from_the_file() {
        let c = Claims::parse(
            "claim minecraft:overworld;say 1 1 1 -\nclaim minecraft:overworld 1 1 1 -\nevil run 2 2 1\nticket a:b 0 0\n",
        );
        assert_eq!(c.map.len(), 1);
        assert!(c.get(OW, 1, 1).is_some());
        assert!(c.tickets.contains(&("a:b".to_owned(), 0, 0)));
        assert!(!valid_dim("minecraft:overworld run say hi"));
        assert!(!valid_dim("overworld"));
        assert!(valid_dim("mymod:deep/dark_1"));
    }

    #[test]
    fn plan_never_releases_tickets_the_mod_did_not_add() {
        let mut c = Claims::default();
        c.apply(A, ACT_FORCE, OW, &[0, 0, 1, 1], LIM);
        let (add, release) = c.plan_forced();
        assert_eq!(add.len(), 2);
        assert!(release.is_empty());
        // Chunk 0,0 was forced already by an admin's /forceload: the mod adds no ticket there.
        c.added((OW.to_owned(), 1, 1));
        c.apply(A, ACT_UNFORCE, OW, &[0, 0, 1, 1], LIM);
        let (add, release) = c.plan_forced();
        assert!(add.is_empty());
        assert_eq!(release, vec![(OW.to_owned(), 1, 1)]);
    }

    #[test]
    fn request_size_is_capped() {
        let lim = Limits { max_claims: 100_000, max_force: 0 };
        let chunks: Vec<i32> = (0..10_000).flat_map(|i| [i, 0]).collect();
        let mut c = Claims::default();
        c.apply(A, ACT_CLAIM, OW, &chunks, lim);
        assert_eq!(c.counts(A.uuid).0, MAX_CHUNKS_PER_REQUEST);
    }

    #[test]
    fn rate_limit_bursts_then_refills() {
        let mut r = RateLimit::default();
        for _ in 0..RateLimit::BURST {
            assert!(r.allow(1, 100));
        }
        assert!(!r.allow(1, 100));
        assert!(r.allow(2, 100), "another player has their own bucket");
        assert!(!r.allow(1, 100 + RateLimit::REFILL - 1));
        assert!(r.allow(1, 100 + RateLimit::REFILL));
        assert!(!r.allow(1, 100 + RateLimit::REFILL));
    }

    #[test]
    fn explore_one_in_flight_and_cooldown() {
        let mut g = ExploreGate::default();
        let cd = 600;
        assert_eq!(g.check(A, 0, cd), Ok(()));
        g.started(A.uuid);
        assert_eq!(g.check(A, 10, cd), Err(ExploreRefusal::Busy));
        assert_eq!(g.check(B, 10, cd), Ok(()));
        g.ended(A.uuid, 100);
        assert_eq!(g.check(A, 100, cd), Err(ExploreRefusal::Cooldown(600)));
        assert_eq!(g.check(A, 699, cd), Err(ExploreRefusal::Cooldown(1)));
        assert_eq!(g.check(A, 700, cd), Ok(()));
    }

    #[test]
    fn operators_skip_the_cooldown_but_not_the_in_flight_rule() {
        let mut g = ExploreGate::default();
        g.started(OP.uuid);
        assert_eq!(g.check(OP, 1, 600), Err(ExploreRefusal::Busy));
        g.ended(OP.uuid, 2);
        assert_eq!(g.check(OP, 3, 600), Ok(()));
    }

    #[test]
    fn explore_radius_is_capped_at_1089_chunks() {
        assert_eq!(explore_radius(64, 64), 16);
        assert_eq!(explore_radius(64, 32), 16);
        assert_eq!(explore_radius(10, 32), 10);
        assert_eq!(explore_radius(10, 8), 8);
        assert_eq!(explore_radius(-5, 16), 1);
        let r = explore_radius(i32::MAX, i32::MAX);
        assert_eq!((2 * r + 1) * (2 * r + 1), 1089);
    }
}
