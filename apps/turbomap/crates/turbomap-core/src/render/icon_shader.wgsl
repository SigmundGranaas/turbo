// Icon/sprite rendering: instanced quads in screen space sampling the
// single-channel SDF sprite atlas. The shape is monochrome and resolution-
// independent; the fragment thresholds the distance field for a crisp,
// antialiased edge at any scale and multiplies by the per-instance tint.

struct Globals {
    viewport: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_samp: sampler;

// Drawn by Run (`run_passes`): a call a range of icons, six vertices each (the quad (0,0) (1,0) (1,1), (0,0) (1,1)
// (0,1)); a call over icons [start, end) starts at vertex 6 * start. The icons, nine words each as the CPU's
// `IconInstance` lays them (screen centre x, y; size x, y; atlas origin x, y; atlas size x, y; tint, four 8-bit unorms).
@group(0) @binding(3) var<storage, read> icons: array<u32>;

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) tint: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let c = index % 6u;
    let corner = vec2<f32>(select(0.0, 1.0, c == 1u || c == 2u || c == 4u), select(0.0, 1.0, c == 2u || c == 4u || c == 5u));
    let w = 9u * (index / 6u);
    let screen_centre = vec2<f32>(bitcast<f32>(icons[w]), bitcast<f32>(icons[w + 1u]));
    let size_px = vec2<f32>(bitcast<f32>(icons[w + 2u]), bitcast<f32>(icons[w + 3u]));
    let atlas_origin = vec2<f32>(bitcast<f32>(icons[w + 4u]), bitcast<f32>(icons[w + 5u]));
    let atlas_size = vec2<f32>(bitcast<f32>(icons[w + 6u]), bitcast<f32>(icons[w + 7u]));
    let tint = unpack4x8unorm(icons[w + 8u]);
    // Centre the unit quad on the anchor.
    let pixel = screen_centre + (corner - vec2<f32>(0.5, 0.5)) * size_px;
    let ndc = vec2<f32>(
        pixel.x / globals.viewport.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.viewport.y * 2.0,
    );
    var out: VertexOutput;
    out.clip_position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = atlas_origin + corner * atlas_size;
    out.tint = tint;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // SDF: 0.5 = contour, < 0.5 inside the shape. Antialias over one screen
    // pixel using the field's screen-space derivative.
    let sdf = textureSample(atlas_tex, atlas_samp, in.uv).r;
    let aa = fwidth(sdf) * 0.7;
    // The tinted shape itself.
    let fill_alpha = 1.0 - smoothstep(0.5 - aa, 0.5 + aa, sdf);
    // A white casing just outside the contour so the marker reads as a
    // distinct pin against busy ground — the Google/Apple POI treatment.
    // ICON_HALO is in SDF units (the field saturates over the sprite's pad
    // band); the fill paints over its centre, leaving a crisp white ring.
    let ICON_HALO = 0.18;
    let halo_outer = 0.5 + ICON_HALO;
    let halo_alpha = 1.0 - smoothstep(halo_outer - aa, halo_outer + aa, sdf);
    if (halo_alpha <= 0.0) {
        discard;
    }
    // Composite: white ring under, tinted shape over. Where the fill covers,
    // the tint wins; the surrounding band stays white.
    let rgb = mix(vec3<f32>(1.0, 1.0, 1.0), in.tint.rgb, fill_alpha);
    let alpha = max(fill_alpha * in.tint.a, halo_alpha);
    // Premultiplied, laid over what is beneath (Run's `over`): what straight-alpha blending drew.
    return vec4<f32>(rgb * alpha, alpha);
}
