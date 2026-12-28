//! Icon/sprite rendering — instanced textured quads sampling the built-in
//! sprite atlas. Mirrors the text pipeline's single-pass shape: one shared
//! instance buffer staged by per-vector-layer `prepare` calls and uploaded
//! once by `finish_frame`. Icons draw after geometry and *before* text, so
//! a label centred on a shield sprite sits on top of it.

use bytemuck::{Pod, Zeroable};

use crate::{
    camera::Camera,
    scene::Scene,
    sprite::{SpriteAtlas, SPRITE_ATLAS_H, SPRITE_ATLAS_W},
    tile::PlacedTile,
};

use super::vector_cache::VectorMeshCache;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Globals {
    viewport: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct IconInstance {
    screen_centre: [f32; 2],
    size_px: [f32; 2],
    atlas_origin: [f32; 2],
    atlas_size: [f32; 2],
    /// Linear-RGBA tint the monochrome SDF shape is coloured with.
    tint: [u8; 4],
}

/// Half-open instance range one layer's icons occupy in the shared buffer.
pub(crate) struct PreparedIcons {
    start: u32,
    end: u32,
}

pub(crate) struct IconPipeline {
    /// The frame's instances, nine words each, written for Run's icon program to read (`icon_shader.wgsl`).
    instance_buffer: wgpu::Buffer,
    instances: munch_passes::run::Memory,
    instance_capacity: u64,
    /// The sprite atlas, as Run reads it.
    atlas_memory: munch_passes::run::Memory,
    account: munch_gpu::Account,
    queue: crate::upload::UploadQueue,
    atlas: SpriteAtlas,
    staged: Vec<IconInstance>,
    frame_viewport: [f32; 2],
    /// Screen boxes of icons placed this frame — shared across all vector
    /// layers (reset in `begin_frame`), so POI dots don't pile on top of
    /// each other in dense areas. Earlier layers win the space.
    frame_placed: Vec<crate::text::Aabb>,
}

// The shader reads an instance as 9 words: the layout it reads is this one.
const _: () = assert!(std::mem::size_of::<IconInstance>() == 9 * 4);

/// A buffer for `capacity` icons, made through `account`, read as storage by Run's icon program.
fn instance_storage(account: &munch_gpu::Account, capacity: u64) -> (wgpu::Buffer, munch_passes::run::Memory) {
    let owned = account.buffer(&wgpu::BufferDescriptor {
        label: Some("turbomap-icon-instance"),
        size: capacity * std::mem::size_of::<IconInstance>() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    (wgpu::Buffer::clone(&owned), munch_passes::run::Memory::buffer(owned))
}

impl IconPipeline {
    pub(crate) fn new(account: munch_gpu::Account, queue: crate::upload::UploadQueue) -> Self {
        let instance_capacity = 512u64;
        let (instance_buffer, instances) = instance_storage(&account, instance_capacity);
        // The procedural atlas: built once, uploaded once; a single-channel distance field.
        let atlas = SpriteAtlas::new();
        let atlas_texture = account.texture(&wgpu::TextureDescriptor {
            label: Some("turbomap-icon-atlas"),
            size: wgpu::Extent3d {
                width: SPRITE_ATLAS_W,
                height: SPRITE_ATLAS_H,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            atlas.bitmap(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(SPRITE_ATLAS_W),
                rows_per_image: Some(SPRITE_ATLAS_H),
            },
            wgpu::Extent3d {
                width: SPRITE_ATLAS_W,
                height: SPRITE_ATLAS_H,
                depth_or_array_layers: 1,
            },
        );
        Self {
            instance_buffer,
            instances,
            instance_capacity,
            atlas_memory: munch_passes::run::Memory::texture(atlas_texture),
            account,
            queue,
            atlas,
            staged: Vec::new(),
            frame_viewport: [0.0; 2],
            frame_placed: Vec::new(),
        }
    }

    pub(crate) fn begin_frame(&mut self) {
        self.staged.clear();
        self.frame_placed.clear();
    }

    /// Stage one vector layer's icons: project each request to screen, look
    /// up its sprite, size it (height = requested px, width by aspect), and
    /// append an instance. Returns the layer's instance range for `draw`.
    pub(crate) fn prepare(
        &mut self,
        scene: &Scene,
        cache: &mut VectorMeshCache,
        marker_anchors: &std::collections::HashSet<(u32, u32)>,
    ) -> PreparedIcons {
        let camera = scene.camera();
        let (vw, vh) = scene.viewport_px();
        let viewport_px = (vw as f32, vh as f32);
        self.frame_viewport = [viewport_px.0, viewport_px.1];

        let start = self.staged.len() as u32;
        for PlacedTile { tile, world } in scene.placed_within(crate::text::ANCHOR_REACH_PX) {
            let Some(entry) = cache.get(tile) else {
                continue;
            };
            for icon in &entry.icons {
                let world_pos = crate::text::in_world(icon.world_pos, world);
                // A POI marker's dot only draws if its label survived — dot
                // and label cull as one unit (no orphan dots).
                if icon.requires_label
                    && !marker_anchors.contains(&crate::text::anchor_key(world_pos))
                {
                    continue;
                }
                let Some(info) = self.atlas.get(&icon.sprite) else {
                    continue;
                };
                let (sx, sy) = world_to_screen(&camera, world_pos, viewport_px);
                let h = icon.size_px;
                let w = icon.size_px * info.width as f32 / info.height.max(1) as f32;
                if sx < -w || sx > viewport_px.0 + w || sy < -h || sy > viewport_px.1 + h {
                    continue;
                }
                // Frame-wide de-cluttering: drop an icon that would crowd an
                // already-placed one. The positive pad enforces a gap so
                // dense POI areas read as spaced markers, not a smear.
                let bbox = crate::text::Aabb {
                    min_x: sx - w * 0.5,
                    min_y: sy - h * 0.5,
                    max_x: sx + w * 0.5,
                    max_y: sy + h * 0.5,
                }
                .pad(3.0);
                if self.frame_placed.iter().any(|p| p.overlaps(bbox)) {
                    continue;
                }
                self.frame_placed.push(bbox);
                self.staged.push(IconInstance {
                    screen_centre: [sx, sy],
                    size_px: [w, h],
                    atlas_origin: [
                        info.atlas_x as f32 / SPRITE_ATLAS_W as f32,
                        info.atlas_y as f32 / SPRITE_ATLAS_H as f32,
                    ],
                    atlas_size: [
                        info.width as f32 / SPRITE_ATLAS_W as f32,
                        info.height as f32 / SPRITE_ATLAS_H as f32,
                    ],
                    // sRGB-authored tint → linear (the target re-encodes).
                    tint: icon.color.to_linear_bytes(),
                });
            }
        }
        PreparedIcons {
            start,
            end: self.staged.len() as u32,
        }
    }

    /// Upload the frame's globals + staged instances (grow as needed).
    pub(crate) fn finish_frame(&mut self) {
        if self.staged.is_empty() {
            return;
        }
        if (self.staged.len() as u64) > self.instance_capacity {
            let mut new_cap = self.instance_capacity.max(1);
            while new_cap < self.staged.len() as u64 {
                new_cap *= 2;
            }
            (self.instance_buffer, self.instances) = instance_storage(&self.account, new_cap);
            self.instance_capacity = new_cap;
        }
        self.queue
            .write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(&self.staged));
    }

    /// **The frame's icons as Run draws them**: one call a layer's range, over what is beneath; none when no
    /// layer placed one. After `finish_frame`.
    pub(crate) fn sprites(&self, prepared: &[PreparedIcons]) -> Option<super::run_passes::Sprites> {
        let spans: Vec<(u32, u32)> = prepared.iter().filter(|p| p.start < p.end).map(|p| (p.start, p.end)).collect();
        (!spans.is_empty()).then(|| super::run_passes::Sprites {
            program: super::run_passes::ICONS,
            block: bytemuck::bytes_of(&Globals { viewport: self.frame_viewport, _pad: [0.0; 2] }).to_vec(),
            instances: self.instances.clone(),
            atlas: self.atlas_memory.clone(),
            spans,
        })
    }
}

fn world_to_screen(camera: &Camera, world: (f32, f32), viewport_px: (f32, f32)) -> (f32, f32) {
    let p = camera.world_to_screen(
        crate::WorldPoint::new(world.0 as f64, world.1 as f64),
        (viewport_px.0 as f64, viewport_px.1 as f64),
    );
    match p {
        Some((x, y)) => (x as f32, y as f32),
        None => (f32::NEG_INFINITY, f32::NEG_INFINITY),
    }
}
