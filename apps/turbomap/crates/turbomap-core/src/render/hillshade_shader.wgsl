// Hillshade pipeline. One tile = one textured quad in world space; the
// fragment shader samples the decoded-elevation texture (Rg16Float:
// .r = metres, .g = coverage — the ingest codec already ran), takes
// one-texel differences to get the gradient, and mixes between shadow +
// highlight colours based on the slope/aspect lighting formula.

struct CameraUniform {
    // World → clip 4×4 — see raster `shader.wgsl` for the rationale.
    view_proj: mat4x4<f32>,
};

// Per-pass globals: lighting.
//   sun_dir: pre-computed direction in xy (azimuth) + z (altitude)
struct Globals {
    sun_dir: vec3<f32>,
    exaggeration: f32,
    shadow_color: vec4<f32>,
    highlight_color: vec4<f32>,
    opacity: f32,
    // Spare slot (held the DEM-encoding tag until the decode moved to
    // ingest; kept so the std140 layout is untouched).
    _pad0: u32,
    // Fractional UV inset that maps the displayed tile to the
    // texture's interior, so the gradient kernel at the edge can
    // step into the halo ring instead of clamping. 0 = no halo.
    halo_uv: f32,
    // Conversion factor from metres of elevation to world units (one
    // world unit = full Mercator extent). Multiplied into the per-
    // vertex height to give actual 3D displacement. CPU-side picks
    // it from the tile's mid-latitude. When zero (no terrain), the
    // mesh degenerates to a flat tile at z=0.
    meters_to_world: f32,
};

// Drawn by Run (`run_passes`): one call a tile, each reading its own DEM (`dem_tex`), the tile's placement read
// from `tiles` at the call's first vertex (call i starts at vertex i * VERTICES), the grid's vertex worked out
// from the vertex index in the order the old index buffer listed it.
@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(0) @binding(1) var<uniform> globals: Globals;
@group(0) @binding(2) var dem_tex: texture_2d<f32>;
@group(0) @binding(3) var dem_samp: sampler;

struct Tile {
    world_origin: vec2<f32>,
    world_size: f32,
    alpha: f32,
};
@group(0) @binding(4) var<storage, read> tiles: array<Tile>;

// A 17 x 17 vertex grid: 16 x 16 cells, two triangles each, 6 vertices a cell.
const GRID: u32 = 16u;
const VERTICES: u32 = 1536u;

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) alpha: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let inst = tiles[index / VERTICES];
    let k = index % VERTICES;
    let cell = k / 6u;
    // The cell's two triangles as the old index buffer listed them, CCW from the top left:
    // (here, right, diagonal), (here, diagonal, down).
    let c = k % 6u;
    let step = vec2<u32>(select(0u, 1u, c == 1u || c == 2u || c == 4u), select(0u, 1u, c == 2u || c == 4u || c == 5u));
    let corner = vec2<f32>(vec2<u32>(cell % GRID, cell / GRID) + step) / f32(GRID);

    let world = inst.world_origin + corner * inst.world_size;
    // Same UV inset as before — sample the texture's non-halo
    // interior so adjacent tiles agree on edge heights.
    let lo = vec2<f32>(globals.halo_uv);
    let hi = vec2<f32>(1.0 - globals.halo_uv);
    let uv = mix(lo, hi, corner);

    // Sample the DEM at this vertex's UV and displace world z by the
    // elevation (.r is metres — decoded at ingest; no-data is already
    // resolved to sea level). `meters_to_world == 0` (no terrain
    // registered) leaves the mesh flat at z=0 — same look as the 2D era.
    let elev_m = textureSampleLevel(dem_tex, dem_samp, uv, 0.0).r;
    let world_z = elev_m * globals.meters_to_world * globals.exaggeration;

    var out: VertexOutput;
    out.clip_position = camera.view_proj * vec4<f32>(world, world_z, 1.0);
    out.uv = uv;
    out.alpha = inst.alpha;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // Sample the DEM at the current fragment and at one-pixel neighbours.
    // Texel offsets come from the texture dimensions so this is correct
    // at any resolution.
    let dims = vec2<f32>(textureDimensions(dem_tex, 0));
    let texel = 1.0 / dims;

    // The source marks "no data" over water / outside DTM coverage; the
    // ingest codec resolves those heights to 0 m and records the mask in
    // the .g (coverage) channel, filterable exactly like the old alpha.
    //   1. Centre pixel nodata → output fully transparent so the
    //      basemap shows through (no shaded ocean).
    //   2. Neighbour pixel nodata → reuse the centre's elevation in
    //      the gradient kernel so the slope doesn't cliff across the
    //      water line.
    let centre = textureSample(dem_tex, dem_samp, in.uv);
    if (centre.g < 0.5) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let h00 = centre.r;

    let sx_pos = textureSample(dem_tex, dem_samp, in.uv + vec2<f32>(texel.x, 0.0));
    let sx_neg = textureSample(dem_tex, dem_samp, in.uv - vec2<f32>(texel.x, 0.0));
    let sy_pos = textureSample(dem_tex, dem_samp, in.uv + vec2<f32>(0.0, texel.y));
    let sy_neg = textureSample(dem_tex, dem_samp, in.uv - vec2<f32>(0.0, texel.y));
    let hx_pos = select(h00, sx_pos.r, sx_pos.g >= 0.5);
    let hx_neg = select(h00, sx_neg.r, sx_neg.g >= 0.5);
    let hy_pos = select(h00, sy_pos.r, sy_pos.g >= 0.5);
    let hy_neg = select(h00, sy_neg.r, sy_neg.g >= 0.5);

    // Gradient in metres per texel, exaggerated.
    let dzdx = (hx_pos - hx_neg) * 0.5 * globals.exaggeration;
    let dzdy = (hy_pos - hy_neg) * 0.5 * globals.exaggeration;

    // Surface normal (in some abstract "metres per texel" units; we only
    // care about direction, so we can normalise).
    let normal = normalize(vec3<f32>(-dzdx, -dzdy, 1.0));

    // Lambertian dot product with the sun. Clamp so deep self-shadow
    // gets full shadow weight, not negative values.
    let intensity = clamp(dot(normal, globals.sun_dir), 0.0, 1.0);

    let color = mix(globals.shadow_color.rgb, globals.highlight_color.rgb, intensity);
    // Premultiplied, laid over what is beneath (Run's `over`): what straight-alpha blending drew.
    let a = globals.opacity * in.alpha;
    return vec4<f32>(color * a, a);
}
