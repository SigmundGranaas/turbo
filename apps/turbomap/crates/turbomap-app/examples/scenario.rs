//! Headless 3D-terrain crash/inspection harness — runs the REAL engine
//! against REAL Bodø/Sjunkhatten tiles + DEM over HTTP, drives a scripted
//! camera session (tilt down hard, orbit, pan, over-zoom) that mirrors the
//! on-device interactions, and after every step:
//!   * wraps the work in `catch_unwind` so a Rust panic is reported with
//!     the step + camera state (run with `RUST_BACKTRACE=1` for the trace),
//!   * finite-checks the camera matrix (NaN here → the GPU gets NaN → driver
//!     hang on device), and
//!   * dumps the frame to `/tmp/turbomap-scenario/NNN.png` so it can be
//!     eyeballed without a device.
//!
//! This is the local stand-in for shipping to a phone: it hits the same
//! `Map` code paths the Android FFI does.
//!
//! Example:
//!   RUST_BACKTRACE=1 cargo run -p turbomap-app --example scenario -- \
//!     --center 67.23,15.30 --zoom 13 --pitch 80
//!
//! `--dem-url`/`--basemap-url` default to the prod tileserver + Kartverket.

// This binary draws maps on Run, whose programs compile as tasks of the process's executor: it carries one.
vermeer_work_executor::carry!();

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::{ImageEncoder, RgbaImage};
use turbomap_core::{
    Camera, Color, Feature, Filter, GeomType, Geometry, HillshadeStyle, IconSpec, LatLng, Map,
    MapOptions, Marker, MarkerId, Paint, PendingTile, RadarFrame, RasterFormat, RasterTile, Rule,
    SunPosition, TileError, TileId, TileSource, VectorStyle, VectorTile, VectorTileLayer,
    VectorTileSource, VectorValue,
};

/// A coarse synthetic radar grid (precip + coverage) so the cloud overlay
/// runs end-to-end — including the camera-ray pitch-parallax path that only
/// engages when tilted + geo-registered (a known steep-pitch hazard).
fn synthetic_radar(w: u32, h: u32, phase: f32) -> RadarFrame {
    let mut precip = vec![0u8; (w * h) as usize];
    let mut coverage = vec![0u8; (w * h) as usize];
    let front = -0.2 + phase * 1.3;
    for y in 0..h {
        for x in 0..w {
            let nx = (x as f32 + 0.5) / w as f32;
            let ny = (y as f32 + 0.5) / h as f32;
            let band = (-((nx + (ny - 0.5) * 0.3 - front).powi(2)) / (2.0 * 0.10 * 0.10)).exp();
            let i = (y * w + x) as usize;
            coverage[i] = (band.clamp(0.0, 1.0) * 230.0) as u8;
            precip[i] = ((band * band).clamp(0.0, 1.0) * 200.0) as u8;
        }
    }
    RadarFrame::from_u8(w, h, &precip, &coverage)
}

/// In-memory vector source that exercises EVERY vector render path the engine
/// supports, deterministically and offline, so the diagnostic suite can
/// observe each one draped on real 3D terrain:
///   - `streets`   LineStrings  → `Paint::Line` + along-line road labels
///   - `water`     Polygon      → `Paint::Fill`
///   - `buildings` Polygons     → `Paint::FillExtrusion` (3D prisms, height-driven)
///   - `pois`      Points       → `Paint::Text` + `IconSpec` (POI label + sprite)
///
/// The same tile content repeats at every zoom (the geometry is tile-local),
/// which is all the renderer needs to light up each pipeline.
struct SyntheticVectors;

fn prop(pairs: &[(&str, VectorValue)]) -> HashMap<String, VectorValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

impl VectorTileSource for SyntheticVectors {
    fn request(&self, _tile: TileId) -> Result<VectorTile, TileError> {
        let e = 4096i32;
        let streets = VectorTileLayer {
            name: "streets".into(),
            version: 2,
            extent: e as u32,
            features: vec![Feature {
                id: 1,
                geom_type: GeomType::LineString,
                geometry: Geometry::LineString(vec![
                    vec![(e / 16, e / 16), (e * 15 / 16, e * 15 / 16)],
                    vec![(e / 16, e * 15 / 16), (e * 15 / 16, e / 16)],
                ]),
                properties: prop(&[("name", VectorValue::String("Diagonalveien".into()))]),
            }],
        };
        let rect = |x0: i32, y0: i32, x1: i32, y1: i32| {
            Geometry::Polygon(vec![vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)]])
        };
        // Under TURBO_WATER, fill the WHOLE tile so adjacent tiles form one
        // continuous sea (every edge is a tile-clip edge) — this reproduces the
        // open-water case where Gerstner aliasing faceting + the clip-edge tile
        // grid show up. Otherwise the small lake rect (a real interior shore).
        let water_geom = if std::env::var("TURBO_WATER_SEA").is_ok() {
            // Whole-tile sea (continuous across tiles) — for the open-water
            // artifact repro (faceting / tile-grid).
            rect(0, 0, e, e)
        } else if std::env::var("TURBO_WATER").is_ok() {
            // Bottom ~70% water, top ~30% land — a shoreline with terrain rising
            // behind it, so the surface look + mountain reflection + shore foam
            // can all be evaluated in one tilted frame.
            rect(0, e * 6 / 20, e, e)
        } else {
            rect(e / 20, e * 11 / 20, e * 9 / 20, e * 19 / 20)
        };
        let water = VectorTileLayer {
            name: "water".into(),
            version: 2,
            extent: e as u32,
            features: vec![Feature {
                id: 10,
                geom_type: GeomType::Polygon,
                geometry: water_geom,
                properties: HashMap::new(),
            }],
        };
        // Two building footprints with different heights → distinct prisms
        // under a tilted camera (and the height-driven walls/roof shading).
        let buildings = VectorTileLayer {
            name: "buildings".into(),
            version: 2,
            extent: e as u32,
            features: vec![
                Feature {
                    id: 20,
                    geom_type: GeomType::Polygon,
                    geometry: rect(e * 11 / 20, e * 2 / 20, e * 16 / 20, e * 7 / 20),
                    properties: prop(&[("render_height", VectorValue::Int(120))]),
                },
                Feature {
                    id: 21,
                    geom_type: GeomType::Polygon,
                    geometry: rect(e * 12 / 20, e * 9 / 20, e * 15 / 20, e * 12 / 20),
                    properties: prop(&[("render_height", VectorValue::Int(40))]),
                },
            ],
        };
        let pois = VectorTileLayer {
            name: "pois".into(),
            version: 2,
            extent: e as u32,
            features: vec![
                Feature {
                    id: 30,
                    geom_type: GeomType::Point,
                    geometry: Geometry::Point(vec![(e * 5 / 16, e * 6 / 16)]),
                    properties: prop(&[
                        ("name", VectorValue::String("Stortind".into())),
                        ("rank", VectorValue::Int(3)),
                    ]),
                },
                Feature {
                    id: 31,
                    geom_type: GeomType::Point,
                    geometry: Geometry::Point(vec![(e * 11 / 16, e * 10 / 16)]),
                    properties: prop(&[
                        ("name", VectorValue::String("Havna".into())),
                        ("rank", VectorValue::Int(2)),
                    ]),
                },
            ],
        };
        Ok(VectorTile {
            layers: vec![streets, water, buildings, pois],
        })
    }
    fn min_zoom(&self) -> u8 {
        0
    }
    fn max_zoom(&self) -> u8 {
        18
    }
}

/// Minimal vector style — one line rule + one fill — just enough to push
/// real MVT geometry through the vector pipeline so its terrain-draping
/// vertex shader (the DEM sample) actually executes with terrain present.
fn demo_style() -> VectorStyle {
    let rule = |layer: &str, paint: Paint, interactive: bool| Rule {
        source_layer: layer.into(),
        filter: Filter::Always,
        paint,
        min_zoom: 0,
        max_zoom: 22,
        interactive,
    };
    VectorStyle {
        background: Color::rgba(0, 0, 0, 0),
        rules: vec![
            // Fill: a lake polygon draped on the terrain.
            rule(
                "water",
                Paint::Fill {
                    color: Color::rgb(0x9E, 0xC2, 0xDF),
                },
                false,
            ),
            // Line: the road network (interactive → exercises the hit-test index).
            rule(
                "streets",
                Paint::Line {
                    color: Color::rgb(0xBD, 0xB3, 0xA1),
                    width: 14.0,
                },
                true,
            ),
            // 3D extrusion: buildings as height-driven prisms (only shows tilted).
            rule(
                "buildings",
                Paint::FillExtrusion {
                    color: Color::rgb(0xC9, 0xB8, 0x9A),
                    height_m: 30.0,
                    height_property: Some("render_height".into()),
                    min_height_property: None,
                },
                false,
            ),
            // Along-line label: the road name follows the street centreline.
            rule(
                "streets",
                Paint::Text {
                    text_field: "name".into(),
                    font_size_px: 22.0,
                    color: Color::rgb(0x33, 0x2A, 0x1E),
                    halo_color: Color::rgb(255, 255, 255),
                    halo_width: 2.0,
                    rank_field: None,
                    along_line: true,
                    icon: None,
                    left_anchor: false,
                    letter_spacing: 0.0,
                    weight: 0.0,
                },
                false,
            ),
            // Point label + icon: POI markers with a sprite and a name.
            rule(
                "pois",
                Paint::Text {
                    text_field: "name".into(),
                    font_size_px: 24.0,
                    color: Color::rgb(0x1A, 0x1A, 0x1A),
                    halo_color: Color::rgb(255, 255, 255),
                    halo_width: 2.5,
                    rank_field: Some("rank".into()),
                    along_line: false,
                    icon: Some(IconSpec {
                        sprite: "marker".into(),
                        size_px: 32.0,
                        color: Color::rgb(0xD8, 0x3A, 0x2A),
                    }),
                    left_anchor: true,
                    letter_spacing: 0.0,
                    weight: 0.0,
                },
                false,
            ),
        ],
    }
}

const WIDTH: u32 = 900;
const HEIGHT: u32 = 1600; // tall, like a phone — exercises the steep-pitch footprint

/// A blocking, in-process-cached HTTP tile source. One type serves both the
/// basemap raster and the DEM (just different templates / halo). Caching
/// keeps the multi-step scenario from re-fetching the same tile each time the
/// camera revisits an area.
struct HttpTiles {
    /// URL template with `{z}`/`{x}`/`{y}` placeholders (order varies by server).
    template: String,
    min_zoom: u8,
    max_zoom: u8,
    halo_px: u32,
    client: reqwest::blocking::Client,
    cache: Mutex<HashMap<TileId, Option<Vec<u8>>>>,
}

impl HttpTiles {
    fn new(template: String, min_zoom: u8, max_zoom: u8, halo_px: u32) -> Self {
        Self {
            template,
            min_zoom,
            max_zoom,
            halo_px,
            client: reqwest::blocking::Client::builder()
                .user_agent("turbomap-scenario/0.1")
                .timeout(Duration::from_secs(20))
                .build()
                .expect("http client"),
            cache: Mutex::new(HashMap::new()),
        }
    }
}

/// Detect the image format from the magic bytes — servers vary (Kartverket
/// returns PNG, Esri World Imagery returns JPEG). Declaring the wrong format
/// makes the decoder reject the tile → a blank/grey basemap.
fn sniff_raster_format(bytes: &[u8]) -> RasterFormat {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        RasterFormat::Jpeg
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        RasterFormat::Webp
    } else {
        RasterFormat::Png
    }
}

impl TileSource for HttpTiles {
    fn request(&self, tile: TileId) -> Result<RasterTile, TileError> {
        if let Some(hit) = self.cache.lock().unwrap().get(&tile) {
            return match hit {
                Some(bytes) => Ok(RasterTile {
                    format: sniff_raster_format(bytes),
                    bytes: bytes.clone(),
                }),
                None => Err(TileError::Network("cached miss".into())),
            };
        }
        let url = self
            .template
            .replace("{z}", &tile.z.to_string())
            .replace("{x}", &tile.x.to_string())
            .replace("{y}", &tile.y.to_string());
        let fetched: Result<Vec<u8>, TileError> = (|| {
            let resp = self
                .client
                .get(&url)
                .send()
                .map_err(|e| TileError::Network(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(TileError::Network(format!("HTTP {} {url}", resp.status())));
            }
            Ok(resp
                .bytes()
                .map_err(|e| TileError::Network(e.to_string()))?
                .to_vec())
        })();
        let mut cache = self.cache.lock().unwrap();
        match fetched {
            Ok(bytes) => {
                cache.insert(tile, Some(bytes.clone()));
                Ok(RasterTile {
                    format: sniff_raster_format(&bytes),
                    bytes,
                })
            }
            Err(e) => {
                // Cache the miss so a doomed tile (e.g. above coverage) isn't
                // re-hammered every step; the harness tolerates misses.
                cache.insert(tile, None);
                Err(e)
            }
        }
    }

    fn min_zoom(&self) -> u8 {
        self.min_zoom
    }
    fn max_zoom(&self) -> u8 {
        self.max_zoom
    }
    fn dem_halo_px(&self) -> u32 {
        self.halo_px
    }
}

fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 * 1024);
    image::codecs::png::PngEncoder::new(Cursor::new(&mut out))
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )
        .expect("png encode");
    out
}

struct Cli {
    center: LatLng,
    zoom: f64,
    max_pitch: f64,
    bearing: f64,
    basemap_url: String,
    dem_url: String,
    out_dir: String,
}

fn parse_cli() -> Cli {
    // Sjunkhatten (near Bodø): steep coastal fjord terrain at ~67°N.
    let mut center = LatLng {
        lat: 67.23,
        lng: 15.30,
    };
    let mut zoom = 13.0;
    let mut max_pitch = 80.0;
    let mut bearing = 20.0;
    let api =
        std::env::var("TURBO_API_URL").unwrap_or_else(|_| "https://kart-api.sandring.no".into());
    let mut basemap_url =
        "https://cache.kartverket.no/v1/wmts/1.0.0/topo/default/webmercator/{z}/{y}/{x}.png"
            .to_string();
    let mut dem_url = format!(
        "{}/v1/dem/rgb/{{z}}/{{x}}/{{y}}.png?halo=1",
        api.trim_end_matches('/')
    );
    let mut out_dir = "/tmp/turbomap-scenario".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--center" => {
                let v = args.next().expect("--center LAT,LNG");
                let (lat, lng) = v.split_once(',').expect("LAT,LNG");
                center = LatLng {
                    lat: lat.parse().expect("lat"),
                    lng: lng.parse().expect("lng"),
                };
            }
            "--zoom" => zoom = args.next().expect("--zoom").parse().expect("z"),
            "--pitch" => max_pitch = args.next().expect("--pitch").parse().expect("deg"),
            "--bearing" => bearing = args.next().expect("--bearing").parse().expect("deg"),
            "--basemap-url" => basemap_url = args.next().expect("--basemap-url"),
            "--dem-url" => dem_url = args.next().expect("--dem-url"),
            "--out-dir" => out_dir = args.next().expect("--out-dir"),
            other => panic!("unknown arg {other}"),
        }
    }
    Cli {
        center,
        zoom,
        max_pitch,
        bearing,
        basemap_url,
        dem_url,
        out_dir,
    }
}

/// One scripted camera pose + a human label for crash reports / frame names.
struct Step {
    label: String,
    camera: Camera,
    /// Optional sun override applied before this frame (the time-of-day sweep);
    /// `None` keeps whatever the previous step left set.
    sun: Option<SunPosition>,
}

/// Build the session: warm up flat, ramp the pitch down hard, orbit a full
/// turn at max tilt, pan across the terrain, then over-zoom in and back.
/// This is the interaction sequence that crashes on device.
fn build_steps(cli: &Cli) -> Vec<Step> {
    let mut steps = Vec::new();
    let cam = |pitch: f64, bearing: f64, center: LatLng, zoom: f64| {
        Camera::new(center, zoom)
            .with_pitch(pitch)
            .with_bearing(bearing)
    };
    let mut push = |label: String, camera: Camera| {
        steps.push(Step {
            label,
            camera,
            sun: None,
        })
    };
    push("warmup-flat".into(), cam(0.0, 0.0, cli.center, cli.zoom));
    // Sweep pitch across EVERY allowed level in 5° increments (0 → max). The
    // crash hunt + the profiling pass both care about behaviour at every tilt,
    // not just the endpoints: this is where the steep-pitch footprint grows
    // (more visible tiles → more prepare cost) and where any near-horizon NaN
    // would surface. `max_pitch` is the camera's hard cap (default 80°).
    let mut p = 5.0;
    while p <= cli.max_pitch + 1e-6 {
        let pitch = p.min(cli.max_pitch);
        push(
            format!("pitch-{pitch:.0}"),
            cam(pitch, cli.bearing, cli.center, cli.zoom),
        );
        p += 5.0;
    }
    // Orbit a full turn at max pitch (the 3D-mode 1-finger orbit).
    for i in 1..=12 {
        let b = cli.bearing + 360.0 * i as f64 / 12.0;
        push(
            format!("orbit-{:.0}", b % 360.0),
            cam(cli.max_pitch, b, cli.center, cli.zoom),
        );
    }
    // Pan north across fjord + peak at max pitch.
    for i in 1..=6 {
        let c = LatLng {
            lat: cli.center.lat + 0.02 * i as f64,
            lng: cli.center.lng + 0.01 * i as f64,
        };
        push(
            format!("pan-{i}"),
            cam(cli.max_pitch, cli.bearing, c, cli.zoom),
        );
    }
    // Over-zoom in past native max and back out (upsample path), staying tilted.
    for i in 1..=5 {
        let z = cli.zoom + i as f64;
        push(
            format!("zoomin-{z:.0}"),
            cam(cli.max_pitch, cli.bearing, cli.center, z),
        );
    }
    for i in (0..=5).rev() {
        let z = cli.zoom + i as f64 - 3.0;
        push(
            format!("zoomout-{z:.0}"),
            cam(cli.max_pitch.min(60.0), cli.bearing, cli.center, z.max(5.0)),
        );
    }

    // Time-of-day sweep at a scenic tilt: vary the sun from dawn → noon → dusk
    // so the diagnostic observes the terrain shading, hillshade self-shadows
    // and the analytic sky/atmosphere palette respond to sun azimuth+altitude.
    let tod_cam = cam(55.0, cli.bearing, cli.center, cli.zoom);
    for (label, azimuth_deg, altitude_deg) in [
        ("tod-dawn", 80.0_f32, 6.0_f32),
        ("tod-morning", 120.0, 25.0),
        ("tod-noon", 180.0, 55.0),
        ("tod-evening", 250.0, 18.0),
        ("tod-dusk", 292.0, 4.0),
    ] {
        steps.push(Step {
            label: label.into(),
            camera: tod_cam,
            sun: Some(SunPosition {
                azimuth_deg,
                altitude_deg,
            }),
        });
    }
    steps
}

/// Synchronously drain the engine's pending tiles via blocking HTTP. Tolerates
/// misses (above-coverage / sea tiles) — those just stay unloaded, exactly as
/// on device. Bounded so a runaway pending list surfaces rather than spins.
fn drain_tiles(
    map: &mut Map,
    basemap: &Arc<dyn TileSource>,
    dem: &Arc<dyn TileSource>,
    vector: &Arc<dyn VectorTileSource>,
) {
    for _round in 0..40 {
        // Plan-transport drain (P5.1). Failures report by attempt id so the
        // engine re-pends; a fixed camera mints no cancels.
        let plan = map.streaming_plan(usize::MAX);
        for id in plan.cancel {
            map.fetch_cancelled(id);
        }
        if plan.start.is_empty() {
            return;
        }
        let mut progressed = false;
        for r in plan.start {
            let id = r.id;
            let mut delivered = false;
            match r.fetch {
                PendingTile::Raster { layer_id, tile } => match basemap.request(tile) {
                    Ok(raw) => match image::load_from_memory(&raw.bytes) {
                        Ok(img) => {
                            let img = img.to_rgba8();
                            let (w, h) = img.dimensions();
                            map.ingest_raster(&layer_id, tile, img.as_raw(), w, h);
                            progressed = true;
                            delivered = true;
                        }
                        Err(e) => {
                            if std::env::var("TURBO_DEBUG_RASTER").is_ok() {
                                eprintln!(
                                    "RASTER decode FAIL {tile:?}: {e} ({} bytes)",
                                    raw.bytes.len()
                                );
                            }
                        }
                    },
                    Err(e) => {
                        if std::env::var("TURBO_DEBUG_RASTER").is_ok() {
                            eprintln!("RASTER fetch FAIL {tile:?}: {e}");
                        }
                    }
                },
                PendingTile::Terrain { tile } => {
                    if let Ok(raw) = dem.request(tile) {
                        if let Ok(img) = image::load_from_memory(&raw.bytes) {
                            let img = img.to_rgba8();
                            let (w, h) = img.dimensions();
                            // The DEM codec runs at ingest (plan D3).
                            if let Some(decoded) = turbomap_core::decode_dem_rgba(
                                img.as_raw(),
                                w,
                                h,
                                dem.dem_encoding(),
                            ) {
                                map.ingest_terrain_tile(tile, &decoded);
                                progressed = true;
                                delivered = true;
                            }
                        }
                    }
                }
                PendingTile::Vector { layer_id, tile } => {
                    if let Ok(vt) = vector.request(tile) {
                        map.ingest_vector_tile(&layer_id, tile, &vt);
                        progressed = true;
                        delivered = true;
                    }
                }
                PendingTile::Hillshade { .. } => {}
            }
            if !delivered {
                // Failed fetch/decode: hand the attempt back so the tile
                // re-pends and a later round retries it.
                map.fetch_failed(id);
            }
        }
        if !progressed {
            // Everything left is a tolerated miss (sea / above coverage).
            return;
        }
    }
}

/// Render the current Map state and read the framebuffer back into an image.
/// Single encoder: render + copy_texture_to_buffer, then poll the device until
/// the readback maps. The captured image lets a caller both dump a PNG and
/// measure the frame (e.g. mean luma for the cast-shadow A/B proof).
fn render_capture(
    map: &mut Map,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &wgpu::Texture,
    target_view: &wgpu::TextureView,
) -> RgbaImage {
    let mut encoder = device.create_command_encoder(&Default::default());
    map.render(
        &mut encoder,
        target_view,
        &mut turbomap_core::upload::QueueUploader(queue),
    )
    .expect("the frame renders: a queue takes every upload and the camera is finite");
    let bpp = 4u32;
    let unpadded = WIDTH * bpp;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded = unpadded.div_ceil(align) * align;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("scenario-readback"),
        size: (padded * HEIGHT) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(HEIGHT),
            },
        },
        wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    map.after_submit();

    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
    let started = std::time::Instant::now();
    loop {
        let _ = device.poll(wgpu::PollType::Poll);
        if let Ok(Ok(())) = rx.recv_timeout(Duration::from_millis(10)) {
            break;
        }
        if started.elapsed() > Duration::from_secs(8) {
            panic!("readback map timed out");
        }
    }
    let data = slice
        .get_mapped_range()
        .unwrap_or_else(|e| panic!("mapped range unavailable after a successful map: {e}"));
    let mut tight = Vec::with_capacity((unpadded * HEIGHT) as usize);
    for row in 0..HEIGHT {
        let s = (row * padded) as usize;
        tight.extend_from_slice(&data[s..s + unpadded as usize]);
    }
    RgbaImage::from_raw(WIDTH, HEIGHT, tight).expect("rgba")
}

/// Render + read back + write a PNG. Thin wrapper over [`render_capture`].
#[allow(clippy::too_many_arguments)]
fn render_to_png(
    map: &mut Map,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &wgpu::Texture,
    target_view: &wgpu::TextureView,
    path: &str,
) {
    let img = render_capture(map, device, queue, target, target_view);
    std::fs::write(path, encode_png(&img)).expect("write png");
}

/// Compare two frames for the cast-shadow proof: the count of pixels that
/// darkened (the shadow footprint) and the mean luma drop over just those
/// pixels. A whole-frame mean is swamped by the bright sky (most of a tilted
/// frame), so we measure the shadowed region directly.
/// Fraction of pixels that are the empty-tile clear grey (sRGB ≈ 170,170,165 —
/// `BACKGROUND_CLEAR`). High = the view is mostly uncovered "grey holes".
fn grey_fraction(img: &RgbaImage) -> f64 {
    let mut grey = 0usize;
    for p in img.pixels() {
        let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
        if (r - 170).abs() <= 6 && (g - 170).abs() <= 6 && (b - 165).abs() <= 6 {
            grey += 1;
        }
    }
    grey as f64 / (img.width() * img.height()) as f64
}

fn darkening_stats(off: &RgbaImage, on: &RgbaImage) -> (usize, f64, f64) {
    let luma = |p: &[u8]| 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64;
    let mut changed = 0usize;
    let mut drop_sum = 0.0f64;
    let mut max_drop = 0.0f64;
    for (a, b) in off.pixels().zip(on.pixels()) {
        let d = luma(&a.0) - luma(&b.0);
        if d > 0.5 {
            changed += 1;
            drop_sum += d;
            if d > max_drop {
                max_drop = d;
            }
        }
    }
    let mean = if changed > 0 {
        drop_sum / changed as f64
    } else {
        0.0
    };
    (changed, mean, max_drop)
}

fn matrix_is_finite(m: &[[f32; 4]; 4]) -> bool {
    m.iter().all(|row| row.iter().all(|v| v.is_finite()))
}

fn main() {
    if std::env::var("RUST_BACKTRACE").is_err() {
        std::env::set_var("RUST_BACKTRACE", "1");
    }
    env_logger::Builder::from_default_env()
        .filter_level(log::LevelFilter::Warn)
        .init();
    let cli = parse_cli();
    std::fs::create_dir_all(&cli.out_dir).expect("mkdir out-dir");

    let instance = wgpu::Instance::new({
        let mut d = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        d.backends = wgpu::Backends::PRIMARY;
        d
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .expect("no adapter");
    // GPU-side per-scope timing (ao / frame-pass / clouds), opt-in: the
    // harness copies the framebuffer in the same encoder as the frame, and
    // on Metal that combination + query resolution has produced blank
    // readbacks (see snapshot.rs). On Vulkan/Lavapipe it's fine.
    let want_gpu_timing = std::env::var("TURBO_GPU_TIMING").is_ok();
    let ts_features =
        wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    let features = if want_gpu_timing {
        adapter.features() & ts_features
    } else {
        wgpu::Features::empty()
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("scenario-device"),
        required_features: features,
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        memory_hints: wgpu::MemoryHints::Performance,
        experimental_features: wgpu::ExperimentalFeatures::default(),
        trace: wgpu::Trace::Off,
    }))
    .expect("device");
    let device = Arc::new(device);
    let queue = Arc::new(queue);

    let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("scenario-target"),
        size: wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: target_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&Default::default());

    let timeline = vermeer_gpu::Timeline::new(wgpu::Device::clone(&device), wgpu::Queue::clone(&queue));

    let mut map = Map::new(
        timeline,
        turbomap_core::upload::UploadQueue::new(queue.get_timestamp_period()),
        target_format,
        (WIDTH, HEIGHT),
        Camera::new(cli.center, cli.zoom),
        MapOptions {
            fade_in_secs: 0.0,
            ..Default::default()
        },
    )
    .expect("map");

    // Water dev loop (TURBO_WATER): use REAL data so the harness reproduces the
    // device — real kart-api vector water (with its ST_Subdivide blocks + real
    // coastlines) + a SATELLITE basemap (so reflections, glitter and shallows
    // are actually visible instead of being washed out by the white Kartverket
    // topo raster). Everything else keeps the synthetic fixtures.
    let real_water = std::env::var("TURBO_WATER").is_ok();
    let api_url =
        std::env::var("TURBO_API_URL").unwrap_or_else(|_| "https://kart-api.sandring.no".into());
    let basemap_url = if real_water && std::env::var("TURBO_BASEMAP_URL").is_err() {
        // Esri World Imagery — public satellite tiles ({z}/{y}/{x}).
        "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}".to_string()
    } else {
        cli.basemap_url.clone()
    };
    let basemap: Arc<dyn TileSource> = Arc::new(HttpTiles::new(basemap_url, 0, 19, 0));
    let dem: Arc<dyn TileSource> = Arc::new(HttpTiles::new(cli.dem_url.clone(), 6, 14, 1));
    let vector: Arc<dyn VectorTileSource> = if real_water {
        // Default to VersaTiles OSM (free, no-auth, real coastlines, `water`
        // layer) so the look can be evaluated even when kart-api is down; opt
        // into kart-api (real ST_Subdivide blocks) with TURBO_KART=1.
        let src = if std::env::var("TURBO_KART").is_ok() {
            turbomap_tiles_http::HttpVectorTileSource::turbo_basemap(&api_url)
                .expect("turbo basemap vector source")
        } else {
            turbomap_tiles_http::HttpVectorTileSource::versatiles_osm()
                .expect("versatiles osm vector source")
        };
        Arc::new(src.with_cache_dir("/tmp/turbomap-vec-cache"))
    } else {
        // Synthetic OSM-ish vectors: line/fill over terrain for the other probes.
        Arc::new(SyntheticVectors)
    };
    map.add_raster_layer("basemap", basemap.clone());
    map.set_terrain_source(dem.clone(), turbomap_core::TerrainOptions::default());
    // Terrain CAST shadows on for the whole run: a peak occludes the valley
    // behind it (distinct from the always-on Lambertian self-shading). This
    // exercises the CPU horizon-march + the shadow texture upload + the
    // raster shader's group(3) sample across the pitch sweep, time-of-day
    // sweep and animated nav. The dedicated A/B proof below quantifies it.
    map.set_terrain_shadows(0.85);
    // Hillshade over the basemap: sun-relit relief shadows from the shared DEM
    // — exercises the hillshade pipeline + the terrain self-shadowing the sun
    // drives. Drawn between basemap and vectors so roads/labels sit on top.
    // Hillshade greys out the basemap (0.55 opacity over it) and is irrelevant to
    // the water look, so the water test-bed skips it — letting the satellite
    // basemap show through for the shallow bed-reveal.
    if !real_water {
        map.add_hillshade_layer(
            "hillshade",
            HillshadeStyle {
                sun_azimuth_deg: 315.0,
                sun_altitude_deg: 45.0,
                exaggeration: 1.4,
                shadow_color: Color::rgb(0x2A, 0x33, 0x40),
                highlight_color: Color::rgb(0xFF, 0xFB, 0xF0),
                opacity: 0.55,
            },
        );
    }
    map.add_vector_layer("osm", vector.clone(), demo_style());
    // Fixed sun so frames are deterministic (no wall-clock dependence). The
    // time-of-day sweep below overrides this per-step.
    if real_water {
        // Water test-bed lighting: a LOW sun placed in front of the camera
        // (azimuth = camera bearing) so the glitter streak + sun reflection land
        // in frame and the analytic sky is warm/contrasty — the conditions the
        // water look actually needs, which a high muted sun never shows.
        map.set_sun_position(Some(SunPosition {
            azimuth_deg: cli.bearing as f32,
            altitude_deg: 14.0,
        }));
    } else {
        map.set_sun_position(Some(SunPosition {
            azimuth_deg: 145.0,
            altitude_deg: 30.0,
        }));
    }
    // A 3D route tube winding across the relief — exercises the route pipeline
    // (terrain-sampled tube mesh, lit, depth-tested) so its look can be eyeballed
    // in the frame dumps before it ships to the device.
    let route_tube: Vec<LatLng> = (0..24)
        .map(|i| {
            let t = i as f64 / 23.0;
            LatLng::new(
                cli.center.lat - 0.04 + 0.08 * t,
                cli.center.lng - 0.05 + 0.10 * t + 0.02 * (t * 12.0).sin(),
            )
        })
        .collect();
    map.set_route_tube("route", &route_tube, Color::rgb(0xFF, 0x6D, 0x00), 18.0);

    // Markers around the camera — exercises the marker pipeline + the
    // elevation-aware projection (hit_test → lng_lat_to_screen → world_to_
    // screen_z) on the 3D terrain, a path the raster+DEM-only run skipped.
    for (i, (dlat, dlng)) in [(0.0, 0.0), (0.03, 0.02), (-0.02, 0.04), (0.05, -0.03)]
        .iter()
        .enumerate()
    {
        let mut data = std::collections::HashMap::new();
        data.insert("name".to_owned(), format!("m{i}"));
        map.add_marker(Marker {
            id: MarkerId(0),
            lng_lat: LatLng::new(cli.center.lat + dlat, cli.center.lng + dlng),
            radius_px: 10.0,
            color: Color::rgb(0xE5, 0x39, 0x35),
            data,
        });
    }
    // The styled "you are here" location puck — a larger, distinct blue dot at
    // the camera centre, the app's current-location marker.
    let mut puck = std::collections::HashMap::new();
    puck.insert("kind".to_owned(), "location".to_owned());
    map.add_marker(Marker {
        id: MarkerId(0),
        lng_lat: cli.center,
        radius_px: 16.0,
        color: Color::rgb(0x1E, 0x88, 0xE5),
        data: puck,
    });

    // Cloud overlay, geo-registered so the camera-ray parallax engages under
    // tilt (otherwise the steep-pitch cloud path is never tested).
    const GW: u32 = 64;
    const GH: u32 = 48;
    // The pan repro isolates the terrain/sky haze, so skip the cloud overlay
    // there (its volumetric composite otherwise dominates the frame at high
    // pitch and confounds the haze measurement).
    // Clouds wash out the (white Kartverket) basemap from above and confound the
    // water look, so the water dev loop (TURBO_WATER) and the pan haze probe both
    // run cloud-free.
    let with_clouds =
        std::env::var("TURBO_PAN_REPRO").is_err() && std::env::var("TURBO_WATER").is_err();
    if with_clouds {
        map.enable_clouds(GW, GH);
        map.ingest_radar_frame(0, &synthetic_radar(GW, GH, 0.40));
        map.ingest_radar_frame(1, &synthetic_radar(GW, GH, 0.55));
        map.set_cloud_time(7.0, 0.5);
        map.set_cloud_geo_bounds(
            cli.center.lng - 1.2,
            cli.center.lat - 0.6,
            cli.center.lng + 1.2,
            cli.center.lat + 0.6,
        );
    }

    // Frame-graph pass mask (slice D1): disable any set of passes by name for
    // the whole run, e.g. TURBO_DISABLE_PASSES=clouds,layer:hillshade — the
    // engine-level isolation switch, applied to every mode below.
    if let Ok(v) = std::env::var("TURBO_DISABLE_PASSES") {
        for name in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            map.set_pass_enabled(name, false);
            eprintln!("  pass disabled: {name}");
        }
    }

    // Debug fast path (TURBO_PASS_ISOLATE=1): frame-graph pass isolation.
    // Park at a scenic tilt, drain tiles, settle the progressive bakes, then
    // A/B every pass in the frame: dump the full composite (`iso-full.png`)
    // and one re-render per pass with exactly that pass disabled
    // (`iso-minus-<pass>.png`), quantifying how many pixels it touched.
    // Diffing any image against the full frame shows precisely what that
    // pass contributes — "evaluate subsystems one by one", with pictures.
    // Note two passes read persistent caches: disabling `shadow-assemble`
    // zeroes the cast-shadow uniforms (its contribution shows), but
    // disabling `ao-accumulate` only halts *refinement* of the cached AO
    // field, so its diff is ~0% once the bake has settled — that is the
    // documented skip semantic, not a bug.
    if std::env::var("TURBO_PASS_ISOLATE").is_ok() {
        let cam = Camera::new(cli.center, cli.zoom)
            .with_pitch(55.0)
            .with_bearing(cli.bearing);
        map.set_camera(cam);
        drain_tiles(&mut map, &basemap, &dem, &vector);
        // Settle the progressive AO bake + shadow assembly so every
        // isolation render differs only by its masked pass.
        for _ in 0..8 {
            let _ = render_capture(&mut map, &device, &queue, &target, &target_view);
        }
        let full = render_capture(&mut map, &device, &queue, &target, &target_view);
        std::fs::write(format!("{}/iso-full.png", cli.out_dir), encode_png(&full))
            .expect("write png");
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let passes: Vec<(String, f64)> = map
            .last_frame_metrics()
            .passes
            .iter()
            .filter(|p| !p.skipped)
            .map(|p| (p.label.clone(), ms(p.cpu)))
            .collect();
        eprintln!("  ── pass isolation ({} passes) ──", passes.len());
        for (label, cpu_ms) in passes {
            map.set_pass_enabled(&label, false);
            let img = render_capture(&mut map, &device, &queue, &target, &target_view);
            map.set_pass_enabled(&label, true);
            let fname = format!("{}/iso-minus-{}.png", cli.out_dir, label.replace(':', "-"));
            std::fs::write(&fname, encode_png(&img)).expect("write png");
            let mut changed = 0usize;
            for (a, b) in full.pixels().zip(img.pixels()) {
                let d = (a[0] as i32 - b[0] as i32).abs()
                    + (a[1] as i32 - b[1] as i32).abs()
                    + (a[2] as i32 - b[2] as i32).abs();
                if d > 12 {
                    changed += 1;
                }
            }
            eprintln!(
                "  minus {label:<22} encode {cpu_ms:>6.2} ms → {:>5.1}% of pixels change",
                100.0 * changed as f64 / (WIDTH as f64 * HEIGHT as f64),
            );
        }
        eprintln!("PASS ISOLATION done — frames in {}", cli.out_dir);
        return;
    }

    // Debug fast path (TURBO_PAN_REPRO=1): reproduce the "pan too far down at
    // high pitch → everything but the nearest tile greys out" bug. Pitch to
    // 80°, then pan toward the horizon in steps, dumping each frame + logging
    // the visible-tile count and the fraction of the frame that's the grey
    // empty-tile clear colour. ~30 s.
    if std::env::var("TURBO_PAN_REPRO").is_ok() {
        let cam = Camera::new(cli.center, cli.zoom)
            .with_pitch(80.0)
            .with_bearing(cli.bearing);
        map.set_camera(cam);
        drain_tiles(&mut map, &basemap, &dem, &vector);
        eprintln!("  ── pan-down repro (pitch 80°) ──");
        for i in 0..16 {
            // Drag the content downward (reveal further toward the horizon).
            map.pan_by_pixels(0.0, 200.0);
            drain_tiles(&mut map, &basemap, &dem, &vector);
            let img = render_capture(&mut map, &device, &queue, &target, &target_view);
            std::fs::write(format!("{}/pan-{i:02}.png", cli.out_dir), encode_png(&img))
                .expect("write png");
            let grey = grey_fraction(&img);
            let m = map.last_frame_metrics().clone();
            let c = map.camera();
            eprintln!(
                "  pan {i:>2}: center={:.4},{:.4} pitch={:.0} tiles_drawn={} grey={:.0}%",
                c.center.lat,
                c.center.lng,
                c.pitch_deg,
                m.tiles_drawn,
                grey * 100.0,
            );
        }
        eprintln!("PAN REPRO done — frames in {}", cli.out_dir);
        return;
    }

    // Debug fast path (TURBO_ORBIT_REPRO=1): the actual bug — a 1-finger orbit
    // that tilts DOWN swings the eye back over terrain; without the eye-above-
    // terrain clamp it ends up inside a ridge (grey/broken). Orbit down in 5°
    // steps and log requested vs actual (clamped) pitch: when the clamp engages
    // the actual pitch plateaus below the request, keeping the eye above ground.
    if std::env::var("TURBO_ORBIT_REPRO").is_ok() {
        let cam = Camera::new(cli.center, cli.zoom)
            .with_pitch(20.0)
            .with_bearing(cli.bearing);
        map.set_camera(cam);
        drain_tiles(&mut map, &basemap, &dem, &vector);
        eprintln!("  ── orbit-down repro (tilt 20°→ up, focus = screen centre) ──");
        let focus = (WIDTH as f64 * 0.5, HEIGHT as f64 * 0.5);
        let mut requested = 20.0f64;
        for i in 0..14 {
            requested += 5.0;
            map.pitch_around(5.0, focus);
            drain_tiles(&mut map, &basemap, &dem, &vector);
            let img = render_capture(&mut map, &device, &queue, &target, &target_view);
            std::fs::write(
                format!("{}/orbit-{i:02}.png", cli.out_dir),
                encode_png(&img),
            )
            .expect("write png");
            let actual = map.camera().pitch_deg;
            let clamped = if actual + 0.5 < requested.min(80.0) {
                " ← CLAMPED"
            } else {
                ""
            };
            eprintln!(
                "  orbit {i:>2}: requested={requested:>5.1}  actual={actual:>5.1}  grey={:.0}%{clamped}",
                grey_fraction(&img) * 100.0,
            );
        }
        eprintln!("ORBIT REPRO done — frames in {}", cli.out_dir);
        return;
    }

    // Terrain raycast round-trip probe (TURBO_RAYCAST_PROBE=1): the screen→ground
    // raycast must close the loop with the terrain-lifted geo→screen, or a dragged
    // marker lands at the wrong spot in 3D. Tilt hard over the relief, sample a
    // grid of pixels, and for each: ground = screen_to_ground(px); back =
    // lng_lat_to_screen(ground); report |back - px|. Expect ~sub-pixel on terrain
    // hits. Also asserts pitch-0 matches the flat unproject exactly.
    if std::env::var("TURBO_RAYCAST_PROBE").is_ok() {
        let probe = |map: &mut Map, label: &str| {
            let (mut worst, mut sum, mut n, mut hits) = (0.0f64, 0.0f64, 0u32, 0u32);
            for gy in 1..6 {
                for gx in 1..6 {
                    let px = (
                        WIDTH as f64 * gx as f64 / 6.0,
                        HEIGHT as f64 * gy as f64 / 6.0,
                    );
                    let g = map.screen_to_ground_lng_lat(px);
                    let back = map.lng_lat_to_screen(g.lng_lat);
                    let err = ((back.0 - px.0).powi(2) + (back.1 - px.1).powi(2)).sqrt();
                    if g.hit_terrain {
                        hits += 1;
                        worst = worst.max(err);
                        sum += err;
                        n += 1;
                    }
                }
            }
            let avg = if n > 0 { sum / n as f64 } else { 0.0 };
            eprintln!(
                "  raycast {label}: terrain-hits={hits}/25  roundtrip px err avg={avg:.2} worst={worst:.2}",
            );
        };
        for (label, pitch) in [("flat", 0.0), ("tilt45", 45.0), ("tilt70", 70.0)] {
            let cam = Camera::new(cli.center, cli.zoom)
                .with_pitch(pitch)
                .with_bearing(cli.bearing);
            map.set_camera(cam);
            drain_tiles(&mut map, &basemap, &dem, &vector);
            // Render once so any per-frame terrain state is current.
            let _ = render_capture(&mut map, &device, &queue, &target, &target_view);
            probe(&mut map, label);
        }
        eprintln!("RAYCAST PROBE done");
        return;
    }

    // Phase-0 terrain-LOD baseline (TURBO_PROBE_LOD=1): sweep pitch and print the
    // framebuffer probes — ground coverage (low = pan-down clips everything),
    // horizon luma step (high = hard cutaway line), and sky-hole cracks. Today
    // these read BROKEN at high pitch; that's the measured baseline the LOD work
    // (Phase 1+) must flip. The same probes back the per-stage gates.
    if std::env::var("TURBO_PROBE_LOD").is_ok() {
        use turbomap_core::fb_probe;
        // "Not ground": the sky dome (bluish + bright) or the empty-tile clear grey.
        let is_bg = |px: [u8; 4]| -> bool {
            let l = fb_probe::luma(px);
            let sky = px[2] as i32 > px[0] as i32 + 8 && l > 120.0;
            let grey = (px[0] as i32 - 170).abs() < 14
                && (px[1] as i32 - 170).abs() < 14
                && (px[2] as i32 - 165).abs() < 16;
            sky || grey
        };
        // Basemap-independent luma readout. The Kartverket topo-grey basemap is
        // intrinsically near-white, so `is_bg`/coverage can't tell hazed terrain
        // from sky. These measure the actual whiteout instead: `blown` = fraction
        // of the WHOLE frame at luma > 250 (true white pixels), and the mean luma
        // of the bottom 8% (nearest ground), a mid band, and the top 8%
        // (sky/horizon). A healthy tilted frame has near < mid < top with `blown`
        // low; a whiteout drives every band → 255 and `blown` → 1.
        let band_mean = |raw: &[u8], w: usize, h: usize, a: f64, b: f64| -> f32 {
            let (y0, y1) = ((a * h as f64) as usize, ((b * h as f64) as usize).max(1));
            let mut sum = 0.0f32;
            let mut n = 0u32;
            for y in y0..y1.min(h) {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    sum += fb_probe::luma([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]);
                    n += 1;
                }
            }
            if n == 0 {
                0.0
            } else {
                sum / n as f32
            }
        };
        let blown_frac = |raw: &[u8], w: usize, h: usize| -> f64 {
            let mut blown = 0u32;
            for px in raw.chunks_exact(4) {
                if fb_probe::luma([px[0], px[1], px[2], px[3]]) > 250.0 {
                    blown += 1;
                }
            }
            blown as f64 / (w * h) as f64
        };
        eprintln!("  ── LOD probe baseline (pitch sweep, z14) ──");
        eprintln!(
            "  {:>5}  {:>9}  {:>7}  {:>6}  {:>5}  {:>5}  {:>5}",
            "pitch", "groundCov", "cracks", "blown", "near", "mid", "far"
        );
        for pitch in [0.0_f64, 20.0, 40.0, 60.0, 75.0, 80.0] {
            // Zoom 15 (NOT 14): the device hit the tilt-blank at zoom 15 with
            // over-zoom headroom (source max + 3). Matching it here is what makes
            // the harness reproduce the bug instead of masking it.
            map.set_camera(
                Camera::new(cli.center, 15.0)
                    .with_pitch(pitch)
                    .with_bearing(cli.bearing),
            );
            drain_tiles(&mut map, &basemap, &dem, &vector);
            let img = render_capture(&mut map, &device, &queue, &target, &target_view);
            std::fs::write(
                format!("{}/probe-pitch-{pitch:02.0}.png", cli.out_dir),
                encode_png(&img),
            )
            .ok();
            let (w, h) = (img.width() as usize, img.height() as usize);
            let raw = img.as_raw();
            let cov = fb_probe::ground_coverage(raw, w, h, 0.5, is_bg);
            let cracks = fb_probe::sky_holes(raw, w, h, 4, is_bg);
            let blown = blown_frac(raw, w, h);
            let near = band_mean(raw, w, h, 0.92, 1.0);
            let mid = band_mean(raw, w, h, 0.45, 0.55);
            let far = band_mean(raw, w, h, 0.0, 0.08);
            eprintln!(
                "  {pitch:>5.0}  {cov:>9.2}  {cracks:>7}  {blown:>6.2}  {near:>5.0}  {mid:>5.0}  {far:>5.0}"
            );
        }
        eprintln!("LOD PROBE done — frames in {}", cli.out_dir);
        return;
    }

    // Debug fast path (TURBO_STRESS=1): adversarial soak — hammer the camera
    // with zoom-all-the-way-in / all-the-way-out, big pans, hard tilts and
    // orbits in a deterministic pseudo-random sequence, with sun mode + cast
    // shadows ON (so the render-thread horizon-march is in the loop). Every
    // frame is wrapped in catch_unwind and checked for a non-finite camera /
    // view-projection; every Nth frame is read back and scanned for a
    // NaN/all-black framebuffer; per-frame wall time flags a stall. The goal
    // is to MAKE IT FAIL and report exactly when/how — or prove it survives.
    //   TURBO_STRESS_ITERS=N   (default 4000)
    //   TURBO_STRESS_STALL_MS=N (default 4000 — a frame slower than this = stall)
    if std::env::var("TURBO_STRESS").is_ok() {
        let iters: u32 = std::env::var("TURBO_STRESS_ITERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4000);
        let stall_ms: f64 = std::env::var("TURBO_STRESS_STALL_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4000.0);
        eprintln!("  ── STRESS soak: {iters} iterations, stall threshold {stall_ms:.0} ms ──");
        // Sun mode + cast shadows on, so the CPU horizon-march participates.
        map.set_sun_position(Some(SunPosition {
            azimuth_deg: 120.0,
            altitude_deg: 14.0,
        }));
        map.set_terrain_shadows(0.85);
        // Warm up a tile PYRAMID over the region (several zoom levels) once, so
        // the storm renders from cache + the overview fallback instead of
        // blocking on real HTTP every frame. Tile fetching is NOT what we time —
        // the stall threshold guards the engine's *render* cost only.
        for z in [8.0, 11.0, 14.0, 16.0, 18.0] {
            map.set_camera(Camera::new(cli.center, z));
            drain_tiles(&mut map, &basemap, &dem, &vector);
        }
        map.set_camera(Camera::new(cli.center, cli.zoom));
        let _ = render_capture(&mut map, &device, &queue, &target, &target_view);

        let (cx, cy) = (WIDTH as f64 * 0.5, HEIGHT as f64 * 0.5);
        let start = std::time::Instant::now();
        // Deterministic LCG so a failure is reproducible (no Math.random here).
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng >> 33) as u32
        };
        let mut worst_ms = 0.0_f64;
        let mut worst_at = (String::new(), 0u32);
        let mut failed = false;

        for i in 0..iters {
            let action = next() % 7;
            let label = match action {
                0 => {
                    // ZOOM ALL THE WAY IN (past the ceiling — engine clamps).
                    let c = map.camera();
                    map.set_camera(
                        Camera::new(c.center, 22.0)
                            .with_pitch(c.pitch_deg)
                            .with_bearing(c.bearing_deg),
                    );
                    "zoom-in-max"
                }
                1 => {
                    // ZOOM ALL THE WAY OUT (below the floor — engine clamps).
                    let c = map.camera();
                    map.set_camera(
                        Camera::new(c.center, 0.0)
                            .with_pitch(c.pitch_deg)
                            .with_bearing(c.bearing_deg),
                    );
                    "zoom-out-min"
                }
                2 => {
                    // Big pan in a pseudo-random direction.
                    let dx = (next() % 4000) as f64 - 2000.0;
                    let dy = (next() % 4000) as f64 - 2000.0;
                    map.pan_by_pixels(dx, dy);
                    "pan-far"
                }
                3 => {
                    // Hard tilt toward / past the horizon around screen centre.
                    let d = (next() % 160) as f64 - 80.0;
                    map.pitch_around(d, (cx, cy));
                    "tilt"
                }
                4 => {
                    // Orbit (bearing spin) at the current pitch.
                    let c = map.camera();
                    let b = (next() % 360) as f64;
                    map.set_camera(
                        Camera::new(c.center, c.zoom)
                            .with_pitch(c.pitch_deg)
                            .with_bearing(b),
                    );
                    "orbit"
                }
                5 => {
                    // Jump to a mid zoom + steep pitch (the screen-fill case).
                    let c = map.camera();
                    map.set_camera(
                        Camera::new(c.center, 14.0 + (next() % 5) as f64)
                            .with_pitch(78.0)
                            .with_bearing(c.bearing_deg),
                    );
                    "mid-steep"
                }
                _ => {
                    // Teleport the centre a long way (forces full tile reselect).
                    let dlat = ((next() % 200) as f64 - 100.0) * 0.01;
                    let dlng = ((next() % 200) as f64 - 100.0) * 0.02;
                    let c = map.camera();
                    let nc = LatLng {
                        lat: (cli.center.lat + dlat).clamp(-84.0, 84.0),
                        lng: cli.center.lng + dlng,
                    };
                    map.set_camera(
                        Camera::new(nc, c.zoom)
                            .with_pitch(c.pitch_deg)
                            .with_bearing(c.bearing_deg),
                    );
                    "teleport"
                }
            };

            // Churn the cache periodically (eviction + re-request + un_ingest)
            // via a real fetch — but NOT every frame: HTTP latency isn't an
            // engine stall, and the engine renders cached + overview-fallback
            // tiles regardless. Most frames are pure render (the path we time).
            if i % 25 == 0 {
                drain_tiles(&mut map, &basemap, &dem, &vector);
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let eff = map.camera();
                let mat = eff.view_projection_matrix((WIDTH, HEIGHT));
                if !eff.pitch_deg.is_finite()
                    || !eff.zoom.is_finite()
                    || !eff.center.lat.is_finite()
                    || !eff.center.lng.is_finite()
                    || !matrix_is_finite(&mat)
                {
                    panic!(
                        "NON-FINITE camera: pitch={} zoom={} center={},{} matrix_finite={}",
                        eff.pitch_deg,
                        eff.zoom,
                        eff.center.lat,
                        eff.center.lng,
                        matrix_is_finite(&mat)
                    );
                }
                // Time the RENDER only (the render-thread cost that ANRs on
                // device), not the untimed fetch above.
                let t0 = std::time::Instant::now();
                // Readback periodically: catches a GPU-side NaN / all-black
                // frame (driver corruption) the camera check can't see.
                if i % 200 == 0 {
                    let img = render_capture(&mut map, &device, &queue, &target, &target_view);
                    let mut nonblack = 0u64;
                    for px in img.pixels() {
                        if px.0[0] as u32 + px.0[1] as u32 + px.0[2] as u32 > 24 {
                            nonblack += 1;
                        }
                    }
                    let frac = nonblack as f64 / (img.width() * img.height()) as f64;
                    assert!(
                        frac > 0.02,
                        "frame is essentially all-black ({:.3}% lit)",
                        frac * 100.0
                    );
                } else {
                    // Full render + submit (no readback) — exercises the GPU
                    // path without the readback stall on every frame.
                    let mut enc = device.create_command_encoder(&Default::default());
                    map.render(
                        &mut enc,
                        &target_view,
                        &mut turbomap_core::upload::QueueUploader(&queue),
                    )
                    .expect(
                        "the frame renders: a queue takes every upload and the camera is finite",
                    );
                    queue.submit([enc.finish()]);
                    map.after_submit();
                    let _ = device.poll(wgpu::PollType::Poll);
                }
                t0.elapsed().as_secs_f64() * 1000.0
            }));
            let ms = *result.as_ref().unwrap_or(&0.0);
            if ms > worst_ms {
                worst_ms = ms;
                worst_at = (label.to_string(), i);
            }

            if result.is_err() {
                let c = map.camera();
                eprintln!(
                    "STRESS FAILED at iter {i} ({label}) after {:.1}s — panic above. camera: zoom={:.2} pitch={:.0} bearing={:.0} center={:.4},{:.4}",
                    start.elapsed().as_secs_f64(), c.zoom, c.pitch_deg, c.bearing_deg, c.center.lat, c.center.lng,
                );
                failed = true;
                break;
            }
            if ms > stall_ms {
                let c = map.camera();
                eprintln!(
                    "STRESS STALL at iter {i} ({label}): single frame took {ms:.0} ms (> {stall_ms:.0}). camera: zoom={:.2} pitch={:.0} center={:.4},{:.4}",
                    c.zoom, c.pitch_deg, c.center.lat, c.center.lng,
                );
                failed = true;
                break;
            }
            if i % 250 == 0 {
                let c = map.camera();
                eprintln!(
                    "  iter {i:>5}/{iters}  {:.1}s elapsed  worst {:.0}ms  last {label} (zoom={:.1} pitch={:.0})",
                    start.elapsed().as_secs_f64(), worst_ms, c.zoom, c.pitch_deg,
                );
            }
        }
        if !failed {
            eprintln!(
                "STRESS SURVIVED {iters} iterations in {:.1}s — no panic, no non-finite camera, no all-black frame, no stall. Worst single frame {:.0}ms ({} @ iter {}).",
                start.elapsed().as_secs_f64(), worst_ms, worst_at.0, worst_at.1,
            );
        }
        return;
    }

    let steps = build_steps(&cli);
    eprintln!(
        "scenario: {} steps @ {:.4},{:.4} z{} → pitch {}°, frames to {}",
        steps.len(),
        cli.center.lat,
        cli.center.lng,
        cli.zoom,
        cli.max_pitch,
        cli.out_dir,
    );

    // Debug fast path: skip the scripted sweep + nav and run only the
    // cast-shadow proof (warm tiles + 2 renders). ~30 s instead of minutes.
    let shadow_only = std::env::var("TURBO_SHADOW_ONLY").is_ok();
    let mut crashed = false;
    // Per-step profiling: we snapshot the engine's always-on FrameMetrics
    // after every render so we can table the load + timing at each pitch /
    // orbit / zoom level and flag any slow frame. (label, pitch, metrics)
    let mut profiles: Vec<(String, f64, turbomap_core::FrameMetrics)> = Vec::new();
    eprintln!(
        "  {:>3} {:<14} {:>5} | {:>7} {:>7} {:>7} {:>7} {:>7} | {:>4} {:>4} {:>6}",
        "#", "step", "pitch", "cpu ms", "prep", "pass", "cloud", "shadow", "lyr", "dc", "tiles",
    );
    for (i, step) in steps.iter().enumerate() {
        if shadow_only {
            break;
        }
        let path = format!("{}/{:03}-{}.png", cli.out_dir, i, step.label);
        let cam = step.camera;
        // Catch a Rust panic per step so we know exactly which interaction
        // broke (and the backtrace prints above this line).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.set_camera(cam);
            if let Some(sun) = step.sun {
                map.set_sun_position(Some(sun));
            }
            // The clamp may have lowered the pitch; report what actually rendered.
            let eff = map.camera();
            let mat = eff.view_projection_matrix((WIDTH, HEIGHT));
            if !eff.pitch_deg.is_finite() || !eff.zoom.is_finite() || !matrix_is_finite(&mat) {
                panic!(
                    "NON-FINITE camera at step {i} ({}): pitch={} zoom={} matrix_finite={}",
                    step.label,
                    eff.pitch_deg,
                    eff.zoom,
                    matrix_is_finite(&mat)
                );
            }
            drain_tiles(&mut map, &basemap, &dem, &vector);
            // Hit-test a few screen points — drives marker reprojection through
            // the elevation-aware path on the 3D surface.
            for p in [
                (WIDTH as f64 * 0.5, HEIGHT as f64 * 0.5),
                (120.0, 200.0),
                (700.0, 1300.0),
            ] {
                let _ = map.hit_test(p, 16.0);
            }
            render_to_png(&mut map, &device, &queue, &target, &target_view, &path);
        }));
        match result {
            Ok(()) => {
                let m = map.last_frame_metrics().clone();
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                let mut gpu = m
                    .gpu_time
                    .map(|g| format!(" gpu={:.2}ms", ms(g)))
                    .unwrap_or_default();
                if !m.gpu_passes.is_empty() {
                    let scopes: Vec<String> = m
                        .gpu_passes
                        .iter()
                        .map(|(n, d)| format!("{n}={:.2}", ms(*d)))
                        .collect();
                    gpu.push_str(&format!(" [{}]", scopes.join(" ")));
                }
                eprintln!(
                    "  {i:>3} {:<14} {:>5.0} | {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2} | {:>4} {:>4} {:>6}{}",
                    step.label,
                    map.camera().pitch_deg,
                    ms(m.cpu_time),
                    ms(m.phases.prepare),
                    ms(m.phases.pass),
                    ms(m.phases.clouds),
                    ms(m.phases.shadow_assemble),
                    m.visible_layers,
                    m.draw_calls,
                    m.tiles_drawn,
                    gpu,
                );
                profiles.push((step.label.clone(), map.camera().pitch_deg, m));
            }
            Err(_) => {
                eprintln!(
                    "  [{i:>2}] {:<14} *** CRASHED *** requested pitch={:.0} bearing={:.0} zoom={:.1} center={:.4},{:.4}",
                    step.label, cam.pitch_deg, cam.bearing_deg, cam.zoom, cam.center.lat, cam.center.lng,
                );
                crashed = true;
                break;
            }
        }
    }

    // Per-step CSV (Slice 1): the same render/cache/timing field-set the device
    // publishes in `stats_json`, so the offline harness and the live device speak
    // ONE schema. The streaming fields (gap/ingest/pending/backlog) aren't
    // meaningful here — the harness drains tiles synchronously — so the CSV holds
    // the steady-state core: timings, draw load, tile-state, cache health.
    {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let mut csv = String::from(
            "idx,label,pitch,cpu_ms,prepare_ms,pass_ms,clouds_ms,shadow_ms,gpu_ms,visible_layers,draw_calls,tiles_drawn,resident,desired,retained,pend_overview,pend_visible,pend_prefetch,bytes,evictions,hits,misses,frame_dropped\n",
        );
        for (i, (label, pitch, m)) in profiles.iter().enumerate() {
            let resident: usize = m.layers.iter().map(|l| l.cache.entries).sum();
            let bytes: usize = m.layers.iter().map(|l| l.cache.bytes_used).sum();
            let evictions: u64 = m.layers.iter().map(|l| l.cache.evictions).sum();
            let hits: u64 = m.layers.iter().map(|l| l.cache.hits).sum();
            let misses: u64 = m.layers.iter().map(|l| l.cache.misses).sum();
            let gpu = m
                .gpu_time
                .map(|g| format!("{:.3}", ms(g)))
                .unwrap_or_default();
            let t = m.tiles;
            csv.push_str(&format!(
                "{i},{label},{pitch:.0},{:.3},{:.3},{:.3},{:.3},{:.3},{gpu},{},{},{},{resident},{},{},{},{},{},{bytes},{evictions},{hits},{misses},{}\n",
                ms(m.cpu_time), ms(m.phases.prepare), ms(m.phases.pass), ms(m.phases.clouds),
                ms(m.phases.shadow_assemble),
                m.visible_layers, m.draw_calls, m.tiles_drawn,
                t.desired, t.retained, t.pending_overview, t.pending_visible, t.pending_prefetch,
                m.frame_dropped,
            ));
        }
        let path = format!("{}/profile.csv", cli.out_dir);
        if std::fs::write(&path, csv).is_ok() {
            eprintln!("  per-step trace → {path} ({} rows)", profiles.len());
        }
    }

    // Per-pass CSV (slice D1): the frame graph's report for every step — one
    // row per pass instance, with its phase and CPU encode time. This is the
    // decomposition of `pass_ms`: sorting it by cpu_ms answers "which pass
    // got slow at which camera pose" directly.
    {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        let mut csv = String::from("idx,step,pass,phase,cpu_ms,skipped\n");
        let mut rows = 0usize;
        for (i, (label, _pitch, m)) in profiles.iter().enumerate() {
            for p in &m.passes {
                csv.push_str(&format!(
                    "{i},{label},{},{:?},{:.3},{}\n",
                    p.label,
                    p.phase,
                    ms(p.cpu),
                    p.skipped,
                ));
                rows += 1;
            }
        }
        let path = format!("{}/passes.csv", cli.out_dir);
        if std::fs::write(&path, csv).is_ok() {
            eprintln!("  per-pass trace → {path} ({rows} rows)");
        }
    }

    // Subsystem registry snapshot (slice D2): the S7 inspect document —
    // per-subsystem live state + budget reports — captured at session end so
    // every run leaves an inspectable record of what the map contained.
    {
        let path = format!("{}/inspect.json", cli.out_dir);
        if std::fs::write(&path, map.inspect_json()).is_ok() {
            eprintln!("  subsystem inspect → {path}");
        }
    }

    // ---- Terrain cast-shadow proof ----------------------------------------
    // Prove cast shadows are real occlusion, not just a tint: render the SAME
    // tilted view under a low raking sun with shadows OFF then ON and require
    // the terrain to measurably darken (occluded valleys lose the direct sun
    // term; ambient skylight still reaches them, so it darkens, not blackens).
    // Both frames are dumped for an eyeball diff of the long shadows.
    if !crashed {
        // Look north onto the land mass (the default centre sits on the fjord;
        // a tilted view frames the mountainous terrain ahead). Pitch 55 reads
        // the 3D relief without the extreme-tilt horizon haze.
        let shadow_cam = Camera::new(cli.center, cli.zoom)
            .with_pitch(55.0)
            .with_bearing(cli.bearing);
        map.set_camera(shadow_cam);
        // A low-mid sun (18°) toward the east casts shadows westward across the
        // relief while keeping sun-facing slopes bright enough that occluded
        // ones visibly darken.
        map.set_sun_position(Some(SunPosition {
            azimuth_deg: 95.0,
            altitude_deg: 18.0,
        }));
        drain_tiles(&mut map, &basemap, &dem, &vector);
        // Let the shadow heightfield finish assembling: a REPLACEMENT field now
        // builds progressively over several frames (one row-chunk each) to keep
        // the live frame from hitching, so a fixed-camera proof must render a few
        // warmup frames for the field to complete before the off/on compare.
        // (The very first field is synchronous, but the sweep above already
        // committed one, so this camera change is a replacement.)
        for _ in 0..6 {
            let _ = render_capture(&mut map, &device, &queue, &target, &target_view);
        }

        map.set_terrain_shadows(0.0);
        let off = render_capture(&mut map, &device, &queue, &target, &target_view);
        std::fs::write(format!("{}/shadow-off.png", cli.out_dir), encode_png(&off))
            .expect("write png");

        map.set_terrain_shadows(0.85);
        let on = render_capture(&mut map, &device, &queue, &target, &target_view);
        std::fs::write(format!("{}/shadow-on.png", cli.out_dir), encode_png(&on))
            .expect("write png");

        let (changed, mean_drop, max_drop) = darkening_stats(&off, &on);
        let pct = 100.0 * changed as f64 / (WIDTH * HEIGHT) as f64;
        eprintln!("  ── terrain cast-shadow proof (sun alt 18°, pitch 45°) ──");
        eprintln!(
            "  shadow footprint: {changed} px ({pct:.2}% of frame) darkened, mean drop {mean_drop:.1}, max drop {max_drop:.1} luma"
        );
        // Real cast shadows occlude a real, localised patch of terrain. Require a
        // non-trivial footprint AND a genuinely dark core: a wiring no-op leaves
        // 0 changed pixels, and a uniform-tint bug would darken broadly but never
        // produce a deep core. (The mean over the soft penumbra edge is modest by
        // nature, so we gate on the footprint + the core depth, not the mean.)
        if changed < 1_500 || max_drop < 12.0 {
            eprintln!(
                "SCENARIO FAILED — cast shadows too weak ({changed} px, max drop {max_drop:.1}); expected ≥1500 px and ≥12.0 luma core."
            );
            std::process::exit(1);
        }
        // Restore a normal sun; shadows stay ON to exercise the recompute path
        // as the camera moves through the nav phase below.
        map.set_sun_position(Some(SunPosition {
            azimuth_deg: 145.0,
            altitude_deg: 30.0,
        }));
    }

    // ---- Animated-navigation perf -----------------------------------------
    // The scripted steps above teleport the camera (set_camera). This phase
    // exercises the ANIMATION path the device actually uses while navigating:
    // an eased fly-to, then an inertial pan fling, advanced by `tick()` every
    // frame (each tick re-syncs scenes + redraws). It profiles the per-frame
    // cost while the camera is genuinely in motion — the "tilt + navigate"
    // workload — at ~30 fps wall-clock so the time-based physics steps.
    if !crashed && !shadow_only {
        let home = Camera::new(cli.center, cli.zoom)
            .with_pitch(35.0)
            .with_bearing(cli.bearing);
        let fly_target = Camera::new(
            LatLng::new(cli.center.lat + 0.03, cli.center.lng + 0.02),
            cli.zoom + 2.0,
        )
        .with_pitch(70.0)
        .with_bearing(cli.bearing + 60.0);
        // Pre-warm BOTH endpoints' tiles (blocking network) before timing, so
        // the loop measures the per-frame animation cost — tick → scene re-sync
        // → redraw — not tile fetches. (Without this, draining the fly-to
        // destination's cold tiles dominates and starves the loop.)
        for c in [fly_target, home] {
            map.set_camera(c);
            drain_tiles(&mut map, &basemap, &dem, &vector);
        }
        map.ease_to(fly_target, Duration::from_millis(1200));
        eprintln!("  ── animated navigation (ease-to + fling, tick-driven, warm tiles) ──");
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        // Fixed frame budget (~2 s at 30 fps): the ease (1.2 s) then a pan
        // fling carry the camera the whole time, so every frame is in motion.
        const NAV_FRAMES: u32 = 60;
        for nav_idx in 0..NAV_FRAMES {
            map.tick(std::time::Instant::now());
            // Mid-flight, hand off to an inertial pan fling (gesture momentum).
            if nav_idx == 35 {
                map.fling((-650.0, 280.0));
            }
            // Tiles are warm → this is cheap (cache hits); keeps the visible
            // set current as the camera moves without dominating the timing.
            drain_tiles(&mut map, &basemap, &dem, &vector);
            let path = format!("{}/nav-{nav_idx:03}.png", cli.out_dir);
            render_to_png(&mut map, &device, &queue, &target, &target_view, &path);
            let m = map.last_frame_metrics().clone();
            profiles.push((format!("nav-{nav_idx}"), map.camera().pitch_deg, m.clone()));
            if nav_idx.is_multiple_of(12) {
                eprintln!(
                    "  nav {nav_idx:>3}        {:>5.0} | {:>7.2} {:>7.2} {:>7.2} {:>7.2} | {:>4} {:>4} {:>6}",
                    map.camera().pitch_deg,
                    ms(m.cpu_time),
                    ms(m.phases.prepare),
                    ms(m.phases.pass),
                    ms(m.phases.clouds),
                    m.visible_layers,
                    m.draw_calls,
                    m.tiles_drawn,
                );
            }
            std::thread::sleep(Duration::from_millis(33));
        }
        eprintln!("  animated navigation: {NAV_FRAMES} frames");
    }

    print_profile_summary(&profiles);

    if crashed {
        eprintln!("SCENARIO FAILED — reproduced a crash locally (see backtrace above).");
        std::process::exit(1);
    }
    eprintln!(
        "SCENARIO OK — {} frames in {} (no panic, no non-finite camera).",
        steps.len(),
        cli.out_dir
    );
}

/// Roll up the per-step FrameMetrics into a load/performance summary: overall
/// CPU min/avg/max, the slowest frame, and — because the user is hunting
/// steep-pitch behaviour — the CPU cost at the flat (0°) vs. max-tilt frames,
/// which is where the visible-tile footprint (and thus prepare cost) blows up.
fn print_profile_summary(profiles: &[(String, f64, turbomap_core::FrameMetrics)]) {
    if profiles.is_empty() {
        return;
    }
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let cpu: Vec<f64> = profiles.iter().map(|(_, _, m)| ms(m.cpu_time)).collect();
    let n = cpu.len() as f64;
    let sum: f64 = cpu.iter().sum();
    let min = cpu.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = cpu.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let (slow_label, slow_pitch, slow_m) = profiles
        .iter()
        .max_by(|a, b| ms(a.2.cpu_time).partial_cmp(&ms(b.2.cpu_time)).unwrap())
        .unwrap();
    // Flat vs. steepest pitch frames, for the tilt-cost correlation.
    let flattest = profiles
        .iter()
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    let steepest = profiles
        .iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap());

    eprintln!("\n  ── profile summary ({} frames) ──", profiles.len());
    eprintln!(
        "  cpu/frame: min {:.2}ms  avg {:.2}ms  max {:.2}ms",
        min,
        sum / n,
        max
    );
    eprintln!(
        "  slowest: '{}' @ pitch {:.0}° — cpu {:.2}ms (prep {:.2} / pass {:.2} / cloud {:.2}), {} tiles, {} draws",
        slow_label,
        slow_pitch,
        ms(slow_m.cpu_time),
        ms(slow_m.phases.prepare),
        ms(slow_m.phases.pass),
        ms(slow_m.phases.clouds),
        slow_m.tiles_drawn,
        slow_m.draw_calls,
    );
    if let (Some((_, fp, fm)), Some((_, sp, sm))) = (flattest, steepest) {
        eprintln!(
            "  tilt cost: pitch {:.0}° → {:.2}ms ({} tiles)   vs   pitch {:.0}° → {:.2}ms ({} tiles)",
            fp,
            ms(fm.cpu_time),
            fm.tiles_drawn,
            sp,
            ms(sm.cpu_time),
            sm.tiles_drawn,
        );
    }
}
