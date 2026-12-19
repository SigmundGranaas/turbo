//! The plan boundary's behavioural contract (slice B3.2): a plan-driven host
//! walks start → deliver / start → move away → cancel → acknowledge, and the
//! lifecycle table agrees with the legacy bookkeeping at every step. This is
//! the loop the FFI/web hosts adopt in B3.3.
#![cfg(feature = "gpu-tests")]

// This binary draws maps on Run, whose programs compile as tasks of the process's executor: it carries one.
vermeer_work_executor::carry!();

mod common;

use common::SyntheticResolver;
use turbomap_core::map::PendingTile;
use turbomap_core::MapOptions;
use turbomap_engine::{CameraState, LatLng, MapEngine, TurbomapEngine};
use turbomap_golden::{headless, Gpu, TARGET_FORMAT};
use turbomap_scene::{Layer, Paint, Scene, SourceDef};

fn raster_scene() -> Scene {
    let mut scene = Scene::new();
    scene.sources.insert(
        "base".to_string(),
        SourceDef::RasterXyz {
            tiles: vec!["https://example.test/{z}/{x}/{y}.png".to_string()],
            tile_size: 256,
            min_zoom: 0,
            max_zoom: 22,
            attribution: None,
        },
    );
    scene.layers.push(Layer::Raster {
        id: "basemap".to_string(),
        source: "base".to_string(),
        opacity: Paint::Const(1.0),
    });
    scene
}

fn engine(gpu: &Gpu) -> TurbomapEngine {
    TurbomapEngine::new(
        gpu.timeline.clone(),
        turbomap_core::upload::UploadQueue::new(gpu.queue.get_timestamp_period()),
        TARGET_FORMAT,
        (512, 384),
        CameraState::new(LatLng::new(60.39, 5.32), 9.0),
        MapOptions {
            fade_in_secs: 0.0,
            ..Default::default()
        },
        Box::new(SyntheticResolver),
        std::sync::Arc::new(turbomap_core::work::ThreadPool::new(
            "turbomap-decode",
            std::num::NonZeroUsize::new(2).unwrap(),
        )),
    )
    .expect("construct TurbomapEngine")
}

fn gpu_or_skip() -> Option<Gpu> {
    match headless() {
        Some(g) => Some(g),
        None => {
            if std::env::var("REQUIRE_GPU").as_deref() == Ok("1") {
                panic!("REQUIRE_GPU=1 but no wgpu adapter available");
            }
            eprintln!("SKIP: no wgpu adapter available");
            None
        }
    }
}

/// A 1×1 white PNG — enough for `ingest_raster_encoded`.
fn tiny_png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 255, 255, 255]));
    let mut bytes = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Png,
    )
    .expect("encode png");
    bytes
}

#[test]
fn plan_start_deliver_cancel_acknowledge_loop_keeps_the_table_honest() {
    let Some(gpu) = gpu_or_skip() else { return };
    let mut e = engine(&gpu);
    e.apply(raster_scene());

    // 1) First plan: budget-truncated, priority-ordered starts, no cancels.
    let plan = e.streaming_plan(4);
    assert_eq!(plan.start.len(), 4, "budget truncates the start list");
    assert!(plan.cancel.is_empty(), "nothing in flight yet");

    // Re-planning immediately does NOT restart in-flight attempts.
    let replan = e.streaming_plan(64);
    let started: std::collections::HashSet<u64> = plan.start.iter().map(|r| r.id.0).collect();
    assert!(
        replan.start.iter().all(|r| !started.contains(&r.id.0)),
        "a live attempt must not be handed out twice"
    );

    // 2) Deliver one started fetch through the ordinary ingest path — the
    //    delivery completes the attempt (no RequestId plumbing needed yet).
    let png = tiny_png();
    let first = &plan.start[0];
    let PendingTile::Raster { layer_id, tile } = &first.fetch else {
        panic!("raster scene plans raster fetches");
    };
    assert!(e.ingest_raster_encoded(layer_id, *tile, &png));

    // 3) Fail another started fetch: it must re-pend (appear in a later
    //    plan), not vanish.
    let second = plan.start[1].clone();
    e.fetch_failed(second.id);
    let tile_of = |p: &PendingTile| match p {
        PendingTile::Raster { tile, .. } => *tile,
        _ => panic!("raster scene"),
    };
    let failed_tile = tile_of(&second.fetch);
    let replan2 = e.streaming_plan(64);
    assert!(
        replan2
            .start
            .iter()
            .any(|r| tile_of(&r.fetch) == failed_tile),
        "a failed still-wanted fetch re-pends on the next plan"
    );

    // 4) Move the camera far away: the next plan cancels the now-stale
    //    in-flight attempts; acknowledging them empties the cancel list.
    e.set_camera(CameraState::new(LatLng::new(45.0, -70.0), 9.0));
    let far_plan = e.streaming_plan(0);
    assert!(
        !far_plan.cancel.is_empty(),
        "attempts for the abandoned viewport must be cancelled"
    );
    for id in &far_plan.cancel {
        e.fetch_cancelled(*id);
    }
    let acked = e.streaming_plan(0);
    assert!(acked.cancel.is_empty(), "acknowledged cancels don't repeat");
}

/// A DEM tile that arrives after the scene stopped declaring terrain (a
/// fetch that raced a scene edit) is accepted and dropped, as a vector
/// tile for a removed layer is. It used to be decoded under a guessed
/// Terrain-RGB encoding and uploaded as heights no scene asked for.
#[test]
fn a_terrain_tile_for_a_scene_without_terrain_is_dropped_not_decoded() {
    let Some(gpu) = gpu_or_skip() else { return };
    let mut e = engine(&gpu);
    e.apply(raster_scene());
    let before = e.decode_backlog();
    assert!(
        e.ingest_terrain_encoded(turbomap_core::TileId::new(9, 266, 142), &tiny_png()),
        "a stale delivery is accepted (the host has nothing to retry)"
    );
    assert_eq!(
        e.decode_backlog(),
        before,
        "nothing was queued for decode: the scene has no terrain to decode it for"
    );
}

/// An inline GeoJSON line over a raster base: the plan starts its tiles like
/// any other, the engine answers them itself (`serve_inline`), and they never
/// start again; the raster tiles stay the host's.
#[test]
fn inline_geojson_tiles_are_served_by_the_engine_not_the_host() {
    let Some(gpu) = gpu_or_skip() else { return };
    let mut e = engine(&gpu);
    let mut scene = raster_scene();
    scene.sources.insert(
        "route".to_string(),
        SourceDef::GeoJson { data: r#"{"type":"LineString","coordinates":[[5.0,60.2],[5.6,60.6]]}"#.to_string() },
    );
    scene.layers.push(Layer::Line {
        id: "route".to_string(),
        source: "route".to_string(),
        source_layer: None,
        filter: turbomap_scene::Filter::Always,
        color: Paint::Const(turbomap_scene::Color::rgb(200, 30, 30)),
        width: Paint::Const(4.0),
        dash_array: None,
    });
    e.apply(scene);
    let plan = e.streaming_plan(256);
    let (mut served, mut host) = (Vec::new(), 0);
    for r in &plan.start {
        if e.serve_inline(&r.fetch) {
            assert!(matches!(&r.fetch, PendingTile::Vector { layer_id, .. } if layer_id == "route"), "served {:?}", r.fetch);
            served.push(r.id.0);
        } else {
            assert!(matches!(&r.fetch, PendingTile::Raster { .. }), "left to the host: {:?}", r.fetch);
            host += 1;
        }
    }
    assert!(!served.is_empty(), "the route's tiles were in the plan and served inline");
    assert!(host > 0, "the raster base stays the host's");
    let again = e.streaming_plan(256);
    assert!(
        again.start.iter().all(|r| !matches!(&r.fetch, PendingTile::Vector { .. })),
        "a served tile is delivered and does not start again"
    );
}
