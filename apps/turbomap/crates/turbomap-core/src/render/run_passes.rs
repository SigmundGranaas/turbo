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
/// Hillshade: a call a tile, each reading its own DEM (`hillshade_shader.wgsl`), premultiplied over what is beneath.
const HILLSHADE: usize = 4;
/// Raster: a call a (basemap texture, DEM tile) batch (`shader.wgsl`), displaced, lit and shadowed, premultiplied
/// over what is beneath, on the ground's depth rule.
const RASTER: usize = 5;
/// Vector: a call a tile (`vector_shader.wgsl`), each reading its own vertices, index list and DEM, the tile's block by
/// the slot its first vertex carries; premultiplied over what is beneath.
const VECTOR: usize = 6;
/// Markers at their slot in the ground (a scene's circle layer): a call a range, six vertices a marker
/// (`marker_shader.wgsl`), premultiplied over what is beneath.
const MARKERS: usize = 7;
/// Route tubes: an index range of the tubes' mesh (`route_shader.wgsl`), back faces culled, on the ground's depth rule,
/// premultiplied over what is beneath.
const TUBES: usize = 8;

/// The frame's icons: screen-space sprites read from storage (`icon_shader.wgsl`), over what is beneath.
pub(crate) const ICONS: usize = 9;
/// The frame's labels: glyphs read from storage (`text_shader.wgsl`), over what is beneath.
pub(crate) const TEXT: usize = 10;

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
    /// The colour target's format: what a buffer drawn and laid over it is made in.
    format: wgpu::TextureFormat,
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
        // Every draw on the frame's colour carries its depth, so Run draws them all in one render pass (a tiled GPU
        // loads and stores a pass's targets whole): what does not test it passes it always and leaves it.
        let on_depth = r#","depth":"depth32float","depth_compare":"always","depth_write":false"#;
        let program_over = |name: &str, wgsl: &str, vertex: &str, fragment: &str| {
            let manifest = format!(r#"{{"name":"{name}","vertex":"{vertex}","fragment":"{fragment}","targets":["{target}"],"samples":{samples},"blend":"over"{on_depth}}}"#);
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
            program("sky", include_str!("sky_shader.wgsl"), "vs_main", "fs_main", on_depth)?,
            program("clear", CLEAR_WGSL, "vs", "fs", on_depth)?,
            program("floor", include_str!("floor_shader.wgsl"), "vs_main", "fs_main", ground)?,
            DrawProgram::new(include_str!("ao_shader.wgsl"), r#"{"name":"ao","vertex":"vs_ao","fragment":"fs_ao","targets":["r16float"]}"#)
                .map_err(|e| MapError::Run(format!("the ao program: {e}")))?,
            program_over("hillshade", include_str!("hillshade_shader.wgsl"), "vs_main", "fs_main")?,
            program_over_ground("raster", include_str!("shader.wgsl"), "vs_main", "fs_main")?,
            program_over("vector", include_str!("vector_shader.wgsl"), "vs_main", "fs_main")?,
            program_over("markers", include_str!("marker_shader.wgsl"), "vs_main", "fs_main")?,
            DrawProgram::new(
                include_str!("route_shader.wgsl"),
                &format!(r#"{{"name":"tubes","vertex":"vs_main","fragment":"fs_main","targets":["{target}"],"samples":{samples},"blend":"over","cull":"back","front":"ccw","depth":"depth32float","depth_compare":"less_equal","depth_write":true}}"#),
            )
            .map_err(|e| MapError::Run(format!("the tubes program: {e}")))?,
            program_over("icons", include_str!("icon_shader.wgsl"), "vs_main", "fs_main")?,
            program_over("text", include_str!("text_shader.wgsl"), "vs_main", "fs_main")?,
        ];
        let programs = Programs::with_draws(timeline, Vec::new(), draws).map_err(|e| MapError::Run(e.to_string()))?;
        let pool = Pool::new(&programs);
        Ok(Self { programs, pool, format, shapes: HashMap::new(), frames: 0 })
    }

    /// **The frame, run now**: `colour` (the multisampled target) cleared to `clear` with `depth` (the multisampled
    /// depth target), the sky drawn on it when `sky` is given, the floor when `floor` is, then `ground` in order (the
    /// ground, the overlays, the clouds), each over what is beneath, the relief on the depth; then resolved into
    /// `into`, the host's texture. `ao`, when given, is the bake of the ambient-occlusion field (its memory) from the
    /// shadow heights (theirs), drawn first. Every draw on the colour is one render pass, ended by the resolve.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &mut self,
        colour: &Memory,
        depth: &Memory,
        into: &Memory,
        clear: wgpu::Color,
        sky: Option<&SkyGlobals>,
        floor: Option<&FloorGlobals>,
        ao: Option<(&Memory, &Memory, &AoParams)>,
        ground: Vec<GroundDraw>,
        fields: &Fields<'_>,
        custom: &mut dyn FnMut(usize, &mut CustomDraw<'_>) -> Result<(), RenderError>,
    ) -> Result<(), RenderError> {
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
        let on = frame.after(target).map_err(RenderError::run)?;
        let attach = vec![Attach::Clear { to: on, value: [clear.r, clear.g, clear.b, clear.a] }];
        let triangle = || vec![DrawCall { vertices: 3, instances: 1, first_vertex: 0 }];
        let depth_held = frame.import(depth.clone());
        let mut targets = Targets { colour: on, depth_held, depth: None };
        // The depth is cleared with the colour, by the frame's first draw.
        let cleared = Some(targets.depth(&mut frame)?);
        match sky {
            Some(globals) => frame.draw(SKY, attach, cleared, vec![(0, Bind::Uniform(bytemuck::bytes_of(globals).to_vec()))], triangle()),
            None => frame.draw(CLEAR, attach, cleared, Vec::new(), triangle()),
        }
        .map_err(RenderError::run)?;
        if let Some(globals) = floor {
            let colour = targets.colour(&mut frame)?;
            let depth = Some(targets.depth(&mut frame)?);
            frame.draw(FLOOR, colour, depth, vec![(0, Bind::Uniform(bytemuck::bytes_of(globals).to_vec()))], triangle()).map_err(RenderError::run)?;
        }
        draw_ground(&mut frame, self.format, &mut targets, ground, fields, custom)?;
        // Resolved into the host's target: the end of the last draws' render pass (Run folds a resolve that follows).
        let into = frame.import(into.clone());
        let resolved = frame.after(into).map_err(RenderError::run)?;
        frame.resolve(targets.colour, resolved).map_err(RenderError::run)?;
        wanted.push(resolved);
        self.run(frame, &wanted)
    }

    /// A custom layer's programs, made into Run's: the index the first of them has, the rest after it in order.
    pub(crate) fn add_custom(&mut self, programs: Vec<DrawProgram>) -> Result<usize, MapError> {
        let mut first = None;
        for program in programs {
            let index = self.programs.add_draw(program).map_err(|e| MapError::Run(format!("a custom layer's program: {e}")))?;
            first.get_or_insert(index);
        }
        // A layer that hands no program draws none; its base is never read.
        Ok(first.unwrap_or(0))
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
        // In a browser nothing may block the event loop that compiles the programs: a frame not taken is drawn later.
        #[cfg(target_arch = "wasm32")]
        return match made.run(&run.slots, &[], &run.counts, &run.values).map_err(RenderError::run)? {
            Sent::Started(_) => Ok(()),
            Sent::NotYet { .. } => Err(RenderError::Compiling),
        };
        #[cfg(not(target_arch = "wasm32"))]
        loop {
            match made.run(&run.slots, &[], &run.counts, &run.values).map_err(RenderError::run)? {
                Sent::Started(_) => return Ok(()),
                // The device holds its bound of unfinished submissions, or a program is still compiling: wait for it.
                Sent::NotYet { after: Some(after) } => {
                    after.wait();
                }
                Sent::NotYet { after: None } => std::thread::yield_now(),
            }
        }
    }
}

/// `format` as a draw program's manifest names it: the surface formats a map draws into.
pub(crate) fn manifest_format(format: wgpu::TextureFormat) -> Result<&'static str, MapError> {
    use wgpu::TextureFormat as F;
    match format {
        F::Rgba8UnormSrgb | F::Bgra8UnormSrgb | F::Rgba8Unorm | F::Bgra8Unorm | F::Rgba16Float => {
            Ok(vermeer_passes::program::target_name(format).unwrap_or_else(|| panic!("Run draws into every surface format; not {format:?}")))
        }
        other => Err(MapError::Run(format!("a map draws into an 8-bit sRGB surface or a 16-bit float one, not {other:?}"))),
    }
}

/// **One draw of the ground, on Run**, in the style's painter's order: what each kind's `prepare` made of the frame.
pub(crate) enum GroundDraw {
    Raster(super::raster::PreparedRaster),
    Hillshade(super::hillshade::PreparedHillshade),
    Vector(super::vector::PreparedVector),
    /// A circle layer's markers at its slot: the instances `span` of the frame's markers.
    Markers { globals: Vec<u8>, instances: Memory, span: (u32, u32) },
    /// A slice of the route tubes' mesh: its index `range`.
    Tubes { block: Vec<u8>, vertices: Memory, indices: Memory, range: std::ops::Range<u32> },
    /// A custom layer: the map's layer at `layer`, whose programs start at `first_program` of Run's.
    Custom { layer: usize, first_program: usize },
    /// The frame's icons or labels.
    Sprites(Sprites),
    /// The weather clouds, drawn as `params` say (`Fields::clouds`).
    Clouds { params: turbomap_clouds::CloudParams },
}

/// **Screen-space quads read from storage**, sampling an atlas: the frame's icons ([`ICONS`]) or glyphs ([`TEXT`]).
/// A call a range of instances, six vertices each.
pub(crate) struct Sprites {
    pub(crate) program: usize,
    /// The program's block: the viewport.
    pub(crate) block: Vec<u8>,
    pub(crate) instances: Memory,
    pub(crate) atlas: Memory,
    pub(crate) spans: Vec<(u32, u32)>,
}

/// What every relief draw reads beside its own: the flat DEM a tile with none draws with, the shadow heights and the
/// ambient-occlusion field.
pub(crate) struct Fields<'a> {
    pub(crate) placeholder_dem: &'a Memory,
    pub(crate) heights: &'a Memory,
    pub(crate) ao: &'a Memory,
    /// The clouds' scene and where its programs start among Run's, when the map has clouds.
    pub(crate) clouds: Option<(&'a turbomap_clouds::CloudScene, usize)>,
}

/// The ground's targets as the frame draws on: the colour's latest result, and the depth's once a draw has cleared it.
pub(crate) struct Targets {
    colour: vermeer_passes::plan::Res,
    depth_held: vermeer_passes::plan::Res,
    depth: Option<vermeer_passes::plan::Res>,
}

impl Targets {
    /// The colour drawn over (premultiplied `over` keeps what is beneath): its attachment, the colour after it.
    fn colour(&mut self, frame: &mut Frame) -> Result<Vec<Attach>, RenderError> {
        let to = frame.after(self.colour).map_err(RenderError::run)?;
        let attach = vec![Attach::Over { from: self.colour, to }];
        self.colour = to;
        Ok(attach)
    }

    /// The depth tested and written: drawn over when a draw has cleared it this frame, else cleared to 1 first.
    fn depth(&mut self, frame: &mut Frame) -> Result<Attach, RenderError> {
        let (from, cleared) = match self.depth {
            Some(d) => (d, true),
            None => (self.depth_held, false),
        };
        let to = frame.after(from).map_err(RenderError::run)?;
        self.depth = Some(to);
        Ok(if cleared { Attach::Over { from, to } } else { Attach::Clear { to, value: [1.0, 0.0, 0.0, 0.0] } })
    }
}

/// **A custom layer's draws into the ground**: its programs, numbered from 0 as it handed them, drawn over what is
/// beneath, on the frame's depth (which a ground layer's program tests and writes, and an overlay's passes always:
/// `CustomLayerInit::draw_manifest`).
pub struct CustomDraw<'a> {
    frame: &'a mut Frame,
    targets: &'a mut Targets,
    first: usize,
}

impl CustomDraw<'_> {
    /// Draw program `program` of the layer's with `binds` (a uniform's bytes, memory it reads) and its calls.
    pub fn draw(&mut self, program: usize, binds: Vec<(u32, Bind)>, calls: Vec<DrawCall>) -> Result<(), RenderError> {
        let colour = self.targets.colour(self.frame)?;
        let depth = Some(self.targets.depth(self.frame)?);
        self.frame.draw(self.first + program, colour, depth, binds, calls).map_err(RenderError::run)
    }
}

/// The draws of `ground` on `frame`, in order, over `targets`.
#[allow(clippy::too_many_arguments)]
fn draw_ground(
    frame: &mut Frame,
    format: wgpu::TextureFormat,
    targets: &mut Targets,
    ground: Vec<GroundDraw>,
    fields: &Fields<'_>,
    custom: &mut dyn FnMut(usize, &mut CustomDraw<'_>) -> Result<(), RenderError>,
) -> Result<(), RenderError> {
    let run = RenderError::run;
    let mut placeholder = None;
    let mut shared = None;
    for draw in ground {
        match draw {
            GroundDraw::Raster(p) => {
                if p.batches.is_empty() {
                    continue;
                }
                let dem0 = *placeholder.get_or_insert_with(|| frame.import(fields.placeholder_dem.clone()));
                let (heights, ao) = *shared.get_or_insert_with(|| (frame.import(fields.heights.clone()), frame.import(fields.ao.clone())));
                let (mesh, indices, instances) = (frame.import(p.mesh), frame.import(p.mesh_indices), frame.import(p.instances));
                let tiles: Vec<_> = p.batches.iter().map(|b| frame.import(b.tile.clone())).collect();
                let dems: Vec<_> = p.batches.iter().map(|b| b.dem.clone().map_or(dem0, |d| frame.import(d))).collect();
                let calls = p.batches.iter().map(|b| DrawCall { vertices: p.index_count, instances: b.count, first_vertex: b.first * p.index_count }).collect();
                let binds = vec![
                    (0, Bind::Uniform(p.camera)),
                    (1, Bind::Uniform(p.globals)),
                    (2, Bind::Read(tiles[0])),
                    (3, Bind::Read(dems[0])),
                    (4, Bind::Read(heights)),
                    (5, Bind::Read(ao)),
                    (7, Bind::Read(mesh)),
                    (8, Bind::Read(indices)),
                    (9, Bind::Read(instances)),
                ];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw_each(RASTER, colour, depth, binds, calls, vec![(2, tiles), (3, dems)]).map_err(run)?;
            }
            GroundDraw::Hillshade(p) => {
                if p.dems.is_empty() {
                    continue;
                }
                let tiles = frame.import(p.tiles);
                let dems: Vec<_> = p.dems.into_iter().map(|d| frame.import(d)).collect();
                const VERTICES: u32 = 1536;
                let calls = (0..dems.len() as u32).map(|i| DrawCall { vertices: VERTICES, instances: 1, first_vertex: i * VERTICES }).collect();
                let binds = vec![(0, Bind::Uniform(p.camera)), (1, Bind::Uniform(p.globals)), (2, Bind::Read(dems[0])), (4, Bind::Read(tiles))];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw_each(HILLSHADE, colour, depth, binds, calls, vec![(2, dems)]).map_err(run)?;
            }
            GroundDraw::Vector(p) => {
                if p.draws.is_empty() {
                    continue;
                }
                // A call's slot travels in the high bits of its first vertex (`vector_shader.wgsl`).
                const SLOT_SHIFT: u32 = 22;
                let dem0 = *placeholder.get_or_insert_with(|| frame.import(fields.placeholder_dem.clone()));
                let tiles = frame.import(p.tiles);
                let mut calls = Vec::with_capacity(p.draws.len());
                let (mut dems, mut vertices, mut indices) = (Vec::new(), Vec::new(), Vec::new());
                for d in p.draws {
                    assert!(d.slot < 1 << (32 - SLOT_SHIFT), "a vector layer drew {} tiles in a frame; its pass carries at most {}", d.slot + 1, 1u32 << (32 - SLOT_SHIFT));
                    assert!(d.index_count < 1 << SLOT_SHIFT, "a vector tile has {} indices; a call carries at most {}", d.index_count, 1u32 << SLOT_SHIFT);
                    calls.push(DrawCall { vertices: d.index_count, instances: 1, first_vertex: d.slot << SLOT_SHIFT });
                    dems.push(d.dem.map_or(dem0, |m| frame.import(m)));
                    vertices.push(frame.import(d.vertices));
                    indices.push(frame.import(d.indices));
                }
                let binds = vec![(0, Bind::Uniform(p.camera)), (1, Bind::Read(tiles)), (2, Bind::Read(dems[0])), (4, Bind::Read(vertices[0])), (5, Bind::Read(indices[0]))];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw_each(VECTOR, colour, depth, binds, calls, vec![(2, dems), (4, vertices), (5, indices)]).map_err(run)?;
            }
            GroundDraw::Markers { globals, instances, span: (start, end) } => {
                if start == end {
                    continue;
                }
                let instances = frame.import(instances);
                let calls = vec![DrawCall { vertices: (end - start) * 6, instances: 1, first_vertex: start * 6 }];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw(MARKERS, colour, depth, vec![(0, Bind::Uniform(globals)), (1, Bind::Read(instances))], calls).map_err(run)?;
            }
            GroundDraw::Tubes { block, vertices, indices, range } => {
                let (vertices, indices) = (frame.import(vertices), frame.import(indices));
                let calls = vec![DrawCall { vertices: range.end - range.start, instances: 1, first_vertex: range.start }];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw(TUBES, colour, depth, vec![(0, Bind::Uniform(block)), (1, Bind::Read(vertices)), (2, Bind::Read(indices))], calls).map_err(run)?;
            }
            GroundDraw::Sprites(Sprites { program, block, instances, atlas, spans }) => {
                let (instances, atlas) = (frame.import(instances), frame.import(atlas));
                let calls = spans.iter().map(|&(start, end)| DrawCall { vertices: (end - start) * 6, instances: 1, first_vertex: start * 6 }).collect();
                let binds = vec![(0, Bind::Uniform(block)), (1, Bind::Read(atlas)), (3, Bind::Read(instances))];
                let colour = targets.colour(frame)?;
                let depth = Some(targets.depth(frame)?);
                frame.draw(program, colour, depth, binds, calls).map_err(run)?;
            }
            GroundDraw::Clouds { params } => {
                let (scene, first) = fields.clouds.expect("a clouds draw comes from a map with clouds");
                // Half resolution: the march is the cost.
                targets.colour = scene.overlay(frame, first, targets.colour, format, &params, 2).map_err(run)?;
            }
            GroundDraw::Custom { layer, first_program } => {
                let mut draw = CustomDraw { frame, targets, first: first_program };
                custom(layer, &mut draw)?;
            }
        }
    }
    Ok(())
}
