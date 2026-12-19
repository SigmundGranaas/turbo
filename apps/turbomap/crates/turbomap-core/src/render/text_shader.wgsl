// Text rendering with SDF-based fill + halo. The atlas stores a signed
// distance field per glyph: 128 = on the contour, lower = inside, higher
// = outside. The fragment shader thresholds at 0.5 (the centre) for the
// glyph fill, and at a wider threshold for the halo outline.

struct Globals {
    viewport: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_samp: sampler;

// Drawn by Run (`run_passes`): a call a range of glyphs, six vertices each (the quad (0,0) (1,0) (1,1), (0,0) (1,1)
// (0,1)); a call over glyphs [start, end) starts at vertex 6 * start. The glyphs, eighteen words each as the CPU's
// `TextInstance` lays them: screen origin x, y; screen size x, y; atlas origin x, y; atlas size x, y; colour and halo
// colour, four 8-bit unorms each; halo width; angle; pivot x, y; mode; weight; two words of pad.
@group(0) @binding(3) var<storage, read> glyphs: array<u32>;

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) halo_color: vec4<f32>,
    @location(3) @interpolate(flat) halo_width: f32,
    @location(4) @interpolate(flat) mode: f32,
    @location(5) @interpolate(flat) weight: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let k = index % 6u;
    let corner = vec2<f32>(select(0.0, 1.0, k == 1u || k == 2u || k == 4u), select(0.0, 1.0, k == 2u || k == 4u || k == 5u));
    let w = 18u * (index / 6u);
    let screen_origin = vec2<f32>(bitcast<f32>(glyphs[w]), bitcast<f32>(glyphs[w + 1u]));
    let screen_size = vec2<f32>(bitcast<f32>(glyphs[w + 2u]), bitcast<f32>(glyphs[w + 3u]));
    let atlas_origin = vec2<f32>(bitcast<f32>(glyphs[w + 4u]), bitcast<f32>(glyphs[w + 5u]));
    let atlas_size = vec2<f32>(bitcast<f32>(glyphs[w + 6u]), bitcast<f32>(glyphs[w + 7u]));
    let color = unpack4x8unorm(glyphs[w + 8u]);
    let halo_color = unpack4x8unorm(glyphs[w + 9u]);
    let halo_width = bitcast<f32>(glyphs[w + 10u]);
    let angle = bitcast<f32>(glyphs[w + 11u]);
    let pivot = vec2<f32>(bitcast<f32>(glyphs[w + 12u]), bitcast<f32>(glyphs[w + 13u]));
    let mode = bitcast<f32>(glyphs[w + 14u]);
    let weight = bitcast<f32>(glyphs[w + 15u]);
    // Axis-aligned glyph quad in screen pixels, then rotated about `pivot`
    // by `angle` (0 for point labels ⇒ identity, byte-for-byte unchanged).
    let flat = screen_origin + corner * screen_size;
    let rel = flat - pivot;
    let c = cos(angle);
    let s = sin(angle);
    let rotated = vec2<f32>(rel.x * c - rel.y * s, rel.x * s + rel.y * c);
    let pixel = pivot + rotated;
    let ndc = vec2<f32>(
        pixel.x / globals.viewport.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.viewport.y * 2.0,
    );
    var out: VertexOutput;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = atlas_origin + corner * atlas_size;
    out.color = color;
    out.halo_color = halo_color;
    out.halo_width = halo_width;
    out.mode = mode;
    out.weight = weight;
    return out;
}

// Text renders in two instance passes per label (halos staged before
// fills), so a glyph's halo never paints over a neighbouring glyph's
// body — the same ordering MapLibre uses.
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let sdf = textureSample(atlas_tex, atlas_samp, in.uv).r;
    // Screen-space derivative of the sdf gives our per-pixel AA width.
    // `fwidth(sdf) * 0.7` is the conventional "half a pixel" smooth band.
    let aa = fwidth(sdf) * 0.7;

    // Faux-bold dilates the glyph by pushing the fill cutoff outside the
    // contour by `weight` (in SDF units). The halo then sits a further
    // `halo_width` beyond the thickened stroke, so heavier text keeps its
    // casing instead of swallowing it.
    let fill_cutoff = 0.5 + in.weight;

    if (in.mode > 0.5) {
        // Halo pass: the full disc out to `halo_width` beyond the (dilated)
        // contour. The fill pass covers its centre afterwards, and the
        // fill's AA edge blends onto halo colour — the correct fringe.
        let halo_outer = fill_cutoff + in.halo_width;
        let alpha = (1.0 - smoothstep(halo_outer - aa, halo_outer + aa, sdf)) * in.halo_color.a;
        if (alpha <= 0.0) {
            discard;
        }
        // Premultiplied, laid over what is beneath (Run's `over`).
        return vec4<f32>(in.halo_color.rgb * alpha, alpha);
    }

    // Fill pass: alpha = 1 inside the dilated contour, 0 outside, smooth
    // band of `2*aa` straddling the cutoff.
    let fill_alpha = 1.0 - smoothstep(fill_cutoff - aa, fill_cutoff + aa, sdf);
    if (fill_alpha <= 0.0) {
        discard;
    }
    let alpha = fill_alpha * in.color.a;
    return vec4<f32>(in.color.rgb * alpha, alpha);
}
