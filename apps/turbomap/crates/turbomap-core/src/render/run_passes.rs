//! **The frame's passes on Run** (munch's `vermeer-passes`): the part of the frame that has moved off the hand-built
//! wgpu passes. So far the start of the frame: the multisampled colour target cleared to the frame's background, the
//! analytic sky drawn on it, and the sea-grey floor below the terrain (which clears the depth target and writes it),
//! before the frame pass draws over them. The rest moves pass by pass, the goldens
//! unchanged at each step, until every draw is one Run frame.
//!
//! A frame is declared each time and run as a made shape: the first frame of each shape (sky or no sky, a size of
//! target) makes it, later ones only run it.

use std::collections::HashMap;

use vermeer_passes::program::DrawProgram;
use vermeer_passes::run::{Attach, Bind, DrawCall, Frame, Made, Memory, Pool, Programs, Sent};

use super::ao::AoParams;
use super::floor::FloorGlobals;
use super::sky::SkyGlobals;
use crate::error::{MapError, RenderError};

/// The sky's draw program: its pipeline was `sky.rs`'s, its shader is the same.
const SKY: usize = 0;
/// The frame's background alone, on a frame with no sky: a triangle outside the target, so only the clear is seen.
const CLEAR: usize = 1;
/// The floor backstop: its pipeline was `floor.rs`'s, its shader is the same. Writes depth (less or equal).
const FLOOR: usize = 2;
/// The ambient-occlusion bake into its half-float field, from the shadow heights read by texel (`ao_shader.wgsl`).
const AO: usize = 3;
/// Hillshade: a call a tile, each reading its own DEM (`hillshade_run.wgsl`), premultiplied over what is beneath.
const HILLSHADE: usize = 4;
/// Raster: a call a (basemap texture, DEM tile) batch (`shader_run.wgsl`), displaced, lit and shadowed, premultiplied
/// over what is beneath, on the ground's depth rule.
const RASTER: usize = 5;
/// Vector: a call a tile (`vector_run.wgsl`), each reading its own vertices, index list and DEM, the tile's block by
/// the slot its first vertex carries; premultiplied over what is beneath.
const VECTOR: usize = 6;
/// Markers at their slot in the ground (a scene's circle layer): a call a range, six vertices a marker
/// (`marker_run.wgsl`), premultiplied over what is beneath.
const MARKERS: usize = 7;
/// Route tubes: an index range of the tubes' mesh (`route_run.wgsl`), back faces culled, on the ground's depth rule,
/// premultiplied over what is beneath.
const TUBES: usize = 8;

const CLEAR_WGSL: &str = "
@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> { return vec4<f32>(2.0, 2.0, 0.0, 1.0); }
@fragment
fn fs() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }";

/// How many made shapes are kept: a frame has three (sky and floor, sky alone, neither), each with a bake or not, each
/// again after a resize.
const SHAPES: usize = 12;

pub(crate) struct RunPasses {
    programs: Programs,
    pool: Pool,
    shapes: HashMap<u64, (Made, u64)>,
    frames: u64,
}

impl RunPasses {
    /// Run's programs for a frame of `format` (the surface's), drawn at `samples` a pixel, on `timeline`.
    pub(crate) fn new(timeline: &vermeer_gpu::Timeline, format: wgpu::TextureFormat, samples: u32) -> Result<Self, MapError> {
        let target = manifest_format(format)?;
        let program = |name: &str, wgsl: &str, vertex: &str, fragment: &str, depth: &str| {
            let manifest = format!(r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{samples}{depth}}}"#);
            DrawProgram::new(wgsl, &manifest).map_err(|e| MapError::Run(format!("the {name} program: {e}")))
        };
        let program_over = |name: &str, wgsl: &str, vertex: &str, fragment: &str| {
            let manifest = format!(r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{samples},"blend":"over"}}"#);
            DrawProgram::new(wgsl, &manifest).map_err(|e| MapError::Run(format!("the {name} program: {e}")))
        };
        let program_over_ground = |name: &str, wgsl: &str, vertex: &str, fragment: &str| {
            let manifest = format!(
                r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{samples},"blend":"over","depth":"depth32float","depth_compare":"less_equal","depth_write":true}}"#
            );
            DrawProgram::new(wgsl, &manifest).map_err(|e| MapError::Run(format!("the {name} program: {e}")))
        };
        // The ground's depth rule (`render::ground_depth_state`): less or equal, written.
        let ground = r#","depth":"depth32float","depth_compare":"less_equal","depth_write":true"#;
        let draws = vec![
            program("sky", include_str!("sky_shader.wgsl"), "vs_main", "fs_main", "")?,
            program("clear", CLEAR_WGSL, "vs", "fs", "")?,
            program("floor", include_str!("floor_shader.wgsl"), "vs_main", "fs_main", ground)?,
            DrawProgram::new(include_str!("ao_shader.wgsl"), r#"{"name":"ao","vertex":"vs_ao","fragment":"fs_ao","targets":["r16float"]}"#)
                .map_err(|e| MapError::Run(format!("the ao program: {e}")))?,
            program_over("hillshade", include_str!("hillshade_run.wgsl"), "vs_main", "fs_main")?,
            program_over_ground("raster", include_str!("shader_run.wgsl"), "vs_main", "fs_main")?,
            program_over("vector", include_str!("vector_run.wgsl"), "vs_main", "fs_main")?,
            program_over("markers", include_str!("marker_run.wgsl"), "vs_main", "fs_main")?,
            DrawProgram::new(
                include_str!("route_run.wgsl"),
                &format!(r#"{{"name":"tubes","vertex":"vs_main","fragment":"fs_main","targets":["{target}"],"samples":{samples},"blend":"over","cull":"back","front":"ccw","depth":"depth32float","depth_compare":"less_equal","depth_write":true}}"#),
            )
            .map_err(|e| MapError::Run(format!("the tubes program: {e}")))?,
        ];
        let programs = Programs::with_draws(timeline, Vec::new(), draws).map_err(|e| MapError::Run(e.to_string()))?;
        let pool = Pool::new(&programs);
        Ok(Self { programs, pool, shapes: HashMap::new(), frames: 0 })
    }

    /// **The frame's start, run now**: `colour` (the multisampled target) cleared to `clear`, the sky drawn on it when
    /// `sky` is given, and the floor when `floor` is, which clears `depth` (the multisampled depth target) and writes
    /// it. Submitted before the frame pass the host submits after, which draws over it. Answers whether it cleared
    /// `depth`: when it did not, the frame pass clears it itself.
    /// `ao`, when given, is the bake of the ambient-occlusion field (its memory) from the shadow heights (theirs), drawn
    /// first.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(&mut self, colour: &Memory, depth: &Memory, clear: wgpu::Color, sky: Option<&SkyGlobals>, floor: Option<&FloorGlobals>, ao: Option<(&Memory, &Memory, &AoParams)>) -> Result<bool, RenderError> {
        let mut frame = Frame::new(&self.programs);
        let mut wanted = Vec::with_capacity(3);
        if let Some((field, heights, params)) = ao {
            let field = frame.import(field.clone());
            let baked = frame.after(field).map_err(RenderError::run)?;
            let heights = frame.import(heights.clone());
            let binds = vec![(0, Bind::Read(heights)), (1, Bind::Uniform(bytemuck::bytes_of(params).to_vec()))];
            frame.draw(AO, vec![Attach::Clear { to: baked, value: [0.0; 4] }], None, binds, vec![DrawCall { vertices: 3, instances: 1, first_vertex: 0 }]).map_err(RenderError::run)?;
            wanted.push(baked);
        }
        let target = frame.import(colour.clone());
        let mut on = frame.after(target).map_err(RenderError::run)?;
        let attach = vec![Attach::Clear { to: on, value: [clear.r, clear.g, clear.b, clear.a] }];
        let triangle = || vec![DrawCall { vertices: 3, instances: 1, first_vertex: 0 }];
        match sky {
            Some(globals) => frame.draw(SKY, attach, None, vec![(0, Bind::Uniform(bytemuck::bytes_of(globals).to_vec()))], triangle()),
            None => frame.draw(CLEAR, attach, None, Vec::new(), triangle()),
        }
        .map_err(RenderError::run)?;
        if let Some(globals) = floor {
            let held = frame.import(depth.clone());
            let cleared = frame.after(held).map_err(RenderError::run)?;
            let over = frame.after(on).map_err(RenderError::run)?;
            let targets = vec![Attach::Over { from: on, to: over }];
            let depth = Some(Attach::Clear { to: cleared, value: [1.0, 0.0, 0.0, 0.0] });
            frame.draw(FLOOR, targets, depth, vec![(0, Bind::Uniform(bytemuck::bytes_of(globals).to_vec()))], triangle()).map_err(RenderError::run)?;
            on = over;
            wanted.push(cleared);
        }
        wanted.push(on);
        self.run(frame, &wanted)?;
        Ok(floor.is_some())
    }

    /// `frame` run as its made shape, for `wanted`: made the first time a shape comes.
    fn run(&mut self, frame: Frame, wanted: &[vermeer_passes::plan::Res]) -> Result<(), RenderError> {
        let shaped = frame.shaped(wanted).map_err(RenderError::run)?;
        let shape = shaped.shape();
        let (unplanned, run) = shaped.into_parts();
        self.frames += 1;
        if !self.shapes.contains_key(&shape) {
            let planned = unplanned.plan().map_err(RenderError::run)?;
            let made = Made::new(planned, &self.programs, &mut self.pool).map_err(RenderError::run)?;
            self.shapes.insert(shape, (made, self.frames));
            if self.shapes.len() > SHAPES {
                let oldest = *self.shapes.iter().min_by_key(|(_, (_, last))| *last).map(|(k, _)| k).expect("more than one shape");
                self.shapes.remove(&oldest);
                self.pool.take_back();
            }
        }
        let (made, last) = self.shapes.get_mut(&shape).expect("made above");
        *last = self.frames;
        loop {
            match made.run(&run.slots, &[], &run.counts, &run.values).map_err(RenderError::run)? {
                Sent::Started(_) => return Ok(()),
                // The device holds its bound of unfinished submissions, or a program is still compiling: wait for it.
                #[cfg(not(target_arch = "wasm32"))]
                Sent::NotYet { after: Some(after) } => {
                    after.wait();
                }
                #[cfg(not(target_arch = "wasm32"))]
                Sent::NotYet { after: None } => std::thread::yield_now(),
                // In a browser nothing may block the event loop that compiles the programs: the frame is drawn later.
                #[cfg(target_arch = "wasm32")]
                Sent::NotYet { .. } => return Err(RenderError::Compiling),
            }
        }
    }
}

/// `format` as a draw program's manifest names it: the surface formats a map draws into.
fn manifest_format(format: wgpu::TextureFormat) -> Result<&'static str, MapError> {
    Ok(match format {
        wgpu::TextureFormat::Rgba8UnormSrgb => "rgba8unorm-srgb",
        wgpu::TextureFormat::Bgra8UnormSrgb => "bgra8unorm-srgb",
        wgpu::TextureFormat::Rgba8Unorm => "rgba8unorm",
        wgpu::TextureFormat::Bgra8Unorm => "bgra8unorm",
        wgpu::TextureFormat::Rgba16Float => "rgba16float",
        other => return Err(MapError::Run(format!("a map draws into an 8-bit sRGB surface or a 16-bit float one, not {other:?}"))),
    })
}
