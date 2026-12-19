//! Progressive, world-locked ambient occlusion.
//!
//! The cast-shadow heightfield ([`super::shadow`]) already gives us a
//! camera-centred, ground-pinned relief field. This module bakes a horizon-based
//! ambient-occlusion field from it — the fraction of the sky hemisphere each
//! ground cell can see — into a world-locked texture the terrain shader samples.
//!
//! The bake runs every direction in **one pass** (`ao_shader.wgsl`, drawn by
//! Run: `run_passes`): an earlier multi-frame accumulation exposed partial,
//! too-bright states every time the region re-keyed, which read as flicker.
//! Once baked, the field is **cached** — AO is sun-independent,
//! so it's reused across pans (within the region), tilts, orbits and the whole
//! day/night cycle, recomputed only when the terrain region or resident DEM
//! changes. That's the "save the info" half: the texture *is* the saved result.

use bytemuck::{Pod, Zeroable};

/// Total azimuth directions in a full bake. More = smoother AO, more frames to
/// converge. 16 reads as proper directional occlusion without banding.
pub(crate) const TOTAL_DIRS: u32 = 16;
/// Heightfield texels marched per direction — the AO reach. Scaled with
/// HEIGHT_DIM (256) so the world reach is a fixed fraction of the visible extent.
const STEPS: u32 = 43;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub(crate) struct AoParams {
    inv_dim: f32,
    texel_world: f32,
    dir_start: f32,
    dir_count: f32,
    total_dirs: f32,
    steps: f32,
    _pad: [f32; 2],
}

/// Identity of the region an AO field was baked for. Deliberately **excludes the
/// sun** (AO is ambient, sun-independent) so time-of-day changes never trigger a
/// rebake — only a settle in a new region or freshly-streamed DEM does.
#[derive(PartialEq, Eq, Clone)]
pub(crate) struct AoKey {
    /// Absolute world origin of the field (bit patterns so the key is `Eq`).
    pub origin: [u32; 2],
    /// World extent of the field.
    pub size: u32,
    /// Monotonic DEM-insert count — a freshly-filled region rebakes.
    pub dem_inserts: u64,
}

pub(crate) struct AoField {
    /// The region the baked field is keyed to: a bake runs when it changes.
    pub(crate) key: Option<AoKey>,
}

impl AoField {
    pub(crate) fn new() -> Self {
        Self { key: None }
    }

    /// **The bake `key`'s field needs**, when it is not the one baked: its parameters (all directions, one pass), for
    /// Run's bake into the field. `world_size` is the field's world extent (to size the march step). `None` while the
    /// baked field stands.
    pub(crate) fn bake(&mut self, key: AoKey, world_size: f32) -> Option<AoParams> {
        if self.key.as_ref() == Some(&key) {
            return None;
        }
        self.key = Some(key);
        Some(AoParams {
            inv_dim: 1.0 / super::shadow::HEIGHT_DIM as f32,
            texel_world: world_size / super::shadow::HEIGHT_DIM as f32,
            dir_start: 0.0,
            dir_count: TOTAL_DIRS as f32,
            total_dirs: TOTAL_DIRS as f32,
            steps: STEPS as f32,
            _pad: [0.0, 0.0],
        })
    }
}
