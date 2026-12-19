//! Custom render layers — host-supplied contributions to the frame graph
//! (plan slice D4, architecture §III.3).
//!
//! A custom layer is exactly a registered [`CustomLayer`] bound to a
//! declared phase: write-once Rust + WGSL, portable across every host
//! (desktop, Android, web) because it lives below the platform boundary.
//! It hands Run (munch) its draw programs once and draws them into the
//! frame's ground (`CustomDraw`), as an ordinary named graph node
//! (`custom:<id>`), so it shows up in the per-pass report and can be
//! masked off for isolation like any built-in pass. The engine binds scene
//! `Layer::Custom { id, kind }` declarations to registered factories by
//! `kind`; the `Map` API below is the direct (non-IR) route.


/// What a custom layer's draw programs are made for: they draw into `color_format` at `sample_count` samples and —
/// for a `Ground` layer — test and write `depth_format`. A program's manifest names these; it blends `over`
/// (premultiplied colour laid over what is beneath).
pub struct CustomLayerInit {
    /// The format of the frame's colour.
    pub color_format: wgpu::TextureFormat,
    /// The format of the frame's depth.
    pub depth_format: wgpu::TextureFormat,
    /// Samples a pixel the frame is drawn at.
    pub sample_count: u32,
}

/// Per-frame context handed to [`CustomLayer::prepare`]. Everything is in
/// the frame's relative-to-centre (RTC) world frame: `view_proj` maps
/// `(world - origin, z)` to clip space, exactly like the built-in ground
/// pipelines, so custom geometry stays f32-precise at deep zoom.
pub struct CustomFrameCtx {
    /// RTC view-projection matrix (column-major, `Camera` convention).
    pub view_proj: [[f32; 4]; 4],
    /// Absolute world-xy of the RTC origin (the camera centre).
    pub origin: (f64, f64),
    pub viewport_px: (u32, u32),
    /// Screen pixels per world unit at the current zoom.
    pub pixels_per_world_unit: f64,
    pub zoom: f64,
    pub pitch_deg: f64,
    pub bearing_deg: f64,
    /// Seconds since renderer start (or the test override —
    /// `Map::set_time_override` pins it for deterministic goldens).
    /// Drives animation.
    pub time_s: f32,
}

/// Which of the shared MSAA pass's phases the contribution joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomPhase {
    /// With the ground layers (tile stack order applies; depth attachment
    /// available, so geometry can sit in the 3D scene).
    Ground,
    /// Above the ground and route tubes, below icons/text/markers.
    Overlay,
}

/// `Send` where threads exist. wgpu's WebGPU backend types are not `Send`
/// (wasm is single-threaded), so the bound would make every custom layer
/// unimplementable on web — the exact platform D4's portability gate names.
/// Same conditional-bound pattern wgpu itself uses (`WasmNotSend`).
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send> MaybeSend for T {}
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T> MaybeSend for T {}

/// A host-supplied render contribution, drawn by Run: it hands its draw programs once (`programs`), prepares each
/// frame on the CPU (`prepare`, mutable) and draws its programs into the frame's ground (`draw`, immutable — the
/// prepared state must be self-contained by then).
pub trait CustomLayer: MaybeSend {
    /// The phase this layer's draw joins. Declared once — sampled at every
    /// frame's registration, but expected to be constant.
    fn phase(&self) -> CustomPhase {
        CustomPhase::Overlay
    }

    /// The draw programs it draws with, made for `init`: numbered from 0 in the order given, as
    /// [`CustomDraw::draw`] names them.
    fn programs(&self, init: &CustomLayerInit) -> Vec<vermeer_passes::program::DrawProgram>;

    /// Per-frame CPU work: what its draws will carry, animation state.
    fn prepare(&mut self, ctx: &CustomFrameCtx);

    /// Draw its programs into the frame's ground: a ground layer in the tile stack's order on the frame's depth, an
    /// overlay layer after the ground, below icons, text and markers.
    fn draw(&self, frame: &mut CustomDraw<'_>) -> Result<(), crate::error::RenderError>;
}

pub use super::run_passes::CustomDraw;
/// What a custom layer's programs and draws are made of (Run, munch's `vermeer-passes`).
pub use vermeer_passes::program::DrawProgram;
pub use vermeer_passes::run::{Bind, DrawCall};

impl CustomLayerInit {
    /// **A draw program's manifest for this frame**: `vertex` and `fragment` entry points, drawing into the frame's
    /// colour at its samples, premultiplied `over` what is beneath, on the frame's depth: with `ground`, testing and
    /// writing it (less or equal), as the built-in ground layers do; else passing it always and leaving it.
    pub fn draw_manifest(&self, name: &str, vertex: &str, fragment: &str, ground: bool) -> String {
        let target = super::run_passes::manifest_format(self.color_format).unwrap_or_else(|e| panic!("{e}"));
        // The frame's depth is on every draw of its colour (one render pass): an overlay passes it always and leaves it.
        let depth = if ground {
            r#","depth":"depth32float","depth_compare":"less_equal","depth_write":true"#
        } else {
            r#","depth":"depth32float","depth_compare":"always","depth_write":false"#
        };
        format!(
            r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{},"blend":"over"{depth}}}"#,
            self.sample_count
        )
    }
}
