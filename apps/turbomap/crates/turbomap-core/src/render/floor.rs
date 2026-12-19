//! Ground "floor" backstop: its uniform block. Drawn by Run (`run_passes`,
//! the shader `floor_shader.wgsl`) as a full-screen pass (after the sky, before the terrain) that ray-casts each
//! pixel onto a virtual ground plane just below sea level and fills it with a
//! neutral sea-grey. Where terrain tiles haven't streamed in yet — or a
//! mixed-LOD seam gapes — the hole shows the floor instead of see-through
//! sky/clear. It writes depth, so real terrain (which sits higher) overdraws it
//! wherever it exists. See `floor_shader.wgsl`.

use bytemuck::{Pod, Zeroable};

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub(crate) struct FloorGlobals {
    /// RTC view-projection (origin = camera centre).
    pub view_proj: [[f32; 4]; 4],
    /// Inverse of `view_proj` — reconstructs world-space ray dirs per pixel.
    pub inv_view_proj: [[f32; 4]; 4],
    /// Fill colour (linear RGBA).
    pub color: [f32; 4],
    /// Plane height in world-z (slightly below sea level).
    pub floor_z: f32,
    /// Earth-curvature drop coefficient (π·cos³φ) — matches the terrain shader.
    pub curvature_coeff: f32,
    /// 0 = don't draw (flat 2D map); 1 = draw.
    pub enabled: f32,
    pub _pad: f32,
}
