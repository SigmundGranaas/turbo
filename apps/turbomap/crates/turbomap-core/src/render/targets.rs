//! The frame's render attachments — the multisampled colour target the frame
//! pass draws into (matching the surface format, resolved straight to the
//! frame's target view) and the depth buffer it tests against.
//!
//! Pulls the `Map`'s loose `depth_view` + `depth_size` + `msaa_color_view`
//! trio into one type that owns their creation and the resize rule (recreate
//! all attachments, together, when the surface size changes — Metal asserts
//! otherwise). A step toward a self-contained `Renderer`: the targets are the
//! renderer's state, not the map's.

use super::{DEPTH_FORMAT, MSAA_SAMPLES};

/// Multisampled colour + depth attachments, sized to the surface.
pub(crate) struct FrameTargets {
    /// The device memory the colour target is charged to (`vermeer_gpu`).
    account: vermeer_gpu::Account,
    /// Multisampled colour target: cleared and drawn into first by Run's passes (the sky, so far), then drawn into
    /// by the frame pass and resolved to the frame's target view at its end. Same format as the surface so the resolve
    /// is valid. The same texture as Run memory and as the frame pass's attachment.
    color: vermeer_passes::run::Memory,
    color_view: wgpu::TextureView,
    /// Depth attachment so the back of a 3D mountain doesn't overdraw the
    /// front. Shared by every draw in the frame pass, and by Run's floor before
    /// it (which clears it and writes it). Run memory and a view of one texture.
    depth: vermeer_passes::run::Memory,
    depth_view: wgpu::TextureView,
    /// The surface format the colour attachment was built with.
    format: wgpu::TextureFormat,
    /// The size all attachments were built for; resize is a no-op until the
    /// surface actually changes dimensions.
    size: (u32, u32),
}

impl FrameTargets {
    pub(crate) fn new(
        account: vermeer_gpu::Account,
        size: (u32, u32),
        format: wgpu::TextureFormat,
    ) -> Self {
        let (color, color_view) = create_msaa_color(&account, size, format);
        let (depth, depth_view) = create_depth(&account, size);
        Self {
            account,
            color,
            color_view,
            depth,
            depth_view,
            format,
            size,
        }
    }

    /// Recreate every attachment for a new surface size. No-op when the size is
    /// unchanged or degenerate (0 in either dimension) — the depth + colour
    /// targets must always match the surface or Metal asserts on the next draw.
    pub(crate) fn resize(&mut self, size: (u32, u32)) {
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return;
        }
        (self.color, self.color_view) = create_msaa_color(&self.account, size, self.format);
        (self.depth, self.depth_view) = create_depth(&self.account, size);
        self.size = size;
    }

    /// The multisampled colour target as Run memory: what Run's passes clear and draw into.
    pub(crate) fn color(&self) -> &vermeer_passes::run::Memory {
        &self.color
    }

    pub(crate) fn color_view(&self) -> &wgpu::TextureView {
        &self.color_view
    }

    /// The multisampled depth target as Run memory: what Run's floor clears and writes.
    pub(crate) fn depth(&self) -> &vermeer_passes::run::Memory {
        &self.depth
    }

    pub(crate) fn depth_view(&self) -> &wgpu::TextureView {
        &self.depth_view
    }
}

fn create_depth(account: &vermeer_gpu::Account, size: (u32, u32)) -> (vermeer_passes::run::Memory, wgpu::TextureView) {
    let texture = account.texture(&wgpu::TextureDescriptor {
        label: Some("turbomap-depth"),
        size: wgpu::Extent3d {
            width: size.0.max(1),
            height: size.1.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: MSAA_SAMPLES,
        dimension: wgpu::TextureDimension::D2,
        format: DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (vermeer_passes::run::Memory::texture(texture), view)
}

/// Build the multisampled colour attachment the frame pass renders into,
/// before resolving to the frame's (surface-format) target view, made through
/// `account` and kept as Run memory too. Re-created on resize; its format must
/// match the surface so the resolve is valid.
fn create_msaa_color(
    account: &vermeer_gpu::Account,
    size: (u32, u32),
    format: wgpu::TextureFormat,
) -> (vermeer_passes::run::Memory, wgpu::TextureView) {
    let texture = account.texture(&wgpu::TextureDescriptor {
        label: Some("turbomap-msaa-color"),
        size: wgpu::Extent3d {
            width: size.0.max(1),
            height: size.1.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: MSAA_SAMPLES,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (vermeer_passes::run::Memory::texture(texture), view)
}
