//! Route/track rendering as a raised 3D **tube** — a single lit mesh, not a
//! per-tile-clipped flat line. Building it once (CPU) from the full polyline
//! kills the tile-seam "spiderweb" the draped vector line produced, gives the
//! path real volume (so it reads as 3D, not painted-on), and is freely
//! thickenable. The tube floats a touch above the terrain surface and is
//! depth-tested, so hills in front occlude it like a real object.


use bytemuck::{Pod, Zeroable};

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Uniforms {
    view_proj: [[f32; 4]; 4],
    origin_delta: [f32; 2],
    _pad0: [f32; 2],
    /// .x = pixels per world unit, .y = radius px, .z = lift (in radii).
    extrude: [f32; 4],
    sun_dir: [f32; 3],
    ambient: f32,
    light_color: [f32; 3],
    _pad1: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub(crate) struct RouteVertex {
    /// Route-local xy (world − route origin) + absolute world z.
    pub(crate) pos: [f32; 3],
    /// Outward tube normal, for lighting.
    pub(crate) normal: [f32; 3],
    pub(crate) color: [u8; 4],
    _pad: [u8; 4],
}

pub(crate) struct RoutePipeline {
    /// The combined tube mesh and its index list, as Run reads them: written when the routes change.
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    pub(crate) vertices: vermeer_passes::run::Memory,
    pub(crate) indices: vermeer_passes::run::Memory,
    vertex_capacity: u64,
    index_capacity: u64,
    index_count: u32,
    account: vermeer_gpu::Account,
    queue: crate::upload::UploadQueue,
}

/// A storage buffer of `bytes`, made through `account`, and the same as Run memory.
fn storage(account: &vermeer_gpu::Account, label: &'static str, bytes: u64) -> (wgpu::Buffer, vermeer_passes::run::Memory) {
    let owned = account.buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.max(4),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    (wgpu::Buffer::clone(&owned), vermeer_passes::run::Memory::buffer(owned))
}

impl RoutePipeline {
    /// The route tubes' state: their mesh, made through `account` and written when the routes change.
    pub(crate) fn new(account: vermeer_gpu::Account, queue: crate::upload::UploadQueue) -> Self {
        let (vertex_capacity, index_capacity) = (1024u64, 4096u64);
        let (vertex_buffer, vertices) = storage(&account, "turbomap-route-vertices", vertex_capacity * std::mem::size_of::<RouteVertex>() as u64);
        let (index_buffer, indices) = storage(&account, "turbomap-route-indices", index_capacity * 4);
        Self { vertex_buffer, index_buffer, vertices, indices, vertex_capacity, index_capacity, index_count: 0, account, queue }
    }

    /// Replace the mesh (grows the buffers when needed). Empty clears it.
    pub(crate) fn upload(&mut self, vertices: &[RouteVertex], indices: &[u32]) {
        self.index_count = indices.len() as u32;
        if vertices.is_empty() || indices.is_empty() {
            self.index_count = 0;
            return;
        }
        if vertices.len() as u64 > self.vertex_capacity {
            self.vertex_capacity = (vertices.len() as u64).next_power_of_two();
            (self.vertex_buffer, self.vertices) =
                storage(&self.account, "turbomap-route-vertices", self.vertex_capacity * std::mem::size_of::<RouteVertex>() as u64);
        }
        if indices.len() as u64 > self.index_capacity {
            self.index_capacity = (indices.len() as u64).next_power_of_two();
            (self.index_buffer, self.indices) = storage(&self.account, "turbomap-route-indices", self.index_capacity * 4);
        }
        self.queue
            .write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(vertices));
        self.queue
            .write_buffer(&self.index_buffer, 0, bytemuck::cast_slice(indices));
    }

    /// The index range `[start, end)` of the combined mesh clamped to what is uploaded — one tube's slice (its stack
    /// slot) or a concatenation of slices — `None` when nothing of it is.
    pub(crate) fn range(&self, range: std::ops::Range<u32>) -> Option<std::ops::Range<u32>> {
        let (start, end) = (range.start.min(self.index_count), range.end.min(self.index_count));
        (start < end).then_some(start..end)
    }

    /// The block a draw of the tubes reads: its camera, extrusion and light.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn block(
        view_proj: [[f32; 4]; 4],
        origin_delta: [f32; 2],
        ppw: f32,
        radius_px: f32,
        lift: f32,
        sun_dir: [f32; 3],
        ambient: f32,
        light_color: [f32; 3],
    ) -> Vec<u8> {
        bytemuck::bytes_of(&Uniforms {
            view_proj,
            origin_delta,
            _pad0: [0.0; 2],
            extrude: [ppw, radius_px, lift, 0.0],
            sun_dir,
            ambient,
            light_color,
            _pad1: 0.0,
        })
        .to_vec()
    }
}

/// Build a closed-ring tube mesh around a polyline. `points` are world xy
/// (mercator-normalised) and `world_z[i]` is the absolute world-space height of
/// each centerline vertex (terrain elevation + lift). `origin` re-bases xy for
/// f32 precision; `radius` is in world units; `segments` is the ring resolution.
/// Returns route-local vertices + triangle indices (empty for < 2 points).
pub(crate) fn build_tube(
    points: &[(f64, f64)],
    world_z: &[f32],
    origin: (f64, f64),
    segments: usize,
    color: [u8; 4],
) -> (Vec<RouteVertex>, Vec<u32>) {
    let n = points.len();
    if n < 2 || world_z.len() != n {
        return (Vec::new(), Vec::new());
    }
    let seg = segments.max(3);
    let mut verts: Vec<RouteVertex> = Vec::with_capacity(n * seg);
    let mut indices: Vec<u32> = Vec::with_capacity((n - 1) * seg * 6);

    for i in 0..n {
        // Tangent from neighbours (central difference), in xy.
        let prev = points[i.saturating_sub(1)];
        let next = points[(i + 1).min(n - 1)];
        let mut tx = next.0 - prev.0;
        let mut ty = next.1 - prev.1;
        let tlen = (tx * tx + ty * ty).sqrt();
        if tlen > 1e-12 {
            tx /= tlen;
            ty /= tlen;
        } else {
            tx = 1.0;
            ty = 0.0;
        }
        // Horizontal side (perpendicular to tangent) and world-up.
        let sx = -ty;
        let sy = tx;
        let cx = (points[i].0 - origin.0) as f32;
        let cy = (points[i].1 - origin.1) as f32;
        let cz = world_z[i];
        for k in 0..seg {
            let theta = std::f64::consts::TAU * (k as f64) / (seg as f64);
            let (st, ct) = theta.sin_cos();
            // radial = cosθ·side + sinθ·up  (unit; side & up orthonormal). The
            // shader extrudes the centerline along this to a screen-px radius.
            let nx = ct * sx;
            let ny = ct * sy;
            let nz = st;
            verts.push(RouteVertex {
                // Centerline (same for every ring vertex) + radial; extruded GPU-side.
                pos: [cx, cy, cz],
                normal: [nx as f32, ny as f32, nz as f32],
                color,
                _pad: [0; 4],
            });
        }
    }

    for i in 0..(n - 1) {
        let a = (i * seg) as u32;
        let b = ((i + 1) * seg) as u32;
        for k in 0..seg {
            let k1 = ((k + 1) % seg) as u32;
            let a0 = a + k as u32;
            let a1 = a + k1;
            let b0 = b + k as u32;
            let b1 = b + k1;
            // Two CCW triangles per quad (so back-face culling keeps the
            // outward faces).
            indices.extend_from_slice(&[a0, b0, a1, a1, b0, b1]);
        }
    }
    (verts, indices)
}
