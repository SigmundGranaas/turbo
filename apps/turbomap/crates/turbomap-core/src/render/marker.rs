//! Marker rendering — instanced anti-aliased discs in screen space.

use bytemuck::{Pod, Zeroable};

use crate::{camera::Camera, map::Marker, scene::Scene};

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Globals {
    viewport: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct MarkerInstance {
    screen_centre: [f32; 2],
    radius_px: f32,
    _pad: f32,
    color: [u8; 4],
    _pad2: [u8; 12],
}

/// Output of [`MarkerPipeline::prepare`]: one uploaded instance range per
/// input segment (a circle layer's markers, or the ungrouped host-marker
/// track), in draw order. An empty range → that segment's `draw` is a no-op.
pub(crate) struct PreparedMarkers {
    /// `[start, end)` instance range per segment, aligned with the
    /// `segments` slice passed to `prepare`.
    pub(crate) spans: Vec<(u32, u32)>,
    /// The globals block and the instances (written for this frame) as Run reads them: a circle layer's markers at
    /// their ground slot are drawn by Run, the host's track (an overlay, above icons and text) by the frame pass until
    /// the overlays move to Run.
    pub(crate) globals: Vec<u8>,
    pub(crate) instances: munch_passes::run::Memory,
}

pub(crate) struct MarkerPipeline {
    instance_buffer: wgpu::Buffer,
    instances: munch_passes::run::Memory,
    instance_capacity: u64,
    account: munch_gpu::Account,
    queue: crate::upload::UploadQueue,
}

// The shader reads a marker as 8 words: the layout it reads is this one.
const _: () = assert!(std::mem::size_of::<MarkerInstance>() == 8 * 4);

/// A buffer for `capacity` markers, made through `account`, read as storage by Run's marker program.
fn instance_storage(account: &munch_gpu::Account, capacity: u64) -> (wgpu::Buffer, munch_passes::run::Memory) {
    let owned = account.buffer(&wgpu::BufferDescriptor {
        label: Some("turbomap-marker-instance"),
        size: capacity * std::mem::size_of::<MarkerInstance>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    (wgpu::Buffer::clone(&owned), munch_passes::run::Memory::buffer(owned))
}

impl MarkerPipeline {
    pub(crate) fn new(account: munch_gpu::Account, queue: crate::upload::UploadQueue) -> Self {
        let instance_capacity = 256u64;
        let (instance_buffer, instances) = instance_storage(&account, instance_capacity);
        Self { instance_buffer, instances, instance_capacity, account, queue }
    }

    /// CPU half of a frame: project + cull markers, upload globals and one
    /// instance buffer covering every segment (in segment order — draw order
    /// is segment order, so the concatenated upload replays identically to
    /// the historical single-track draw). Returns the per-segment instance
    /// ranges `draw` replays.
    pub(crate) fn prepare(&mut self, scene: &Scene, segments: &[Vec<&Marker>]) -> PreparedMarkers {
        let total: usize = segments.iter().map(|s| s.len()).sum();
        let mut spans = vec![(0u32, 0u32); segments.len()];
        if total == 0 {
            return PreparedMarkers { spans, globals: Vec::new(), instances: self.instances.clone() };
        }
        let camera = scene.camera();
        let (vw, vh) = scene.viewport_px();
        let viewport_px = (vw as f32, vh as f32);

        let mut instances: Vec<MarkerInstance> = Vec::with_capacity(total);
        for (seg, markers) in segments.iter().enumerate() {
            let start = instances.len() as u32;
            for m in markers {
                let world = m.lng_lat.to_world().nearest_to(camera.center.to_world());
                let (sx, sy) =
                    world_to_screen(&camera, (world.x as f32, world.y as f32), viewport_px);
                // Cheap on-screen cull with a generous margin.
                if sx < -m.radius_px
                    || sx > viewport_px.0 + m.radius_px
                    || sy < -m.radius_px
                    || sy > viewport_px.1 + m.radius_px
                {
                    continue;
                }
                instances.push(MarkerInstance {
                    screen_centre: [sx, sy],
                    radius_px: m.radius_px,
                    _pad: 0.0,
                    // sRGB-authored → linear, since the target re-encodes.
                    color: m.color.to_linear_bytes(),
                    _pad2: [0; 12],
                });
            }
            spans[seg] = (start, instances.len() as u32);
        }
        if instances.is_empty() {
            return PreparedMarkers { spans, globals: Vec::new(), instances: self.instances.clone() };
        }

        let globals = Globals {
            viewport: [viewport_px.0, viewport_px.1],
            _pad: [0.0; 2],
        };
        let globals = bytemuck::bytes_of(&globals).to_vec();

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

        PreparedMarkers { spans, globals, instances: self.instances.clone() }
    }
}

fn world_to_screen(camera: &Camera, world: (f32, f32), viewport_px: (f32, f32)) -> (f32, f32) {
    // Project through the camera's matrix so markers stay anchored to
    // their world position under tilt + bearing. Off-screen falls back
    // to a sentinel the caller's cull filter rejects.
    let p = camera.world_to_screen(
        crate::WorldPoint::new(world.0 as f64, world.1 as f64),
        (viewport_px.0 as f64, viewport_px.1 as f64),
    );
    match p {
        Some((x, y)) => (x as f32, y as f32),
        None => (f32::NEG_INFINITY, f32::NEG_INFINITY),
    }
}
