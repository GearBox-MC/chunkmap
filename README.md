# Chunk Map

Minimap, full-screen world map with cave mode, waypoints with teleport, structure finder, and chunk claiming / force-loading.

A map and chunk-management mod for Horizon.

- Minimap (square or round, optionally rotating) with coordinates, biome, entity dots and a compass. Ctrl+M toggles it.
- Full-screen map (M): drag to pan, wheel to zoom, chunk grid (G); explored areas are saved per world and dimension.
- Every dimension, modded ones included. Xaero-style cave mode (V: off / auto / on); Page Up / Page Down pick the cave
  height, Home follows you again. The Nether shows its floor, not the roof; the End's void is black.
- Waypoints: create, rename, recolour, hide, beam on/off, delete; death points; in-world beams and labels.
  With cheats on (or as an operator) teleport to any waypoint, across dimensions.
- Explore area: loads and generates the area around the map view (at most 33 × 33 chunks per request) and marks
  structures (villages, temples, trial chambers…) with the game's own locate search. Generated chunks stay in the save,
  as if you had walked there. One exploration runs at a time per player, with a 30 s cooldown after it (operators skip
  the cooldown; both are configurable).
- Claim chunks (C on the map) and force-load them (Shift+click). Every claim records its owner, and the limits are
  per-player quotas: 500 claimed / 25 force-loaded chunks per player by default. A player changes only their own claims;
  operators (permission level 2+, or the single-player host with cheats on) may also unclaim or stop loading anyone's.
  Force-loaded chunks keep ticking, also while you are elsewhere, and are kept after quitting and rejoining. The mod
  only releases forced chunks it forced itself: a chunk an admin forced with `/forceload` stays forced.
- Settings in `config/chunkmap-common.toml`. English and Simplified Chinese.

Inspired by FTB Chunks; an independent reimplementation for Horizon, sharing no code or assets with it, and not affiliated with FTB.

## 中文简介

小地图 + 全屏地图（支持洞穴模式和所有维度）、路径点（可编辑，开作弊可传送）、结构探索（每次最多 33×33 区块，每位玩家一次一个，结束后冷却 30 秒）、区块认领与强制加载（按玩家计算配额，默认每人 500 / 25；只能更改自己的认领，管理员可管理所有认领）。

## Install

Find **Chunk Map** on the Mods page of the Horizon launcher (Horizon's registry), or download `chunkmap.hmod` from this
repository's [releases](../../releases), put it in your instance's `horizon-mods/` folder and add
`mod.chunkmap:true` to `horizon-mods.txt`. Each release names the Horizon Nightly build it was made for.

## Changes in 0.3.0

- Saving the map no longer causes a stutter every two seconds: during play it is saved once a minute in one write, and
  the map files themselves are written while the game is paused or a screen is open. After a crash, what the last
  minute's save held is read back.
- Map files hold 32 × 32 chunks instead of 8 × 8. The game allows a mod 4096 files, which exploring some 8000 × 8000
  blocks used up; after that new areas were not saved.
- Your explored map is moved to the new files by itself, in every world; an old file is deleted only after the new one
  was written. **0.2.1 and older can't read the new files**, so back up `horizon-mod-data/chunkmap/` if you may go back.
- Leaving a world with much left to save could stop the mod before the map and waypoints were saved. Fixed.
- Built for Horizon Nightly 2026-12-25 (0342a42, Minecraft 26.4.1).

## Changes in 0.2.1

- Rebuilt for Horizon Nightly 2026-12-06 (11cd443): 0.2.0 no longer loads there (`Backend::level_datapack_read`
  changed). No change in behaviour.

## Changes in 0.2.0

- Force-loading is done on the server with the typed `chunk.set_forced` call on a level the server resolves from its own
  list of open levels; no command is built from anything a client sends. Chunk coordinates are integers.
- Claims are per player: each claim records its owner, quotas count per player, and only operators may change other
  players' claims. Claim requests are rate-limited. Claims saved by 0.1.0 have no owner: in single player they go to the
  host when the world opens; on a server they stay ownerless, so only operators can change them.
- The mod remembers which forced chunks it added (`ticket` lines in `horizon-mod-data/chunkmap/claims.txt` in the world)
  and never releases any other, so an admin's `/forceload` survives.
- Explore is capped at 33 × 33 chunks per request, one at a time per player, with a per-player cooldown.
- Moving old 32 × 32 map files to the 8 × 8 format: an old file is emptied only after every new file holding its tiles
  was written; if any write fails, the old files are kept and migrate again next time.
- Refused actions show a message on the map (English and Simplified Chinese).
- Built for Horizon Nightly 2026-11-22 (f1bb66f).

Known limit: when a world opens, the game opens only the level you are in. Chunks force-loaded in another dimension
are forced again (and tick) once that level is open, for example when someone goes there.

## Build

```sh
cargo install --locked --git https://github.com/horizon-rust/horizon --rev <build> cargo-horizon-mod
cargo horizon-mod build --wasm      # → target/horizon-mod/chunkmap.hmod
cargo test --lib                    # the claim, quota, cooldown and map-file migration rules
```

`Cargo.toml` pins the Horizon SDK build (`[package.metadata.horizon] sdk`); `cargo horizon-mod update --horizon <build>`
moves it to another Nightly.

## License

© 2026 HerculeWu. Licensed under [CC BY-NC-SA 4.0](LICENSE). See [NOTICE.md](NOTICE.md) for the third-party code the
built mod contains.
