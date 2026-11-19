# Chunk Map

Minimap, full-screen world map with cave mode, waypoints with teleport, structure finder, and chunk claiming / force-loading.

A map and chunk-management mod for Horizon.

- Minimap (square or round, optionally rotating) with coordinates, biome, entity dots and a compass. Ctrl+M toggles it.
- Full-screen map (M): drag to pan, wheel to zoom, chunk grid (G); explored areas are saved per world and dimension.
- Every dimension, modded ones included. Xaero-style cave mode (V: off / auto / on); Page Up / Page Down pick the cave
  height, Home follows you again. The Nether shows its floor, not the roof; the End's void is black.
- Waypoints: create, rename, recolour, hide, beam on/off, delete; death points; in-world beams and labels.
  With cheats on (or as an operator) teleport to any waypoint, across dimensions.
- Explore area: loads and generates the area around the map view and marks structures (villages, temples, trial chambers…)
  with the game's own locate search. Generated chunks stay in the save, as if you had walked there.
- Claim chunks (C on the map) and force-load them (Shift+click), up to 500 / 25 by default. Force-loaded chunks keep
  ticking in any dimension, also while you are elsewhere, and come back after quitting and rejoining (single player).
- Settings in `config/chunkmap-common.toml`. English and Simplified Chinese.

Inspired by FTB Chunks; an independent reimplementation for Horizon, sharing no code or assets with it, and not affiliated with FTB.

## 中文简介

小地图 + 全屏地图（支持洞穴模式和所有维度）、路径点（可编辑，开作弊可传送）、结构探索、区块认领与强制加载（跨维度、退出重进依然有效）。

## Install

Find **Chunk Map** on the Mods page of the Horizon launcher (Horizon's registry), or download `chunkmap.hmod` from this
repository's [releases](../../releases), put it in your instance's `horizon-mods/` folder and add
`mod.chunkmap:true` to `horizon-mods.txt`. Each release names the Horizon Nightly build it was made for.

## Build

```sh
cargo install --locked --git https://github.com/horizon-rust/horizon cargo-horizon-mod
cargo horizon-mod build --wasm      # → target/horizon-mod/chunkmap.hmod
```

`Cargo.toml` pins the Horizon SDK build (`[package.metadata.horizon] sdk`); `cargo horizon-mod update --horizon <build>`
moves it to another Nightly.

## License

© 2026 HerculeWu. Licensed under [CC BY-NC-SA 4.0](LICENSE). See [NOTICE.md](NOTICE.md) for the third-party code the
built mod contains.
