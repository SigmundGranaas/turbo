//! Analytic atmosphere sky: its uniform block. The sky is drawn by Run
//! (`run_passes`, the shader `sky_shader.wgsl`) as one full-screen triangle
//! at the start of the frame, before the frame pass, so the terrain (and
//! everything else) paints over it.
//! The sky is therefore visible only where no geometry covers the
//! screen — the horizon band that appears as the map tilts. Colour comes
//! from [`crate::sun::atmosphere`], the same time-of-day palette the
//! terrain shading and aerial-perspective haze use.

use bytemuck::{Pod, Zeroable};

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub(crate) struct SkyGlobals {
    /// Inverse RTC view-projection — reconstructs world-space ray dirs.
    pub inv_view_proj: [[f32; 4]; 4],
    pub sun_dir: [f32; 3],
    pub sun_intensity: f32,
    pub zenith_color: [f32; 3],
    pub _p0: f32,
    pub horizon_color: [f32; 3],
    pub _p1: f32,
    pub sun_color: [f32; 3],
    pub _p2: f32,
}
