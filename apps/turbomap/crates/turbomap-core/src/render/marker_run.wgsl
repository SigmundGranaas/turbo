// Screen-space anti-aliased discs. Each instance is a marker; the vertex
// shader stretches a unit quad to `2*radius` pixels around the screen
// anchor, and the fragment shader fades the alpha based on distance from
// the centre — soft edge in one screen pixel.

struct Globals {
    viewport: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
// Drawn by Run (`run_passes`): a call a range of markers, six vertices each (the quad (0,0) (1,0) (1,1), (0,0) (1,1)
// (0,1), as the old index buffer listed it); call over markers [start, end) starts at vertex 6 * start. The markers,
// eight words each as the CPU's `MarkerInstance` lays them (screen centre x, y; radius; pad; colour, four 8-bit
// unorms; three words of pad).
@group(0) @binding(1) var<storage, read> markers: array<u32>;

struct VertexInput {
    corner: vec2<f32>,
};

struct InstanceInput {
    screen_centre: vec2<f32>,
    radius_px: f32,
    _pad: f32,
    color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    /// Position relative to the centre, in pixels. The fragment computes
    /// length here to know how far we are from the centre.
    @location(0) local_px: vec2<f32>,
    @location(1) radius_px: f32,
    @location(2) color: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let c = index % 6u;
    let in = VertexInput(vec2<f32>(select(0.0, 1.0, c == 1u || c == 2u || c == 4u), select(0.0, 1.0, c == 2u || c == 4u || c == 5u)));
    let w = 8u * (index / 6u);
    let inst = InstanceInput(
        vec2<f32>(bitcast<f32>(markers[w]), bitcast<f32>(markers[w + 1u])),
        bitcast<f32>(markers[w + 2u]),
        bitcast<f32>(markers[w + 3u]),
        unpack4x8unorm(markers[w + 4u]),
    );
    // Quad corner is in [-1, 1] (we rebase the unit quad below).
    let offset = (in.corner * 2.0 - vec2<f32>(1.0, 1.0)) * inst.radius_px;
    let pixel = inst.screen_centre + offset;
    let ndc = vec2<f32>(
        pixel.x / globals.viewport.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.viewport.y * 2.0,
    );
    var out: VertexOutput;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.local_px = offset;
    out.radius_px = inst.radius_px;
    out.color = inst.color;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let d = length(in.local_px);
    // 1-pixel feathered edge.
    let aa = clamp(in.radius_px - d, 0.0, 1.0);
    if (aa <= 0.0) {
        discard;
    }
    // Premultiplied, laid over what is beneath (Run's `over`): what straight-alpha blending drew.
    let a = in.color.a * aa;
    return vec4<f32>(in.color.rgb * a, a);
}
