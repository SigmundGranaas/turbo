//! Hillshade pipeline. One textured quad per visible DEM tile; the
//! fragment shader computes slope + aspect from the gradient of the
//! decoded elevation field and shades accordingly.


use bytemuck::{Pod, Zeroable};

use crate::{scene::Scene, style::HillshadeStyle};

use super::{terrain::TerrainCache, vector::fade_alpha};

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct CameraUniform {
    /// World → clip-space 4×4 view-projection from
    /// `Camera::view_projection_matrix`. See `shader.wgsl` for the
    /// rationale; same uniform shape as raster + vector.
    view_proj: [[f32; 4]; 4],
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Globals {
    sun_dir: [f32; 3],
    exaggeration: f32,
    shadow_color: [f32; 4],
    highlight_color: [f32; 4],
    opacity: f32,
    /// Spare slot (held the DEM-encoding tag until plan D3 moved the decode
    /// to ingest; kept so the std140 layout is untouched).
    _pad0: u32,
    /// Fractional UV inset on each side that maps to the halo ring of
    /// the DEM texture. When the source serves a 258×258 PNG with
    /// 1 px halo, the displayed 256×256 of geography corresponds to
    /// texture UV [1/258, 257/258]. `halo_uv = 1/258`. Default 0
    /// (no halo).
    halo_uv: f32,
    /// Metres-per-world-unit conversion. `1 / (256 * cos(lat) *
    /// circumference)` for Mercator. The vertex shader multiplies
    /// this by the sampled elevation to get world-space z.
    meters_to_world: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Instance {
    world_origin: [f32; 2],
    world_size: f32,
    /// Per-tile alpha for fade-in. Each tile fades independently from
    /// its own ingest age — late-arriving tiles ease in over their
    /// own `fade_in_secs`, not a global layer timer.
    alpha: f32,
}

/// Output of [`HillshadePipeline::prepare`]: what Run's hillshade pass draws: the camera and globals blocks, the
/// tiles' placements (written to `tiles` for this frame) and each tile's DEM, a call each. No DEM, nothing drawn.
pub(crate) struct PreparedHillshade {
    pub(crate) camera: Vec<u8>,
    pub(crate) globals: Vec<u8>,
    pub(crate) tiles: munch_passes::run::Memory,
    pub(crate) dems: Vec<munch_passes::run::Memory>,
}

pub(crate) struct HillshadePipeline {
    /// The frame's tile placements: written each frame, read by Run's hillshade program.
    instance_buffer: wgpu::Buffer,
    instances: munch_passes::run::Memory,
    instance_capacity: u64,
    /// DEM tile halo in source pixels. Used to compute `halo_uv` so
    /// the vertex shader can map the displayed 256² geography to the
    /// interior of the (256 + 2*halo)² texture, leaving the halo
    /// ring available for gradient sampling without ClampToEdge
    /// seams.
    halo_px: u32,
    account: munch_gpu::Account,
    queue: crate::upload::UploadQueue,
}

/// A storage buffer for `capacity` tile placements, made through `account`, and the same as Run memory.
fn instance_storage(account: &munch_gpu::Account, capacity: u64) -> (wgpu::Buffer, munch_passes::run::Memory) {
    let owned = account.buffer(&wgpu::BufferDescriptor {
        label: Some("turbomap-hillshade-tiles"),
        size: capacity * std::mem::size_of::<Instance>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    (wgpu::Buffer::clone(&owned), munch_passes::run::Memory::buffer(owned))
}

impl HillshadePipeline {
    /// The hillshade layer's state: its tile placements, written each frame through `account`'s buffer.
    pub(crate) fn new(account: munch_gpu::Account, queue: crate::upload::UploadQueue, halo_px: u32) -> Self {
        let instance_capacity = 256u64;
        let (instance_buffer, instances) = instance_storage(&account, instance_capacity);
        Self { instance_buffer, instances, instance_capacity, halo_px, account, queue }
    }

    pub(crate) fn prepare(
        &mut self,
        scene: &Scene,
        terrain: &mut TerrainCache,
        style: HillshadeStyle,
        fade_in_secs: f32,
        meters_to_world: f32,
    ) -> PreparedHillshade {
        let camera = scene.camera();
        let (vw, vh) = scene.viewport_px();
        // Relative-to-centre frame (see raster.rs): tile world coords reach the
        // GPU as `(world - origin)` for full f32 precision at deep zoom.
        let origin = camera.center.to_world();

        // Upload camera + globals.
        let camera_block = bytemuck::bytes_of(&CameraUniform {
            view_proj: camera.view_projection_matrix_rtc(origin, (vw, vh)),
        })
        .to_vec();
        // Halo UV is `halo / (256 + 2*halo)` — the fraction of texture
        // width that the halo ring occupies on each side. The vertex
        // shader interpolates the displayed quad's UV in
        // `[halo_uv, 1 - halo_uv]`, so corner samples land on the
        // first non-halo texel and the gradient kernel can step into
        // the halo without ClampToEdge.
        let halo_uv = if self.halo_px == 0 {
            0.0
        } else {
            self.halo_px as f32 / (256.0 + 2.0 * self.halo_px as f32)
        };
        let globals_block = bytemuck::bytes_of(&Globals {
                sun_dir: sun_direction(style.sun_azimuth_deg, style.sun_altitude_deg),
                exaggeration: style.exaggeration,
                shadow_color: linearise(style.shadow_color),
                highlight_color: linearise(style.highlight_color),
                opacity: style.opacity,
                _pad0: 0,
                halo_uv,
                meters_to_world,
            })
        .to_vec();

        // One draw per visible tile (no ancestor-fallback for DEM yet —
        // missing tiles are just skipped). Build instance buffer flat.
        // Per-tile alpha is a smoothstep from the tile's own ingest age
        // so late arrivals fade in independently rather than snapping.
        let mut instances: Vec<Instance> = Vec::new();
        let mut dems: Vec<munch_passes::run::Memory> = Vec::new();
        for placed in scene.placed_tiles() {
            let tile = placed.tile;
            if let Some(age) = terrain.age_secs(tile) {
                let dem = terrain
                    .get_entry(tile)
                    .unwrap_or_else(|| panic!("DEM tile {tile:?} has an age, so it is resident"))
                    .memory
                    .clone();
                let nw = placed.north_west();
                let world_size = 1.0 / (1u64 << tile.z) as f32;
                instances.push(Instance {
                    world_origin: [(nw.x - origin.x) as f32, (nw.y - origin.y) as f32],
                    world_size,
                    alpha: fade_alpha(age, fade_in_secs),
                });
                dems.push(dem);
            }
        }

        if instances.is_empty() {
            // Nothing to draw — the Map-level frame clear replaces the
            // old clear-only pass.
            return PreparedHillshade { camera: camera_block, globals: globals_block, tiles: self.instances.clone(), dems };
        }

        if (instances.len() as u64) > self.instance_capacity {
            let mut new_cap = self.instance_capacity.max(1);
            while new_cap < instances.len() as u64 {
                new_cap *= 2;
            }
            (self.instance_buffer, self.instances) = instance_storage(&self.account, new_cap);
            self.instance_capacity = new_cap;
        }
        self.queue
            .write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(&instances));

        PreparedHillshade { camera: camera_block, globals: globals_block, tiles: self.instances.clone(), dems }
    }

}

/// Convert (azimuth, altitude) in degrees to a unit-vector sun direction
/// in shader space. Azimuth 0° is north (-y in world space); altitude 90°
/// is straight up. We compose the standard map-cartography convention.
fn sun_direction(azimuth_deg: f32, altitude_deg: f32) -> [f32; 3] {
    let az = azimuth_deg.to_radians();
    let al = altitude_deg.to_radians();
    let cos_al = al.cos();
    [cos_al * az.sin(), -cos_al * az.cos(), al.sin()]
}

fn linearise(c: crate::style::Color) -> [f32; 4] {
    fn to_linear(u: u8) -> f32 {
        let s = u as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    [
        to_linear(c.r),
        to_linear(c.g),
        to_linear(c.b),
        c.a as f32 / 255.0,
    ]
}

#[cfg(test)]
mod tests {
    //! Value boundary: a host configures sun direction in degrees and
    //! expects the shader to receive a unit-vector pointing in the
    //! conventional direction.
    use super::*;

    fn approx_vec3(a: [f32; 3], b: [f32; 3], eps: f32) -> bool {
        (a[0] - b[0]).abs() < eps && (a[1] - b[1]).abs() < eps && (a[2] - b[2]).abs() < eps
    }

    #[test]
    fn sun_directly_overhead_points_straight_up() {
        let v = sun_direction(0.0, 90.0);
        assert!(approx_vec3(v, [0.0, 0.0, 1.0], 1e-6), "got {v:?}");
    }

    #[test]
    fn sun_in_the_north_at_horizon_points_minus_y() {
        let v = sun_direction(0.0, 0.0);
        assert!(approx_vec3(v, [0.0, -1.0, 0.0], 1e-6), "got {v:?}");
    }

    #[test]
    fn sun_in_the_east_at_horizon_points_plus_x() {
        let v = sun_direction(90.0, 0.0);
        assert!(approx_vec3(v, [1.0, 0.0, 0.0], 1e-6), "got {v:?}");
    }
}
