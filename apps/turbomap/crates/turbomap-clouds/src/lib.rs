//! Procedural cloud overlay for the turbomap wgpu engine.
//!
//! Turns a low-resolution "blocky" radar grid (precipitation + cloud
//! coverage — see [`data`]) into a soft, volumetric-looking cloud layer
//! rendered entirely on the GPU in a fragment pass. Darker cloud =
//! heavier rain. Two timesteps are crossfaded so a time slider can scrub
//! smoothly forward and backward while procedural detail keeps drifting.
//!
//! The public surface is [`CloudScene`]: create it once, [`upload`] radar
//! frames into its two slots, make its [`programs`] into a Run (munch's
//! `vermeer-passes`), then draw it into a Run frame with the desired time /
//! crossfade: [`overlay`] over the live map, or [`picture`] for the demo's
//! diagnostic look. Fullscreen draws with no depth, so it lays over any frame.
//!
//! [`upload`]: CloudScene::upload
//! [`programs`]: CloudScene::programs
//! [`overlay`]: CloudScene::overlay
//! [`picture`]: CloudScene::picture

use bytemuck::{Pod, Zeroable};

/// Where this crate's texture writes go. A `wgpu::Queue` takes
/// them directly; an embedding renderer can instead record them and flush
/// them through its host's uploader (turbomap-core's `UploadQueue`
/// implements this), so the clouds' writes land in the same ordered log as
/// every other pass's.
pub trait QueueWrites {
    fn write_texture(
        &self,
        dst: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    );
}

/// Hosts share their queue; the clouds take a shared one as it is.
impl QueueWrites for std::sync::Arc<wgpu::Queue> {
    fn write_texture(
        &self,
        dst: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) {
        wgpu::Queue::write_texture(self, dst, data, layout, size);
    }
}

impl QueueWrites for wgpu::Queue {
    fn write_texture(
        &self,
        dst: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) {
        wgpu::Queue::write_texture(self, dst, data, layout, size);
    }
}

pub mod data;
pub mod metrics;
pub mod noise3d;

pub use data::{Cell, RadarFrame, SyntheticStorm};

/// Which quantity the shader writes out, for diagnostics. [`DebugView::Final`]
/// is the real overlay; every other variant isolates one internal stage of
/// the pipeline as an opaque greyscale (or colour) image, so the look can be
/// decomposed and measured. Mirrors the `debug_view` switch in `clouds.wgsl`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DebugView {
    /// The production premultiplied-alpha composite.
    Final,
    /// De-blocked radar precipitation channel (drives darkness).
    RadarPrecip,
    /// De-blocked radar coverage channel (drives where cloud exists).
    RadarCoverage,
    /// Raw domain-warped fractal cloud field, before thresholding.
    CloudField,
    /// Density after the coverage-driven threshold (the silhouette).
    Density,
    /// Relief lighting term (sun slope + self-shadow + rim), normalised.
    Light,
    /// Final composited opacity.
    Alpha,
    /// Unlit rain-coloured albedo (precip → darkness), before lighting.
    Albedo,
    /// Diagnostic: the per-pixel parallax shift (R=x, G=y, grey=zero).
    Parallax,
}

impl DebugView {
    /// All views in pipeline order — handy for a decomposition montage.
    pub const ALL: [DebugView; 8] = [
        DebugView::Final,
        DebugView::RadarPrecip,
        DebugView::RadarCoverage,
        DebugView::CloudField,
        DebugView::Density,
        DebugView::Light,
        DebugView::Alpha,
        DebugView::Albedo,
    ];

    /// The `debug_view` code passed to the shader.
    pub fn code(self) -> u32 {
        match self {
            DebugView::Final => 0,
            DebugView::RadarPrecip => 1,
            DebugView::RadarCoverage => 2,
            DebugView::CloudField => 3,
            DebugView::Density => 4,
            DebugView::Light => 5,
            DebugView::Alpha => 6,
            DebugView::Albedo => 7,
            DebugView::Parallax => 8,
        }
    }

    /// Short human label for montage captions / logs.
    pub fn label(self) -> &'static str {
        match self {
            DebugView::Final => "final",
            DebugView::RadarPrecip => "radar precip",
            DebugView::RadarCoverage => "radar coverage",
            DebugView::CloudField => "cloud field",
            DebugView::Density => "density",
            DebugView::Light => "light",
            DebugView::Alpha => "alpha",
            DebugView::Albedo => "albedo",
            DebugView::Parallax => "parallax",
        }
    }
}

/// GPU-side per-frame parameters, mirrored exactly by the `Uniforms`
/// block in `clouds.wgsl`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct Uniforms {
    resolution: [f32; 2],
    time: f32,
    blend: f32,
    wind: [f32; 2],
    sun_dir: [f32; 2],
    map_scale: f32,
    erosion: f32,
    softness: f32,
    intensity: f32,
    parallax: f32,
    sun_elevation: f32,
    extinction: f32,
    light_extinction: f32,
    debug_view: u32,
    use_ray: u32,
    cloud_alt_base: f32,
    cloud_alt_top: f32,
    inv_view_proj: [[f32; 4]; 4],
    world_to_field: [f32; 2],
    fuv_origin: [f32; 2],
    fuv_dx: [f32; 2],
    fuv_dy: [f32; 2],
}

/// Tunable look of the cloud overlay for one rendered frame.
#[derive(Copy, Clone, Debug)]
pub struct CloudParams {
    /// Target size in pixels.
    pub resolution: [f32; 2],
    /// Animation clock in seconds — drives cloud drift and "boil".
    pub time: f32,
    /// Crossfade between the two uploaded radar frames, `0` = slot A,
    /// `1` = slot B.
    pub blend: f32,
    /// Wind vector (screen-space-ish); sets drift direction/speed.
    pub wind: [f32; 2],
    /// 2D sun azimuth used for fake self-shadowing and lighting.
    pub sun_dir: [f32; 2],
    /// Cloud feature frequency relative to the screen. Higher = smaller,
    /// more numerous puffs.
    pub map_scale: f32,
    /// Strength of high-frequency edge erosion (wispy cloud edges).
    pub erosion: f32,
    /// Width of the soft alpha edge.
    pub softness: f32,
    /// Overall opacity of the overlay.
    pub intensity: f32,
    /// View parallax through the cloud layer, from the map camera's pitch.
    /// `0` = straight-down (the cloud field renders flat, top-down); higher
    /// = the view ray rakes through the slab and reveals the puff *sides*
    /// (real 3D when the map is tilted). Roughly `tan(pitch) · layer_depth`.
    pub parallax: f32,
    /// Sun elevation above the horizon, `0` = grazing (long shadows), `1` =
    /// overhead (flat). Low values give the strongest 3D relief from above.
    pub sun_elevation: f32,
    /// View-ray extinction coefficient — how fast the cloud becomes opaque
    /// (edge crispness vs. translucency).
    pub extinction: f32,
    /// Light-ray extinction — strength of the self-shadowing toward the sun.
    pub light_extinction: f32,
    /// When `true`, reconstruct the real per-pixel camera ray from
    /// [`Self::inv_view_proj`] and shift the cloud field by the ground↔
    /// cloud-altitude parallax — so a *pitched* map reveals the puff sides
    /// (true 3D). When `false`, the flat top-down path is used (with the
    /// [`Self::parallax`] uniform fallback). Set by the map from its camera.
    pub use_camera_ray: bool,
    /// Inverse view-projection (clip → world), column-major. Lets the shader
    /// turn each screen pixel back into a world-space ray.
    pub inv_view_proj: [[f32; 4]; 4],
    /// Cloud layer bottom / top altitude in world units (same frame as
    /// `inv_view_proj`). The slab the ray is intersected against.
    pub cloud_alt_base: f32,
    /// Cloud layer top altitude in world units.
    pub cloud_alt_top: f32,
    /// World (mercator) → field-uv scale, per axis (`= 1/radar_span`). Converts
    /// the camera-ray's world-space parallax offset into a field-uv shift so a
    /// pitched map rakes through the (world-locked) cloud volume.
    pub world_to_field: [f32; 2],
    /// Diagnostic output selector. [`DebugView::Final`] renders the real
    /// overlay; other variants emit an internal pipeline stage so it can be
    /// inspected and measured. Always [`DebugView::Final`] in production.
    pub debug_view: DebugView,
    /// Screen-uv → field-uv affine that world-locks the cloud field:
    /// `field_uv = origin + uv.x·dx + uv.y·dy`. Identity
    /// (`[0,0] / [1,0] / [0,1]`) leaves the field screen-locked (offscreen /
    /// golden); the live map fills it from its camera + the radar's geo box so
    /// the clouds pan and zoom with the terrain. See [`field_uv`] in the shader.
    pub field_uv_origin: [f32; 2],
    pub field_uv_dx: [f32; 2],
    pub field_uv_dy: [f32; 2],
}

impl Default for CloudParams {
    fn default() -> Self {
        Self {
            resolution: [960.0, 640.0],
            time: 0.0,
            blend: 0.0,
            wind: [1.0, 0.25],
            sun_dir: [0.7, -0.5],
            map_scale: 8.0,
            erosion: 0.5,
            softness: 0.5,
            // Translucent overlay, not an opaque cover: you should see the map
            // (and terrain) through the weather. Was 1.0 (fully opaque) which
            // read as "clouds cover the whole screen" over real overcast data.
            // Slightly thinner veil so the shipped overlay reads as cloud, not a
            // flat white film over the map ("spilled milk").
            intensity: 0.50,
            parallax: 0.0,
            sun_elevation: 0.35,
            extinction: 15.0,
            // Stronger self-shadowing → thick cloud goes genuinely dark
            // underneath, so puffs read as 3D form instead of a uniform wash.
            light_extinction: 18.0,
            use_camera_ray: false,
            inv_view_proj: IDENTITY4,
            cloud_alt_base: 0.0,
            cloud_alt_top: 0.0,
            world_to_field: [0.0, 0.0],
            debug_view: DebugView::Final,
            // Identity affine → field_uv == screen uv (screen-locked default).
            field_uv_origin: [0.0, 0.0],
            field_uv_dx: [1.0, 0.0],
            field_uv_dy: [0.0, 1.0],
        }
    }
}

/// Column-major 4×4 identity, the no-op default for `inv_view_proj`.
const IDENTITY4: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

use vermeer_passes::plan::Res;
use vermeer_passes::program::DrawProgram;
use vermeer_passes::run::{Attach, Bind, DrawCall, Frame, Memory};
use vermeer_passes::Refused;

/// Side of the tileable noise volume, in texels.
const NOISE_N: u32 = 64;
/// A slice of the noise laid out in the atlas: the volume's slice with one texel round it from the slice's other
/// edges, so a filtered read anywhere in it wraps as the volume repeats (`clouds.wgsl`, `noise_at`).
const NOISE_TILE: u32 = NOISE_N + 2;
/// Slices a row of the atlas.
const NOISE_ROW: u32 = 8;

/// The program that marches the clouds into a target cleared for them, at one sample: the half-resolution buffer.
pub const MARCH: usize = 0;
/// The march laid over what is beneath, at the frame's samples: the full-resolution look.
pub const MARCH_OVER: usize = 1;
/// The half-resolution buffer filtered up and laid over what is beneath.
pub const UPSCALE: usize = 2;
/// The procedural backdrop the diagnostic pictures draw under the clouds.
pub const BASEMAP: usize = 3;

/// **The clouds as Run draws them**: the two radar frames crossfaded and the tileable noise, as memory, and the
/// programs that draw them.
pub struct CloudScene {
    /// The two radar slots, written by [`Self::upload`], and the same as Run reads them.
    radar_tex: [wgpu::Texture; 2],
    radar: [Memory; 2],
    /// The noise volume, its slices laid out in a 2-D atlas (`NOISE_TILE`).
    noise: Memory,
    data_w: u32,
    data_h: u32,
}

impl CloudScene {
    /// The scene for radar grids of `data_w` x `data_h`, its memory made through `account`: the two data textures
    /// are refilled per frame via [`CloudScene::upload`]; the noise is generated and written once here.
    pub fn new(account: &vermeer_gpu::Account, queue: &dyn QueueWrites, data_w: u32, data_h: u32) -> Self {
        let data = |label: &str| {
            let owned = account.texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: data_w, height: data_h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            (wgpu::Texture::clone(&owned), Memory::texture(owned))
        };
        let ((tex_a, a), (tex_b, b)) = (data("radar-a"), data("radar-b"));

        // Precomputed tileable 3D noise — sampled in the shader instead of computing analytic Perlin-Worley/Worley
        // per march step — laid out as padded slices of a 2-D atlas.
        let atlas = noise_atlas(&noise3d::generate(NOISE_N));
        let side = NOISE_TILE * NOISE_ROW;
        let noise = account.texture(&wgpu::TextureDescriptor {
            label: Some("turbomap-clouds-noise"),
            size: wgpu::Extent3d { width: side, height: side, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture: &noise, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            &atlas,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(side * 4), rows_per_image: Some(side) },
            wgpu::Extent3d { width: side, height: side, depth_or_array_layers: 1 },
        );
        Self { radar_tex: [tex_a, tex_b], radar: [a, b], noise: Memory::texture(noise), data_w, data_h }
    }

    /// **The scene's programs** for a frame drawn into `target` (its format) at `samples` a pixel, in the order of
    /// [`MARCH`], [`MARCH_OVER`], [`UPSCALE`], [`BASEMAP`]: a host makes them into its Run's and keeps where they start.
    pub fn programs(target: wgpu::TextureFormat, samples: u32) -> Result<Vec<DrawProgram>, Refused> {
        let name = vermeer_passes::program::target_name(target)
            .unwrap_or_else(|| panic!("the clouds draw into a format a draw program draws into, not {target:?}"));
        let manifest = |program: &str, samples: u32, over: bool| {
            let blend = if over { r#","blend":"over""# } else { "" };
            format!(r#"{{"name":"{program}","vertex":"vs","fragment":"fs","targets":["{name}"],"samples":{samples}{blend}}}"#)
        };
        // The march reads the noise atlas as `noise_atlas` lays it out: its layout, set before the source.
        let march = format!(
            "const NOISE_N: u32 = {NOISE_N}u;\nconst NOISE_TILE: u32 = {NOISE_TILE}u;\nconst NOISE_ROW: u32 = {NOISE_ROW}u;\n{}",
            include_str!("clouds.wgsl")
        );
        Ok(vec![
            DrawProgram::new(&march, &manifest("clouds-march", 1, false))?,
            DrawProgram::new(&march, &manifest("clouds-march-over", samples, true))?,
            DrawProgram::new(include_str!("upscale.wgsl"), &manifest("clouds-upscale", samples, true))?,
            DrawProgram::new(include_str!("basemap.wgsl"), &manifest("clouds-basemap", samples, false))?,
        ])
    }

    /// Upload a radar frame into slot `0` (A) or `1` (B). The frame's
    /// dimensions must match the scene's grid.
    pub fn upload(&self, queue: &dyn QueueWrites, slot: usize, frame: &RadarFrame) {
        assert_eq!(
            (frame.width, frame.height),
            (self.data_w, self.data_h),
            "radar frame dimensions must match the scene grid"
        );
        let tex = if slot == 0 { &self.radar_tex[0] } else { &self.radar_tex[1] };
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.to_rgba8(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.data_w * 4),
                rows_per_image: Some(self.data_h),
            },
            wgpu::Extent3d {
                width: self.data_w,
                height: self.data_h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// What the march reads: its block, the two radar frames and the noise.
    fn binds(&self, frame: &mut Frame, params: &CloudParams) -> Vec<(u32, Bind)> {
        let (a, b, noise) = (frame.import(self.radar[0].clone()), frame.import(self.radar[1].clone()), frame.import(self.noise.clone()));
        vec![(0, Bind::Uniform(bytemuck::bytes_of(&uniforms(params)).to_vec())), (1, Bind::Read(a)), (2, Bind::Read(b)), (4, Bind::Read(noise))]
    }

    /// **The diagnostic picture**: the backdrop, then the clouds over it at full resolution, drawn into `target`
    /// (cleared first); the programs start at `first`. The texture after it is returned.
    pub fn picture(&self, frame: &mut Frame, first: usize, target: Res, params: &CloudParams) -> Result<Res, Refused> {
        let backdrop = frame.after(target)?;
        frame.draw(first + BASEMAP, vec![Attach::Clear { to: backdrop, value: [0.16, 0.28, 0.42, 1.0] }], None, Vec::new(), triangle())?;
        let picture = frame.after(backdrop)?;
        let binds = self.binds(frame, params);
        frame.draw(first + MARCH_OVER, vec![Attach::Over { from: backdrop, to: picture }], None, binds, triangle())?;
        Ok(picture)
    }

    /// **The live overlay**: the clouds marched into a buffer `scale` times smaller each way (the march dominates the
    /// cost, ≈28×5 noise-textured samples per pixel, so quartering the pixels keeps it within budget on mobile and
    /// software GPUs while the bilinear upscale keeps the soft look), then filtered up and laid over `colour`, whose
    /// format is `format`; the programs start at `first`. The colour after it is returned.
    pub fn overlay(&self, frame: &mut Frame, first: usize, colour: Res, format: wgpu::TextureFormat, params: &CloudParams, scale: u32) -> Result<Res, Refused> {
        let scale = scale.max(1);
        let full_w = params.resolution[0].max(1.0) as u32;
        let full_h = params.resolution[1].max(1.0) as u32;
        // The march samples the field in uv space, so the block (its full-resolution `resolution` included) is the
        // full-resolution one: only the sampling density drops. The buffer is the target's format, so premultiplied
        // colour round-trips through it (alpha is linear both ways).
        let half = frame.texture(full_w.div_ceil(scale).max(1), full_h.div_ceil(scale).max(1), format);
        let binds = self.binds(frame, params);
        frame.draw(first + MARCH, vec![Attach::Clear { to: half, value: [0.0; 4] }], None, binds, triangle())?;
        let after = frame.after(colour)?;
        frame.draw(first + UPSCALE, vec![Attach::Over { from: colour, to: after }], None, vec![(0, Bind::Read(half))], triangle())?;
        Ok(after)
    }
}

/// A fullscreen triangle's one call.
fn triangle() -> Vec<DrawCall> {
    vec![DrawCall { vertices: 3, instances: 1, first_vertex: 0 }]
}

/// The block the march reads for `params`.
fn uniforms(params: &CloudParams) -> Uniforms {
    Uniforms {
        resolution: params.resolution,
        time: params.time,
        blend: params.blend.clamp(0.0, 1.0),
        wind: params.wind,
        sun_dir: params.sun_dir,
        map_scale: params.map_scale,
        erosion: params.erosion,
        softness: params.softness,
        intensity: params.intensity,
        parallax: params.parallax,
        sun_elevation: params.sun_elevation,
        extinction: params.extinction,
        light_extinction: params.light_extinction,
        debug_view: params.debug_view.code(),
        use_ray: params.use_camera_ray as u32,
        cloud_alt_base: params.cloud_alt_base,
        cloud_alt_top: params.cloud_alt_top,
        inv_view_proj: params.inv_view_proj,
        world_to_field: params.world_to_field,
        fuv_origin: params.field_uv_origin,
        fuv_dx: params.field_uv_dx,
        fuv_dy: params.field_uv_dy,
    }
}

/// The `NOISE_N`³ RGBA8 volume (x fastest, then y, then z) as the atlas the shader reads: slice z at tile
/// (z % NOISE_ROW, z / NOISE_ROW), each tile the slice with a one-texel border from its opposite edges.
fn noise_atlas(volume: &[u8]) -> Vec<u8> {
    let n = NOISE_N as usize;
    let (tile, row) = (NOISE_TILE as usize, NOISE_ROW as usize);
    let side = tile * row;
    let mut atlas = vec![0u8; side * side * 4];
    for z in 0..n {
        let (tx, ty) = ((z % row) * tile, (z / row) * tile);
        for j in 0..tile {
            let y = (j + n - 1) % n;
            for i in 0..tile {
                let x = (i + n - 1) % n;
                let from = ((z * n + y) * n + x) * 4;
                let to = ((ty + j) * side + tx + i) * 4;
                atlas[to..to + 4].copy_from_slice(&volume[from..from + 4]);
            }
        }
    }
    atlas
}

#[cfg(test)]
mod uniform_layout {
    use super::Uniforms;
    use std::mem::{offset_of, size_of};

    // The WGSL `Uniforms` struct (std140-like) places each field at these
    // byte offsets; the Rust mirror MUST match or writing one field corrupts
    // another on the GPU. Verified against clouds.wgsl.
    #[test]
    fn matches_wgsl_layout() {
        assert_eq!(size_of::<Uniforms>(), 176, "struct size");
        assert_eq!(offset_of!(Uniforms, map_scale), 32);
        assert_eq!(offset_of!(Uniforms, intensity), 44);
        assert_eq!(offset_of!(Uniforms, parallax), 48);
        assert_eq!(offset_of!(Uniforms, light_extinction), 60);
        assert_eq!(offset_of!(Uniforms, debug_view), 64);
        assert_eq!(offset_of!(Uniforms, use_ray), 68);
        assert_eq!(offset_of!(Uniforms, cloud_alt_base), 72);
        assert_eq!(offset_of!(Uniforms, cloud_alt_top), 76);
        // mat4x4<f32> requires 16-byte alignment in WGSL → offset 80.
        assert_eq!(offset_of!(Uniforms, inv_view_proj), 80);
        // vec2<f32>s (8-byte aligned) packed after the mat4 (ends at 144).
        assert_eq!(offset_of!(Uniforms, world_to_field), 144);
        assert_eq!(offset_of!(Uniforms, fuv_origin), 152);
        assert_eq!(offset_of!(Uniforms, fuv_dx), 160);
        assert_eq!(offset_of!(Uniforms, fuv_dy), 168);
    }
}

#[cfg(test)]
mod noise_layout {
    use super::{noise_atlas, NOISE_N, NOISE_ROW, NOISE_TILE};

    /// The atlas the march reads holds, at every texel of a slice's tile (its border included), the volume's texel
    /// one step in from it, wrapped: so a filtered read anywhere in a tile is the repeating volume's, with no seam where
    /// the noise tiles across the sky.
    #[test]
    fn every_tile_is_its_slice_with_a_wrapped_border() {
        let n = NOISE_N as usize;
        // A volume whose every texel names itself: x, y, z in three channels.
        let mut volume = vec![0u8; n * n * n * 4];
        for z in 0..n {
            for y in 0..n {
                for x in 0..n {
                    let i = ((z * n + y) * n + x) * 4;
                    volume[i..i + 4].copy_from_slice(&[x as u8, y as u8, z as u8, 255]);
                }
            }
        }
        let atlas = noise_atlas(&volume);
        let (tile, row) = (NOISE_TILE as usize, NOISE_ROW as usize);
        let side = tile * row;
        for z in 0..n {
            for j in 0..tile {
                for i in 0..tile {
                    let at = (((z / row) * tile + j) * side + (z % row) * tile + i) * 4;
                    let want = [((i + n - 1) % n) as u8, ((j + n - 1) % n) as u8, z as u8, 255];
                    assert_eq!(atlas[at..at + 4], want, "slice {z}, tile texel ({i}, {j})");
                }
            }
        }
    }
}
