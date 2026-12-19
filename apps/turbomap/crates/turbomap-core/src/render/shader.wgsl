// Camera uniform: the 4×4 view-projection matrix produced by
// `Camera::view_projection_matrix`. Applied to world-space
// `(x, y, z, 1)` it yields clip space. Tilt + bearing are encoded
// inside the matrix; at pitch=bearing=0 + flat terrain the matrix
// collapses to the legacy 2D centre+scale mapping.
struct CameraUniform {
    view_proj: mat4x4<f32>,
};

// Terrain + lighting configuration the host writes per frame. When
// `meters_to_world == 0` the displacement collapses to zero and the
// mesh stays flat at z=0 (legacy behaviour, no breakage). When
// `terrain_lit == 0` the fragment shader skips sun-shading + haze and
// just samples the basemap texture (the flat 2D era look).
struct Globals {
    halo_uv: f32,
    meters_to_world: f32,
    exaggeration: f32,
    // Spare slot (held the DEM-encoding tag until the decode moved to
    // ingest — the DEM texture is Rg16Float metres now).
    _pad0: u32,
    // Unit direction towards the sun, engine world frame (x=E, y=S,
    // z=up). Drives the Lambertian relief shading.
    sun_dir: vec3<f32>,
    // Ambient (sky-fill) term in [0,1]: the darkest a fully self-
    // shadowed slope gets. Keeps shadowed faces readable, not black.
    ambient: f32,
    // Atmosphere colour distant terrain fades toward (aerial
    // perspective) — the same hue as the horizon sky.
    haze_color: vec3<f32>,
    // Pre-scaled aerial-perspective density: `1 - exp(-dist·density)`.
    // Folded CPU-side with `1/altitude` (zoom-stable) and a pitch ramp
    // (0 when top-down, so the flat 2D map carries no haze).
    haze_density: f32,
    // Sunlight colour — warm near sunrise/sunset, neutral at midday.
    // Multiplies the lit basemap so the whole scene shares the sky's
    // time-of-day tint.
    light_color: vec3<f32>,
    // 1 = apply sun-shading + haze (3D terrain), 0 = flat texture only.
    terrain_lit: f32,
    // --- Terrain cast shadows (CPU horizon-march, see render/shadow.rs) ---
    // Maps a fragment's world-xy into the shadow grid's [0,1] UV:
    //   uv = (world.xy - shadow_origin) * shadow_inv_size
    // shadow_origin is in the camera-relative (RTC) frame the vertex shader
    // emits, so the fragment needs no extra camera math.
    shadow_origin: vec2<f32>,
    shadow_inv_size: f32,
    // 0 disables cast shadows entirely; > 0 blends the per-fragment sun-march
    // result into the direct sun term by this strength.
    shadow_strength: f32,
    // Camera eye in the same RTC frame the vertex shader emits — haze is the
    // extinction over the TRUE eye→fragment distance, so near ground stays
    // clear at any pitch (distance-from-look-at whites out at grazing angles).
    eye_world: vec3<f32>,
    // Earth-curvature drop coefficient (π·cos³φ, 0 = flat). world_z is lowered
    // by `curvature_coeff · dot(world_xy, world_xy)` so distant terrain bends
    // away over the horizon instead of standing on a flat disc.
    curvature_coeff: f32,
    // World-xy size of one heightfield texel — the per-fragment march step.
    shadow_texel_world: f32,
    // World-z band over which an occluder fades the shadow in (penumbra).
    shadow_softness: f32,
    // Seconds since renderer start — slowly drifts the valley-fog field.
    time: f32,
    // Basemap brightness gain applied before sun-lighting (3D only; 1.0 in 2D).
    basemap_gain: f32,
    // Absolute world-xy of the camera centre. Added to the camera-relative
    // fragment world-xy to reconstruct an absolute position, so the valley-fog
    // field stays welded to the terrain instead of sliding with the screen.
    cam_origin: vec2<f32>,
    _pad1: vec2<f32>,
};

// Drawn by Run (`run_passes`): one bind group; a call a (basemap texture, DEM tile) batch, each reading its own
// `tile_tex` and `dem_tex`; one linear, clamped sampler for every filtered read. The mesh (its vertices, the index
// list that orders them) and the batch's instances are read from storage: call i's vertices start at
// `first_instance * index_count`, so the vertex index says both the instance base and the place in the index list.
@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(0) @binding(1) var<uniform> globals: Globals;
@group(0) @binding(2) var tile_tex: texture_2d<f32>;
@group(0) @binding(3) var dem_tex: texture_2d<f32>;
@group(0) @binding(6) var samp: sampler;
// The mesh: three floats a vertex (corner x, y; skirt), and the index list over it.
@group(0) @binding(7) var<storage, read> mesh: array<f32>;
@group(0) @binding(8) var<storage, read> mesh_indices: array<u32>;
// The frame's instances: eleven floats each, as the CPU's `Instance` lays them (world_origin x, y; world_size;
// alpha; uv_origin x, y; uv_size; dem_uv_origin x, y; dem_uv_size; pad).
@group(0) @binding(9) var<storage, read> instances: array<f32>;
// Frame-global terrain HEIGHTFIELD (world-z elevation, R32Float), assembled
// across tiles on the CPU and centred on the camera. The fragment shader marches
// it toward the sun per-pixel every frame to cast shadows — this is what lets a
// peak in one tile shadow a valley in another (the per-tile DEM at group 2 can't
// reach across), and computing it per-fragment makes the shadow sharp + stable
// under pan (no precomputed low-res visibility texture to go stale).
@group(0) @binding(4) var height_tex: texture_2d<f32>;
// World-locked baked ambient-occlusion field (see render/ao.rs): accumulated sky
// occlusion in [0,1] over the same grid + extent as the heightfield. Filterable.
@group(0) @binding(5) var ao_tex: texture_2d<f32>;

// Heightfield resolution — must match `render::shadow::HEIGHT_DIM`. The march
// bilinearly interpolates the field (the texture is R32Float / unfiltered, so we
// do it by hand): nearest sampling leaves each texel a flat plateau whose edges
// are tiny vertical steps, and the per-pixel march turns those into a corduroy
// of shadow stripes. Bilinear smooths the relief so only real ridges occlude.
const HEIGHT_DIM_I: i32 = 256;
const HEIGHT_DIM_F: f32 = 256.0;

fn height_bilinear(uv: vec2<f32>) -> f32 {
    let t = uv * HEIGHT_DIM_F - vec2<f32>(0.5);
    let base = floor(t);
    let f = t - base;
    let x0 = clamp(i32(base.x), 0, HEIGHT_DIM_I - 1);
    let y0 = clamp(i32(base.y), 0, HEIGHT_DIM_I - 1);
    let x1 = min(x0 + 1, HEIGHT_DIM_I - 1);
    let y1 = min(y0 + 1, HEIGHT_DIM_I - 1);
    let h00 = textureLoad(height_tex, vec2<i32>(x0, y0), 0).r;
    let h10 = textureLoad(height_tex, vec2<i32>(x1, y0), 0).r;
    let h01 = textureLoad(height_tex, vec2<i32>(x0, y1), 0).r;
    let h11 = textureLoad(height_tex, vec2<i32>(x1, y1), 0).r;
    return mix(mix(h00, h10, f.x), mix(h01, h11, f.x), f.y);
}

// Cast-shadow march length, in heightfield texels. Longer = shadows reach
// further (low sun) at more cost; each step is one `shadow_texel_world`. Scaled
// up with HEIGHT_DIM (256) so the world reach is unchanged at the finer grid.
const SHADOW_STEPS: i32 = 64;

// Self-shadow start bias, in march steps. The ray is lifted by this many steps'
// worth of (local relief + ray rise) before testing, so it clears the surface it
// starts on instead of grazing it into acne stripes. Larger = fewer acne
// artifacts but near contact shadows start slightly further out.
const SHADOW_BIAS_STEPS: f32 = 2.5;

// March the heightfield from `start` toward the sun, jittered by `jit ∈ [0,1)`
// (sub-step offset to break the discrete-step comb on long grazing shadows).
// Returns vec2(over, hit_k): `over` = max world-z the relief pokes above the
// grazing ray (0 = lit), `hit_k` = the step that hit (drives the penumbra). The
// caller averages a couple of jittered calls to supersample the soft edge.
fn march_shadow(
    start: vec2<f32>, dir: vec2<f32>, step: f32, rise: f32,
    h0: f32, bias: f32, jit: f32,
) -> vec2<f32> {
    var over = 0.0;
    var hit_k = 0.0;
    var p = start + dir * (step * jit);
    for (var k = 1; k <= SHADOW_STEPS; k = k + 1) {
        p = p + dir * step;
        let uv = (p - globals.shadow_origin) * globals.shadow_inv_size;
        if (uv.x < 0.0 || uv.y < 0.0 || uv.x > 1.0 || uv.y > 1.0) {
            break;
        }
        let ray_z = h0 + bias + (f32(k) + jit) * rise;
        let excess = height_bilinear(uv) - ray_z;
        if (excess > over) {
            over = excess;
            hit_k = f32(k);
        }
    }
    return vec2<f32>(over, hit_k);
}

// --- Procedural haze field -------------------------------------------------
// Cheap value-noise fbm used to break the haze out of a flat uniform veil:
// it makes the low haze patchy (banks here, clear there), and because the
// sample coordinate drifts with `globals.time` the patches roll across the
// terrain over time. Sampled in a metres-relative world frame so the feature
// size is zoom-stable.
fn hash2(p: vec2<f32>) -> f32 {
    return fract(sin(dot(p, vec2<f32>(127.1, 311.7))) * 43758.5453123);
}

// Interleaved gradient noise (Jimenez) on a screen-pixel coord: a low-discrepancy
// dither whose energy is spread far more evenly than white noise, so as a
// sampling offset it reads like fine film grain instead of salt-and-pepper. Used
// to jitter the shadow march so the discrete step grid + coarse heightfield don't
// alias into a hard comb on long grazing-sun shadows.
fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn vnoise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    // Quintic smootherstep — no grid-aligned creasing as patches drift.
    let u = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    let a = hash2(i + vec2<f32>(0.0, 0.0));
    let b = hash2(i + vec2<f32>(1.0, 0.0));
    let c = hash2(i + vec2<f32>(0.0, 1.0));
    let d = hash2(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// Two-octave value noise — deliberately low-frequency, so the result is smooth
// and puffy rather than a high-frequency patchwork. Used only to decide WHICH
// low areas hold valley fog (a non-uniform presence). ~[0,1].
fn smooth_field(p: vec2<f32>) -> f32 {
    let v = vnoise(p) * 0.65 + vnoise(p * 2.3 + vec2<f32>(11.0, 5.0)) * 0.35;
    // Gentle contrast around the midpoint so fog reads as clear "bank vs clear"
    // swaths with soft edges, not a flat grey average that never crosses the
    // selection threshold.
    return clamp((v - 0.5) * 1.5 + 0.5, 0.0, 1.0);
}

// Valley-fog tuning (metres unless noted). Named consts so the look is easy to
// tune; validated on device (the headless basemap is ~white).
const FOG_FEATURE_M: f32 = 4500.0;   // size of the fog/clear swaths — large = broad + smooth
const FOG_DRIFT_M: f32 = 4.0;        // how fast the field crawls over time (m/s) — gentle
const FOG_FLOOR_M: f32 = 120.0;      // full fog at/below this elevation
const FOG_TOP_M: f32 = 420.0;        // fog gone above this elevation
const FOG_SELECT_LO: f32 = 0.48;     // field value where fog begins to appear (higher = less coverage)
const FOG_SELECT_HI: f32 = 0.74;     // field value of full fog presence
const FOG_STRENGTH: f32 = 0.0;       // valley fog DISABLED for the clean water base (restore to 0.5)

// --- Ambient occlusion (cheap, per-vertex) ---------------------------------
// Sampled from a ring of DEM taps around each vertex: the more the neighbours
// rise above this point, the more of the sky hemisphere is blocked. Ring radius
// in mesh cells (GRID=16) and how hard the occlusion darkens the ambient.
const AO_RADIUS_CELLS: f32 = 2.5;
const AO_STRENGTH: f32 = 0.85;

// Elevation in metres at a DEM UV. The texture stores decoded heights
// (Rg16Float — the ingest codec already resolved encoding + no-data), so a
// sample IS the elevation; no per-fragment decode.
fn elev_at(uv: vec2<f32>) -> f32 {
    return textureSampleLevel(dem_tex, samp, uv, 0.0).r;
}

// One AO ring tap: the clamped horizon tangent (rise/run) of a neighbour. Only
// neighbours HIGHER than the centre occlude (positive rise); a uniform slope
// has one side up and the other down, so it averages to ~0 and open hillsides
// stay lit — only genuine concavities accumulate occlusion. `center_m` is the
// centre elevation in metres, `run_world` the horizontal step in world units.
fn ao_tap(uv: vec2<f32>, center_m: f32, run_world: f32, zscale: f32) -> f32 {
    let rise = (elev_at(uv) - center_m) * zscale;
    return clamp(rise / max(run_world, 1.0e-6), 0.0, 1.0);
}

struct VertexInput {
    // Unit-quad corner, in [0, 1].
    corner: vec2<f32>,
    // Skirt depth as a fraction of tile world-size (0 for grid verts). The
    // perimeter curtain verts share an edge vertex's xy + UV but hang down in
    // world-z by this fraction, covering mixed-LOD T-junction cracks.
    skirt: f32,
};

struct InstanceInput {
    // Where this tile lives in world space.
    world_origin: vec2<f32>,
    world_size: f32,
    // Where this tile samples from in the bound basemap texture (for
    // parent fallback: sample a sub-rect of an ancestor's texture).
    uv_origin: vec2<f32>,
    uv_size: f32,
    // Per-instance alpha multiplier — used to fade newly-loaded
    // tiles in over their parent-fallback ancestor.
    alpha: f32,
    // Sub-UV into the bound DEM texture. When the DEM is the basemap's
    // own tile, this is `(halo_uv, halo_uv, 1 - 2*halo_uv)`. When the
    // DEM is an ancestor, this narrows the sampled window to the
    // basemap tile's slice of the ancestor's coverage.
    dem_uv_origin: vec2<f32>,
    dem_uv_size: f32,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) tex_uv: vec2<f32>,
    @location(1) alpha: f32,
    // World-space surface normal from the DEM gradient (for sun
    // shading). (0,0,1) when terrain is flat.
    @location(2) normal: vec3<f32>,
    // `1 - exp(-dist·density)` aerial-perspective blend factor, 0..1.
    @location(3) haze: f32,
    // World-xy in the camera-relative (RTC) frame — used by the fragment
    // shader to sample the cast-shadow grid.
    @location(4) world_xy: vec2<f32>,
    // Displaced world-z (terrain height) — used by the fragment shader for
    // height-based valley fog (mist pools in the low ground).
    @location(5) world_z: f32,
    // Cheap per-vertex ambient occlusion in [0,1] (1 = open sky, →0 = boxed in
    // by surrounding higher terrain). Sampled from the DEM ring in the vertex
    // shader and smoothly interpolated; darkens the ambient/sky-fill term so
    // valley floors, gully bottoms and cliff bases sit in soft shade.
    @location(6) ao: f32,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> VertexOutput {
    let index_count = arrayLength(&mesh_indices);
    let v = mesh_indices[index % index_count];
    let in = VertexInput(vec2<f32>(mesh[3u * v], mesh[3u * v + 1u]), mesh[3u * v + 2u]);
    let at = 11u * (index / index_count + instance);
    let inst = InstanceInput(
        vec2<f32>(instances[at], instances[at + 1u]),
        instances[at + 2u],
        vec2<f32>(instances[at + 4u], instances[at + 5u]),
        instances[at + 6u],
        instances[at + 3u],
        vec2<f32>(instances[at + 7u], instances[at + 8u]),
        instances[at + 9u],
    );
    let world = inst.world_origin + in.corner * inst.world_size;

    // Sample the DEM at this vertex using the per-instance sub-UV.
    // `dem_uv_origin + corner * dem_uv_size` lands within the bound
    // DEM tile's non-halo interior. When the bind is the basemap's
    // own tile, the sub-UV spans the full interior; when the bind
    // is an ancestor, only the basemap's slice of it.
    let dem_uv = inst.dem_uv_origin + in.corner * inst.dem_uv_size;
    let elev_m = elev_at(dem_uv);
    let zscale = globals.meters_to_world * globals.exaggeration;
    // Skirt verts hang straight down from the displaced surface by a fraction
    // of the tile's world size — a vertical curtain backing mixed-LOD cracks.
    // Earth-curvature droop: distant ground bends below the tangent plane by
    // `curvature_coeff · s²` (s = horizontal distance from the camera centre,
    // which is the RTC origin, so `dot(world, world)`).
    // Skirt: drop a fixed RELIEF depth (≈300 m in world-z), NOT a fraction of the
    // tile's world size. `0.5·world_size` is fine for a fine tile but is hundreds
    // of km for a coarse far tile — giant curtains that flicker as the LOD set
    // shifts. A bounded relief covers the mixed-LOD seam cracks at every level.
    let skirt_drop = in.skirt * 600.0 * zscale;
    let world_z = elev_m * zscale
        - skirt_drop
        - globals.curvature_coeff * dot(world, world);

    var out: VertexOutput;
    out.clip_position = camera.view_proj * vec4<f32>(world, world_z, 1.0);
    out.tex_uv = inst.uv_origin + in.corner * inst.uv_size;
    out.alpha = inst.alpha;

    // Surface normal from the DEM gradient, sampled one mesh-cell to
    // each side (GRID=16 → cell = 1/16 of the tile). The horizontal
    // step in world units is `cell·world_size`; the vertical is the
    // decoded-elevation delta scaled to world z. cross(tangent_x,
    // tangent_y) ∝ (-dz/dx, -dz/dy, 1).
    if (globals.terrain_lit > 0.5) {
        let cell = 1.0 / 16.0;
        let euv = inst.dem_uv_size * cell;
        let ew = inst.world_size * cell;
        let hx = (elev_at(dem_uv + vec2<f32>(euv, 0.0)) - elev_at(dem_uv - vec2<f32>(euv, 0.0))) * zscale;
        let hy = (elev_at(dem_uv + vec2<f32>(0.0, euv)) - elev_at(dem_uv - vec2<f32>(0.0, euv))) * zscale;
        out.normal = normalize(vec3<f32>(-hx, -hy, 2.0 * ew));

        // Cheap ambient occlusion: an 8-tap DEM ring at AO_RADIUS_CELLS. Each
        // tap adds the clamped rise of a HIGHER neighbour, so concavities (valley
        // floors, gully bottoms, cliff bases) accumulate occlusion while open
        // slopes and ridges stay near 1. Coarse per-vertex, smoothly interpolated.
        let ru = inst.dem_uv_size * (AO_RADIUS_CELLS / 16.0);
        let run = inst.world_size * (AO_RADIUS_CELLS / 16.0);
        let dd = ru * 0.70710678;
        var occ_sum = ao_tap(dem_uv + vec2<f32>(ru, 0.0), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(-ru, 0.0), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(0.0, ru), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(0.0, -ru), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(dd, dd), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(-dd, dd), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(dd, -dd), elev_m, run, zscale);
        occ_sum = occ_sum + ao_tap(dem_uv + vec2<f32>(-dd, -dd), elev_m, run, zscale);
        out.ao = clamp(1.0 - (occ_sum / 8.0) * AO_STRENGTH, 0.0, 1.0);
    } else {
        out.normal = vec3<f32>(0.0, 0.0, 1.0);
        out.ao = 1.0;
    }

    // Atmospheric distance coloration is computed per-fragment from the
    // horizontal distance (`world_xy`) — see `apply_aerial`. `out.haze` is unused
    // now; kept at 0 so the varying layout is unchanged.
    out.haze = 0.0;
    out.world_xy = world;
    out.world_z = world_z;
    return out;
}

// Volumetric aerial perspective -- analytic EXPONENTIAL HEIGHT FOG (the
// Wenzel/Frostbite closed form), not a screen-space depth veil. The haze is a
// physical low-lying band whose density decays exponentially with altitude
// (scale height HAZE_SCALE_HEIGHT_M). We integrate that density along the whole
// eye->fragment ray to get an optical depth tau, then coloration = 1-exp(-tau).
// Why this reads as a VOLUME the terrain sits inside, not a filter:
//   * A grazing ray skimming a low valley/fjord stays in the dense band for its
//     whole length -> large tau -> strong haze.
//   * A ray to a peak climbs out of the band -> small tau -> the mountain stands
//     clear of the valley haze behind/below it. (Valleys > peaks, as expected.)
//   * The foreground (short ray) accumulates little -> always crisp.
//   * From high above (zoomed way out) the camera sits ABOVE the band, so
//     exp(-eye_z/H) ~ 0 and only the distant low horizon hazes -- no nadir veil.
//   * globals.haze_density is the PITCH gate: 0 looking straight down / on the
//     flat 2D map, ramping in only when gazing toward the horizon.
// The analytic integral of exp(-h/H) from eye to fragment along a straight ray:
//   tau = SIGMA * L * (exp(-cz/H) - exp(-pz/H)) / (pz - cz)     [limit: SIGMA*L/H*exp(-cz/H)]
// where cz/pz are eye/fragment altitudes and L the ray length; H cancels the
// vertical exaggeration (both cz and H carry zscale), so the band is true metres.
const HAZE_SCALE_HEIGHT_M: f32 = 1200.0; // e-folding altitude of the haze band
const HAZE_SIGMA: f32 = 0.13;            // extinction per (ray-length / rise) unit -- clear mountain air
const HAZE_MAX: f32 = 0.72;              // cap (coloration, never a whiteout)
fn apply_aerial(rgb: vec3<f32>, world_xy: vec2<f32>, world_z: f32) -> vec3<f32> {
    let gate = globals.haze_density;              // pitch gate (0 looking down / 2D)
    if (gate <= 0.0) {
        return rgb;
    }
    let zscale = globals.meters_to_world * globals.exaggeration;
    let k = 1.0 / max(HAZE_SCALE_HEIGHT_M * zscale, 1.0e-9); // 1/H in world units
    let cz = globals.eye_world.z;                 // eye altitude (world units)
    let pz = max(world_z, 0.0);                    // fragment altitude (clamp curvature droop)
    let l = length(vec3<f32>(world_xy, world_z) - globals.eye_world);
    let ec = exp(-cz * k);
    let ep = exp(-pz * k);
    let dz = pz - cz;
    var tau: f32;
    if (abs(dz) > 1.0) {
        tau = HAZE_SIGMA * l * (ec - ep) / dz;
    } else {
        tau = HAZE_SIGMA * l * k * ec;             // pz ~= cz: density ~ constant over the ray
    }
    let amt = gate * (1.0 - exp(-max(tau, 0.0))) * HAZE_MAX;
    if (amt <= 0.0) {
        return rgb;
    }
    let low_sun = 1.0 - smoothstep(0.10, 0.45, globals.sun_dir.z);
    let view_dir = normalize(world_xy - globals.eye_world.xy);
    let sun_align = dot(view_dir, normalize(globals.sun_dir.xy + vec2<f32>(1.0e-6)));
    let glow = pow(max(sun_align, 0.0), 4.0) * low_sun;
    let tint = mix(globals.haze_color, globals.light_color, glow * 0.6);
    return mix(rgb, tint, amt);
}

// Laid over what is beneath (Run's `over`): what straight-alpha blending drew.
fn premultiplied(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(c.rgb * c.a, c.a);
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let s = textureSample(tile_tex, samp, in.tex_uv);

    // Sun-shadow relief shading is gated to "sun mode" (terrain_lit) so the plain
    // 2D→3D switch doesn't darken the scene. Atmospheric distance haze is NOT
    // gated — it's an always-on depth cue in 3D. `in.haze` is 0 on the flat 2D
    // map (density is pitch-gated), so untilted views stay untouched.
    if (globals.terrain_lit < 0.5) {
        let rgb = apply_aerial(s.rgb, in.world_xy, in.world_z);
        return premultiplied(vec4<f32>(rgb, s.a * in.alpha));
    }

    // Lambertian relief shading. The ambient floor keeps shadowed
    // faces readable; the sunlit term carries the sky's warm tint.
    let n = normalize(in.normal);
    let ndl = clamp(dot(n, globals.sun_dir), 0.0, 1.0);

    // Cast shadows: march the terrain heightfield from this fragment toward the
    // sun. If any upstream cell pokes above the grazing ray, this fragment is
    // occluded. Done per-pixel every frame → sharp edges + stable under pan (no
    // precomputed low-res visibility texture). `occ` ∈ [0, strength]: a shadowed
    // fragment loses the direct sun term AND some ambient skylight (AO), so it
    // reads as a clear dark shadow, never fully black.
    var occ = 0.0;
    if (globals.shadow_strength > 0.0) {
        let sxy = globals.sun_dir.xy;
        let lxy = length(sxy);
        // No meaningful cast shadows with the sun at/below the horizon or at the
        // zenith — and only march where the heightfield actually covers us.
        if (lxy > 1.0e-4 && globals.sun_dir.z > 1.0e-3) {
            let suv0 = (in.world_xy - globals.shadow_origin) * globals.shadow_inv_size;
            // `over` (max height the relief pokes above the grazing sun ray) and
            // `hit_k` (which step hit) are hoisted so the edge AA below runs in
            // UNIFORM control flow — `fwidth` is only valid once the per-fragment
            // bounds check has closed. Out-of-field fragments keep over=0 → no
            // shadow.
            var over = 0.0;
            var hit_k = 0.0;
            if (suv0.x >= 0.0 && suv0.y >= 0.0 && suv0.x <= 1.0 && suv0.y <= 1.0) {
                let dir = sxy / lxy;
                let tan_alt = globals.sun_dir.z / lxy;        // world-z rise per world-xy
                let step = globals.shadow_texel_world;
                let rise = tan_alt * step;                    // rise per march step
                let h0 = height_bilinear(suv0);
                // Start bias: lift the grazing ray above the LOCAL surface before
                // testing, so the near field doesn't self-shadow into acne (the comb
                // of stripes over gentle ground). The lift clears the relief the ray
                // would otherwise skim — `step*slope` (relief per step, from the
                // smooth normal) plus the ray's own rise, times a few steps.
                let slope = length(n.xy) / max(n.z, 0.05);
                let bias = (step * slope + rise) * SHADOW_BIAS_STEPS;
                // ONE jittered march (interleaved-gradient dither, screen-locked).
                // A single tap halves the per-fragment shadow cost vs the old 2-tap
                // supersample — the dominant sun-mode expense over a big retina
                // viewport. The discrete-step/coarse-heightfield comb the second tap
                // smoothed is instead dissolved by the analytic `fwidth` penumbra
                // widening below (which tracks the on-screen shadow-edge speed), so
                // the soft look survives at ~half the texture-march work.
                let j0 = ign(floor(in.clip_position.xy));
                let m0 = march_shadow(in.world_xy, dir, step, rise, h0, bias, j0);
                over = m0.x;
                hit_k = m0.y;
            }
            // Contact hardening: the penumbra widens with the occluder's distance
            // (a far ridge throws a soft edge, a nearby lip a crisp one). Pushed
            // harder than a pure stencil so long evening shadows go soft + diffuse
            // (which is also how low-sun shadows really read, lost in scattered
            // light) — this is what dissolves the residual finger-comb at distance.
            let soft_art = max(globals.shadow_softness, 1.0e-7)
                * (1.0 + 14.0 * hit_k / f32(SHADOW_STEPS));
            // Analytic screen-space antialiasing: widen the penumbra to at least
            // cover one pixel's worth of variation in `over`. This is what turns
            // the per-pixel march noise (from the dither + step quantisation) and
            // thin-ridge shadow slivers into smooth soft edges instead of dotted,
            // jagged lines — `fwidth` is the 2×2-quad screen-space derivative, so
            // the softening tracks how fast the shadow boundary moves on screen at
            // any zoom. Near-free (one derivative, no extra marching).
            let soft = max(soft_art, fwidth(over) * 2.5);
            occ = smoothstep(0.0, soft, over) * globals.shadow_strength;
        }
    }
    // Split light into warm direct sun and cool sky-fill. A cast shadow removes
    // the direct sun entirely but keeps most of the skylight (open terrain isn't a
    // sealed crevice — the blue sky still lights it), so shadows stay luminous and
    // cool rather than a crushed flat-grey wash. The sky tint is a subtle pull
    // toward the horizon hue.
    // Gate the direct sun by the sun being above the horizon — without this the
    // N·L term keeps lighting slopes that face a just-below-horizon sun, so night
    // never goes properly dark. Fades over the horizon for a smooth dusk.
    // Baked horizon AO (world-locked field) where it covers this fragment, with
    // a soft fade to the cheap per-vertex AO at the field's edge (no seam). The
    // baked field is finer + multi-directional; the per-vertex term backstops the
    // far field beyond the assembled region. `textureSampleLevel` (explicit LOD)
    // is used so the sample is legal in this data-dependent branch.
    var ao = in.ao;
    if (globals.shadow_inv_size > 0.0) {
        let auv = (in.world_xy - globals.shadow_origin) * globals.shadow_inv_size;
        if (auv.x >= 0.0 && auv.y >= 0.0 && auv.x <= 1.0 && auv.y <= 1.0) {
            let occ_baked = textureSampleLevel(ao_tex, samp, auv, 0.0).r;
            let baked = clamp(1.0 - occ_baked * AO_STRENGTH, 0.0, 1.0);
            let edge = min(min(auv.x, 1.0 - auv.x), min(auv.y, 1.0 - auv.y));
            ao = mix(in.ao, baked, smoothstep(0.0, 0.06, edge));
        }
    }

    let sun_up = smoothstep(-0.04, 0.04, globals.sun_dir.z);
    let direct_amt = (1.0 - globals.ambient) * ndl * (1.0 - occ) * sun_up;
    // Skylight (the ambient/indirect term) is occluded BOTH by the per-vertex
    // AO (boxed-in concavities) and, a little, by cast shadow (a shadowed pocket
    // also sees less open sky). Direct sun is warm (`light_color`); the sky-fill
    // is the same brightness pulled toward the cool atmosphere hue, so shadows
    // and cavities read as cool ambient light rather than a flat grey wash —
    // the core of the more "atmospheric" look.
    let ambient_amt = globals.ambient * ao * (1.0 - 0.25 * occ);
    let sky_fill = mix(globals.light_color, globals.haze_color, 0.35);
    // Per-basemap brightness lift (e.g. dark satellite) before lighting, so it
    // reads under the same sun/ambient that suits bright topo.
    let base_rgb = s.rgb * globals.basemap_gain;
    var rgb = base_rgb * (ambient_amt * sky_fill + direct_amt * globals.light_color);

    let zscale = max(globals.meters_to_world * globals.exaggeration, 1.0e-9);
    let elev_m = in.world_z / zscale;

    // --- Selective valley fog: smooth, world-locked, low ground only -----
    // Reconstruct the ABSOLUTE world-xy (in.world_xy is camera-relative, which
    // would pin the fog to the screen) so the fog stays welded to the terrain as
    // the camera pans. A large, low-frequency smooth field then decides WHICH low
    // areas hold fog — broad and puffy, a non-uniform *presence* rather than a
    // high-frequency patchwork. The field crawls slowly with time.
    let world_abs = in.world_xy + globals.cam_origin;
    let feat = max(FOG_FEATURE_M * globals.meters_to_world, 1.0e-12);
    let drift = vec2<f32>(1.0, 0.4) * (FOG_DRIFT_M * globals.time * globals.meters_to_world);
    let presence = smooth_field((world_abs + drift) / feat);
    // Only the upper part of the field's range becomes fog → broad swaths stay
    // clear, some valleys fill, with soft edges (no hard patch borders).
    let sel = smoothstep(FOG_SELECT_LO, FOG_SELECT_HI, presence);
    // Low ground only: full at/below FOG_FLOOR_M, gone above FOG_TOP_M, smooth between.
    let low = 1.0 - smoothstep(FOG_FLOOR_M, FOG_TOP_M, elev_m);
    // Subtle by day (it's mainly a distance + dawn/dusk effect, not a daytime
    // ground veil); thickens into warm valley mist as the sun nears the horizon;
    // gone deep at night.
    let tod = 0.22 + 0.78 * exp(-globals.sun_dir.z * globals.sun_dir.z * 12.0);
    let fog_amt = clamp(sel * low * tod * FOG_STRENGTH, 0.0, 0.72);
    // Mist colour tracks the time-of-day horizon hue; the lift toward white
    // scales with daylight so night mist stays dark instead of glowing grey.
    let mist_color = mix(globals.haze_color, vec3<f32>(1.0), 0.35 * globals.ambient);
    rgb = mix(rgb, mist_color, fog_amt);

    // Atmospheric coloration of the far distance (see `apply_aerial`). Same call
    // the non-lit 3D path uses, so it's identical with or without sun shading.
    rgb = apply_aerial(rgb, in.world_xy, in.world_z);

    return premultiplied(vec4<f32>(rgb, s.a * in.alpha));
}
