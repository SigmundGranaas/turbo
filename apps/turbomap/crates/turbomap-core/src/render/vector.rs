//! Vector-tile render pipeline. One pipeline draws both polygon fills and
//! line strokes — they're already triangulated by lyon at tessellation
//! time, so the GPU just sees position+color triangles.


use bytemuck::{Pod, Zeroable};

use crate::scene::Scene;
use crate::tile::{PlacedTile, TileId};

use super::terrain::TerrainCache;
use super::vector_cache::VectorMeshCache;

/// A tile's block in the storage array Run's vector program reads by slot: the WGSL `TileUniform` (60 bytes) at its
/// array stride (rounded up to its 16-byte alignment).
const TILE_STRIDE: usize = 64;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct CameraUniform {
    /// World → clip 4×4 — see raster `shader.wgsl` for the rationale.
    view_proj: [[f32; 4]; 4],
    /// `.x` = screen pixels per world unit at the current zoom
    /// (`256 * 2^zoom`); the vertex shader divides a vertex's `width_px`
    /// by it to get the world half-width, so strokes stay a constant pixel
    /// width as the camera zooms — without re-tessellating. Packed as a
    /// vec4 to keep the Rust + WGSL layouts both exactly 80 bytes.
    params: [f32; 4],
}

/// One call of Run's vector pass: the tile at `slot` of the frame's blocks, drawn from its mesh (`index_count` of its
/// indices) and draped on its DEM (`None`: the flat placeholder, no terrain under it).
pub(crate) struct VectorDraw {
    pub(crate) slot: u32,
    pub(crate) vertices: munch_passes::run::Memory,
    pub(crate) indices: munch_passes::run::Memory,
    pub(crate) index_count: u32,
    pub(crate) dem: Option<munch_passes::run::Memory>,
}

/// Output of [`VectorPipeline::prepare`]: what Run's vector pass draws: the camera block, the tiles' blocks (written
/// to `tiles` for this frame) and a call a tile that has geometry.
pub(crate) struct PreparedVector {
    pub(crate) camera: Vec<u8>,
    pub(crate) tiles: munch_passes::run::Memory,
    pub(crate) draws: Vec<VectorDraw>,
}

pub(crate) struct VectorPipeline {
    /// The frame's tile blocks: written each frame, read by Run's vector program by slot.
    tiles_buffer: wgpu::Buffer,
    tiles: munch_passes::run::Memory,
    capacity: usize,
    account: munch_gpu::Account,
    queue: crate::upload::UploadQueue,
}

/// A storage buffer for `capacity` tile blocks, made through `account`, and the same as Run memory.
fn tile_storage(account: &munch_gpu::Account, capacity: usize) -> (wgpu::Buffer, munch_passes::run::Memory) {
    let owned = account.buffer(&wgpu::BufferDescriptor {
        label: Some("turbomap-vector-tiles"),
        size: (capacity * TILE_STRIDE) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    (wgpu::Buffer::clone(&owned), munch_passes::run::Memory::buffer(owned))
}

impl VectorPipeline {
    /// The vector layer's state: its tile blocks, written each frame through `account`'s buffer.
    pub(crate) fn new(account: munch_gpu::Account, queue: crate::upload::UploadQueue) -> Self {
        let capacity = 64;
        let (tiles_buffer, tiles) = tile_storage(&account, capacity);
        Self { tiles_buffer, tiles, capacity, account, queue }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        &mut self,
        scene: &Scene,
        cache: &mut VectorMeshCache,
        fade_in_secs: f32,
        // When set, the shader uses this colour for every fragment instead
        // of the baked vertex colour — the zoom/data-driven paint path.
        paint_override: Option<[f32; 4]>,
        // `(dash_len_px, gap_len_px)` for a dashed line layer; `None` = solid.
        dash: Option<(f32, f32)>,
        // Per-frame multiplier on baked line widths (zoom curve); 1.0 = baked.
        width_scale: f32,
        // 3D-terrain displacement for draping features onto the relief:
        // (meters_to_world·exaggeration, halo_uv). `zscale` is 0 when no
        // terrain is registered → the shader leaves z flat.
        terrain_zscale: f32,
        terrain_halo_uv: f32,
        // DEM cache for ancestor-walk draping: per tile we resolve the DEM
        // tile + sub-UV to sample (the tile itself or, at deep zoom, a cached
        // ancestor's matching quadrant). `None` ⇒ no terrain ⇒ lines stay flat.
        mut terrain: Option<&mut TerrainCache>,
    ) -> PreparedVector {
        let camera = scene.camera();
        let (vw, vh) = scene.viewport_px();
        // Relative-to-centre frame (see raster.rs): per-tile origins reach the
        // GPU as `(world - origin)` for full f32 precision at deep zoom.
        let origin = camera.center.to_world();
        let uniform = CameraUniform {
            view_proj: camera.view_projection_matrix_rtc(origin, (vw, vh)),
            params: [
                (256.0 * 2f64.powf(camera.zoom)) as f32,
                terrain_zscale,
                0.0, // spare (was the DEM-encoding tag; decode moved to ingest)
                terrain_halo_uv,
            ],
        };
        let camera_block = bytemuck::bytes_of(&uniform).to_vec();

        // Lines thin out at a grazing tilt; widen them with pitch so a draped
        // route/track stays legible in 3D. ×1 at pitch 0 (the 2D map is
        // untouched) → ×1.6 at the 60° max. Pairs with the bumped base widths
        // in `TurbomapScene`; both are tunable knobs for on-device feel.
        let pitch_boost = 1.0 + 0.6 * (camera.pitch_deg as f32 / 60.0).clamp(0.0, 1.0);
        let width_scale = width_scale * pitch_boost;

        // Collect tile IDs we'll actually draw, paired with their fade
        // alpha. The fade alpha is smoothstep'd against the tile's age so
        // freshly arrived tiles ramp up over `fade_in_secs`.
        //
        // When a visible child tile isn't loaded yet, we draw its
        // nearest cached ancestor instead — mirroring the raster
        // pipeline's pyramid fallback. The ancestor's mesh covers
        // the child's area (and its siblings'); deduping across
        // children of the same parent stops us drawing the ancestor
        // N times per frame. Ancestors render first so any child
        // that *is* loaded paints on top with its own fade-in.
        let mut to_draw: Vec<(PlacedTile, f32)> = Vec::new();
        let mut fallback_ancestors: std::collections::HashSet<PlacedTile> =
            std::collections::HashSet::new();
        for placed in scene.placed_tiles() {
            let PlacedTile { tile, world } = placed;
            if let Some(age) = cache.age_secs(tile) {
                let alpha = fade_alpha(age, fade_in_secs);
                to_draw.push((placed, alpha));
            } else if let Some(ancestor) = cache.nearest_ancestor(tile) {
                fallback_ancestors.insert(PlacedTile { tile: ancestor, world });
            }
        }
        // Drain the HashSet into a Vec, then sort `(z, x, y)`.
        // `HashSet::into_iter` is randomised per frame, so
        // without this sort multiple fallback ancestors would
        // draw in a different order every frame — overlapping
        // ancestor tiles would visibly "fight about who is on
        // top", which is the flicker the user reported.
        let mut ancestors: Vec<PlacedTile> = fallback_ancestors
            .into_iter()
            .filter(|a| cache.peek(a.tile).is_some())
            .collect();
        ancestors.sort_by_key(|a| (a.tile.z, a.world, a.tile.x, a.tile.y));
        let mut ordered: Vec<(PlacedTile, f32)> = ancestors.into_iter().map(|a| (a, 1.0)).collect();
        ordered.extend(to_draw);
        let to_draw = ordered;
        let draw_count = to_draw.len();

        // Pack per-tile uniforms into the shared buffer at aligned offsets.
        // Each tile's slot also carries the DEM source it drapes onto, resolved
        // here (needs `&mut` for the LRU/ancestor walk) and replayed in `draw`.
        let mut dem_sources: Vec<Option<TileId>> = Vec::with_capacity(draw_count);
        if draw_count > 0 {
            let (use_paint, paint) = match paint_override {
                Some(c) => (1.0f32, c),
                None => (0.0f32, [0.0; 4]),
            };
            let (dash_len, gap_len) = dash.unwrap_or((0.0, 0.0));
            let mut bytes = vec![0u8; draw_count * TILE_STRIDE];
            for (i, (placed, alpha)) in to_draw.iter().enumerate() {
                let tile = placed.tile;
                let nw = placed.north_west();
                let off = i * TILE_STRIDE;
                bytes[off..off + 4].copy_from_slice(&alpha.to_le_bytes());
                bytes[off + 4..off + 8].copy_from_slice(&use_paint.to_le_bytes());
                // dash_len / gap_len fill the 8..16 slot before paint_color.
                bytes[off + 8..off + 12].copy_from_slice(&dash_len.to_le_bytes());
                bytes[off + 12..off + 16].copy_from_slice(&gap_len.to_le_bytes());
                // paint_color vec4 at the 16-byte-aligned slot.
                for (k, comp) in paint.iter().enumerate() {
                    let c = off + 16 + k * 4;
                    bytes[c..c + 4].copy_from_slice(&comp.to_le_bytes());
                }
                // Tile placement: world origin + span for the tile-local
                // mesh ([0,1] across the tile). Subtract the camera-centre
                // origin in f64, then cast — so the GPU gets the small
                // relative offset, not the ~0.5 absolute coord. The span is
                // exactly representable either way.
                let span = 1.0f64 / (1u64 << tile.z) as f64;
                let ox = (nw.x - origin.x) as f32;
                let oy = (nw.y - origin.y) as f32;
                bytes[off + 32..off + 36].copy_from_slice(&ox.to_le_bytes());
                bytes[off + 36..off + 40].copy_from_slice(&oy.to_le_bytes());
                bytes[off + 40..off + 44].copy_from_slice(&(span as f32).to_le_bytes());
                // Per-frame line-width zoom multiplier (same for every tile of
                // this layer); 1.0 leaves baked widths untouched.
                bytes[off + 44..off + 48].copy_from_slice(&width_scale.to_le_bytes());
                // DEM draping sub-UV: the tile's own interior, or a cached
                // ancestor's matching quadrant (deep zoom), else the flat
                // placeholder UV. `dem_src` (the tile to bind) replays in `draw`.
                let (dem_src, dem_uv_origin, dem_uv_size) = match terrain.as_deref_mut() {
                    Some(t) => t.resolve_subuv(tile, terrain_halo_uv),
                    None => (None, [0.0, 0.0], 1.0),
                };
                bytes[off + 48..off + 52].copy_from_slice(&dem_uv_origin[0].to_le_bytes());
                bytes[off + 52..off + 56].copy_from_slice(&dem_uv_origin[1].to_le_bytes());
                bytes[off + 56..off + 60].copy_from_slice(&dem_uv_size.to_le_bytes());
                dem_sources.push(dem_src);
            }
            if draw_count > self.capacity {
                let mut capacity = self.capacity.max(1);
                while capacity < draw_count {
                    capacity *= 2;
                }
                (self.tiles_buffer, self.tiles) = tile_storage(&self.account, capacity);
                self.capacity = capacity;
            }
            self.queue.write_buffer(&self.tiles_buffer, 0, &bytes);
        }

        // Each drawn tile's mesh and DEM as Run memory, held by the frame from here; a tile with no geometry draws
        // nothing (its slot stays, so the slots keep lining up with the blocks written above).
        let mut draws = Vec::with_capacity(draw_count);
        for (i, (tile, _)) in to_draw.iter().enumerate() {
            let entry = cache.get(tile.tile).unwrap_or_else(|| panic!("vector tile {tile:?} was resolved this frame and nothing evicts while a frame is prepared"));
            if entry.index_count == 0 {
                continue;
            }
            let (vertices, indices, index_count) = (entry.vertices.clone(), entry.indices.clone(), entry.index_count);
            let dem = match (dem_sources.get(i).copied().flatten(), terrain.as_deref_mut()) {
                (Some(src), Some(t)) => t.get_entry(src).map(|e| e.memory.clone()),
                _ => None,
            };
            draws.push(VectorDraw { slot: i as u32, vertices, indices, index_count, dem });
        }
        PreparedVector { camera: camera_block, tiles: self.tiles.clone(), draws }
    }

}

/// Smoothstep ramp `[0, fade_in_secs)` → `[0, 1)`; `>= fade_in_secs` ⇒ 1.
/// `fade_in_secs == 0` disables fading (everything full alpha).
pub(crate) fn fade_alpha(age_secs: f32, fade_in_secs: f32) -> f32 {
    if fade_in_secs <= 0.0 || age_secs >= fade_in_secs {
        return 1.0;
    }
    let t = (age_secs / fade_in_secs).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    //! Value boundary: the fade_alpha curve drives the per-tile uniform.
    //! Hosts care that (a) tiles ramp from 0 → 1, (b) the curve is
    //! monotone, (c) `fade_in_secs == 0` is an instant-show no-op.
    use super::fade_alpha;

    #[test]
    fn fade_alpha_starts_at_zero_and_ends_at_one() {
        assert!((fade_alpha(0.0, 0.2) - 0.0).abs() < 1e-6);
        assert!((fade_alpha(0.2, 0.2) - 1.0).abs() < 1e-6);
        assert!((fade_alpha(1.0, 0.2) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn fade_alpha_is_monotone_over_the_fade_window() {
        let dur = 0.3;
        let mut last = -1.0;
        for i in 0..=30 {
            let t = i as f32 / 30.0 * dur;
            let a = fade_alpha(t, dur);
            assert!(a >= last, "non-monotone at t={t}: {a} < {last}");
            last = a;
        }
    }

    #[test]
    fn fade_alpha_disabled_when_duration_is_zero_or_negative() {
        assert_eq!(fade_alpha(0.0, 0.0), 1.0);
        assert_eq!(fade_alpha(0.5, -1.0), 1.0);
    }
}
