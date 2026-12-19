//! **The frame's passes on Run** (munch's `vermeer-passes`): the part of the frame that has moved off the hand-built
//! wgpu passes. So far the start of the frame: the multisampled colour target cleared to the frame's background and
//! the analytic sky drawn on it, before the frame pass draws over both. The rest moves pass by pass, the goldens
//! unchanged at each step, until every draw is one Run frame.
//!
//! A frame is declared each time and run as a made shape: the first frame of each shape (sky or no sky, a size of
//! target) makes it, later ones only run it.

use std::collections::HashMap;

use vermeer_passes::program::DrawProgram;
use vermeer_passes::run::{Attach, Bind, DrawCall, Frame, Made, Memory, Pool, Programs, Sent};

use super::sky::SkyGlobals;
use crate::error::{MapError, RenderError};

/// The sky's draw program: its pipeline was `sky.rs`'s, its shader is the same.
const SKY: usize = 0;
/// The frame's background alone, on a frame with no sky: a triangle outside the target, so only the clear is seen.
const CLEAR: usize = 1;

const CLEAR_WGSL: &str = "
@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> { return vec4<f32>(2.0, 2.0, 0.0, 1.0); }
@fragment
fn fs() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }";

/// How many made shapes are kept: a frame has two (sky or none), each again after a resize.
const SHAPES: usize = 4;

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
        let program = |name: &str, wgsl: &str, vertex: &str, fragment: &str| {
            let manifest = format!(r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{samples}}}"#);
            DrawProgram::new(wgsl, &manifest).map_err(|e| MapError::Run(format!("the {name} program: {e}")))
        };
        let draws = vec![
            program("sky", include_str!("sky_shader.wgsl"), "vs_main", "fs_main")?,
            program("clear", CLEAR_WGSL, "vs", "fs")?,
        ];
        let programs = Programs::with_draws(timeline, Vec::new(), draws).map_err(|e| MapError::Run(e.to_string()))?;
        let pool = Pool::new(&programs);
        Ok(Self { programs, pool, shapes: HashMap::new(), frames: 0 })
    }

    /// **The frame's start, run now**: `colour` (the multisampled target) cleared to `clear`, and the sky drawn on it
    /// when `sky` is given. Submitted before the frame pass the host submits after, which draws over it.
    pub(crate) fn start(&mut self, colour: &Memory, clear: wgpu::Color, sky: Option<&SkyGlobals>) -> Result<(), RenderError> {
        let mut frame = Frame::new(&self.programs);
        let target = frame.import(colour.clone());
        let to = frame.after(target).map_err(RenderError::run)?;
        let attach = vec![Attach::Clear { to, value: [clear.r, clear.g, clear.b, clear.a] }];
        let triangle = vec![DrawCall { vertices: 3, instances: 1, first_vertex: 0 }];
        match sky {
            Some(globals) => frame.draw(SKY, attach, None, vec![(0, Bind::Uniform(bytemuck::bytes_of(globals).to_vec()))], triangle),
            None => frame.draw(CLEAR, attach, None, Vec::new(), triangle),
        }
        .map_err(RenderError::run)?;
        self.run(frame, to)
    }

    /// `frame` run as its made shape, for `wanted`: made the first time a shape comes.
    fn run(&mut self, frame: Frame, wanted: vermeer_passes::plan::Res) -> Result<(), RenderError> {
        let shaped = frame.shaped(&[wanted]).map_err(RenderError::run)?;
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
