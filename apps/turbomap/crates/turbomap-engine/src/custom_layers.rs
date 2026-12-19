//! Built-in custom layers (plan D4).
//!
//! The demo/diagnostic `flow-field` kind: an animated, world-anchored field
//! of tapered streaks whose direction comes from a procedural hash of the
//! ABSOLUTE world cell (so arrows stay pinned to the ground through pans and
//! zooms) and whose sway animates with the frame clock. Everything is
//! GPU-procedural — `prepare` makes one uniform block, the vertex shader
//! synthesises every streak from its instance index — so the layer is a
//! faithful minimal template for real custom layers: one Rust impl + one
//! WGSL file, portable to every host (plan gate: desktop + web from the
//! same code).

use turbomap_core::render::custom::{Bind, CustomDraw, DrawCall, DrawProgram};
use turbomap_core::{CustomFrameCtx, CustomLayer, CustomLayerInit, CustomPhase};

/// On-screen spacing between streaks, in logical pixels.
const CELL_PX: f64 = 48.0;
/// Grid dimension cap per axis (64² streaks max — a bounded, trivial draw).
const MAX_GRID: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniform {
    view_proj: [[f32; 4]; 4],
    /// xy = RTC world position of the grid's first cell centre;
    /// z = world cell size; w = time (s).
    grid: [f32; 4],
    /// x,y = grid dims (as f32); z,w = absolute cell index of the first
    /// cell (as f32 — the world-stable hash seed).
    dims: [f32; 4],
    /// Streak colour (premultipliable straight alpha).
    color: [f32; 4],
}

pub struct FlowFieldLayer {
    /// This frame's block, as its program reads it.
    block: Uniform,
    instances: u32,
}

impl FlowFieldLayer {
    pub fn new(_init: &CustomLayerInit) -> Self {
        Self { block: bytemuck::Zeroable::zeroed(), instances: 0 }
    }
}

impl CustomLayer for FlowFieldLayer {
    fn phase(&self) -> CustomPhase {
        CustomPhase::Overlay
    }

    fn programs(&self, init: &CustomLayerInit) -> Vec<DrawProgram> {
        let manifest = init.draw_manifest("flow-field", "vs_main", "fs_main", false);
        vec![DrawProgram::new(include_str!("flow_field.wgsl"), &manifest).unwrap_or_else(|e| panic!("the flow-field program: {e}"))]
    }

    fn prepare(&mut self, ctx: &CustomFrameCtx) {
        // World cell size that reads as ~CELL_PX on screen; the grid covers
        // the viewport with margin (pitch pulls in far ground, so overshoot).
        let cell = CELL_PX / ctx.pixels_per_world_unit.max(1e-9);
        let (vw, vh) = ctx.viewport_px;
        let span_px = (vw.max(vh) as f64) * 1.6;
        let n = ((span_px / CELL_PX).ceil() as u32 + 2).min(MAX_GRID);
        // Snap the grid to the ABSOLUTE world cell lattice so streaks are
        // pinned to the ground: the first cell's index seeds the hash, and
        // its RTC offset places it — full precision because the subtraction
        // happens in f64 before the cast.
        let half = 0.5 * n as f64 * cell;
        let first_cell_x = ((ctx.origin.0 - half) / cell).floor();
        let first_cell_y = ((ctx.origin.1 - half) / cell).floor();
        let rtc_x = (first_cell_x * cell + 0.5 * cell) - ctx.origin.0;
        let rtc_y = (first_cell_y * cell + 0.5 * cell) - ctx.origin.1;
        self.instances = n * n;
        let u = Uniform {
            view_proj: ctx.view_proj,
            grid: [rtc_x as f32, rtc_y as f32, cell as f32, ctx.time_s],
            // Hash seeds wrap at 2^20 cells — f32-exact and world-stable
            // within any real viewing session.
            dims: [
                n as f32,
                n as f32,
                (first_cell_x.rem_euclid(1_048_576.0)) as f32,
                (first_cell_y.rem_euclid(1_048_576.0)) as f32,
            ],
            // A readable teal, translucent so the basemap shows through.
            color: [0.05, 0.45, 0.5, 0.55],
        };
        self.block = u;
    }

    fn draw(&self, frame: &mut CustomDraw<'_>) -> Result<(), turbomap_core::error::RenderError> {
        if self.instances == 0 {
            return Ok(());
        }
        // 6 vertices per streak (two triangles), synthesised in the shader.
        let calls = vec![DrawCall { vertices: 6, instances: self.instances, first_vertex: 0 }];
        frame.draw(0, vec![(0, Bind::Uniform(bytemuck::bytes_of(&self.block).to_vec()))], calls)
    }
}
