//! GPU mesh cache for tessellated vector tiles. Bounded LRU mirroring the
//! raster `TextureCache` — keyed by `TileId`, each entry holds an
//! immutable vertex+index buffer pair.

use std::collections::{HashMap, VecDeque};
use web_time::Instant;


use crate::{
    spatial_index::SpatialIndex,
    tessellate::{IconRequest, InteractiveFeature, LabelRequest, Mesh},
    tile::TileId,
};

pub(crate) struct VectorEntry {
    /// The tile's mesh as Run memory: its vertices (nine words each) and its index list, read by Run's vector program.
    pub vertices: vermeer_passes::run::Memory,
    pub indices: vermeer_passes::run::Memory,
    pub index_count: u32,
    pub labels: Vec<LabelRequest>,
    pub icons: Vec<IconRequest>,
    pub interactive: Vec<InteractiveFeature>,
    /// Spatial index over `interactive` features keyed by tile-local
    /// AABB. `Map::hit_test` queries the cell under the cursor instead
    /// of walking every feature linearly — drops dense-tile hit-test
    /// from O(N) to ~O(N/256) average.
    pub hit_index: SpatialIndex,
    pub bytes: usize,
    /// Staged for vector tile fade-in (roadmap item #4).
    #[allow(dead_code)]
    pub created_at: Instant,
}

pub(crate) struct VectorMeshCache {
    entries: HashMap<TileId, VectorEntry>,
    lru: VecDeque<TileId>,
    bytes_used: usize,
    budget_bytes: usize,
    /// What the tiles' meshes are made through and charged to: a cache's memory.
    account: vermeer_gpu::Account,
}

impl VectorMeshCache {
    pub(crate) fn new(account: vermeer_gpu::Account, budget_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            bytes_used: 0,
            budget_bytes,
            account,
        }
    }

    /// Seconds since the tile was ingested, or `None` if not cached. The
    /// vector pipeline uses this to compute fade-in alpha.
    pub(crate) fn age_secs(&self, id: TileId) -> Option<f32> {
        self.entries
            .get(&id)
            .map(|e| Instant::now().duration_since(e.created_at).as_secs_f32())
    }

    pub(crate) fn any_younger_than(&self, max_age_secs: f32) -> bool {
        let now = Instant::now();
        self.entries
            .values()
            .any(|e| now.duration_since(e.created_at).as_secs_f32() < max_age_secs)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn bytes_used(&self) -> usize {
        self.bytes_used
    }

    pub(crate) fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Walk up the pyramid looking for an ancestor mesh we can scale
    /// to fill the requested tile while the real tile fetches. Bumps
    /// the ancestor in the LRU so it's not evicted out from under
    /// the pending fetch.
    pub(crate) fn nearest_ancestor(&mut self, id: TileId) -> Option<TileId> {
        for k in 1..=id.z {
            let ancestor = id.ancestor(k)?;
            if self.entries.contains_key(&ancestor) {
                self.touch(ancestor);
                return Some(ancestor);
            }
        }
        None
    }

    pub(crate) fn get(&mut self, id: TileId) -> Option<&VectorEntry> {
        if self.entries.contains_key(&id) {
            self.touch(id);
            self.entries.get(&id)
        } else {
            None
        }
    }

    /// Read-only lookup — does *not* bump the LRU. Used by hit-testing,
    /// which should not influence eviction order.
    pub(crate) fn peek(&self, id: TileId) -> Option<&VectorEntry> {
        self.entries.get(&id)
    }

    /// Insert a tessellated tile, evicting LRU tiles past budget. Returns
    /// the evicted ids so the caller can drop them from its "ingested"
    /// set — otherwise an evicted tile is never re-requested.
    pub(crate) fn insert(
        &mut self,
        id: TileId,
        mesh: &Mesh,
        labels: Vec<LabelRequest>,
        icons: Vec<IconRequest>,
        interactive: Vec<InteractiveFeature>,
    ) -> Vec<TileId> {
        if self.entries.contains_key(&id) {
            self.touch(id);
            return Vec::new();
        }

        // Build GPU buffers for the vector mesh. Empty meshes get 4-byte
        // placeholders with index_count 0, so even a fully-empty tile still
        // inserts a "loaded but empty" marker entry (the host then won't keep
        // re-fetching it) and the draw loop skips it.
        let (vertices, indices, index_count, mesh_bytes) =
            make_mesh_buffers(&self.account, mesh, "turbomap-vector");

        let label_bytes: usize = labels.iter().map(|l| l.text.len() + 32).sum();
        let icon_bytes: usize = icons.iter().map(|i| i.sprite.len() + 24).sum();
        let interactive_bytes: usize = interactive
            .iter()
            .map(
                |i| i.source_layer.len() + 128, /* rough cap per feature */
            )
            .sum();
        // Build spatial index over the interactive features. All
        // features in a tile share the same `extent`, so pick from
        // the first feature; fall back to MVT's standard 4 096 if
        // empty (shouldn't happen — we already returned for empty
        // tiles above).
        let extent = interactive.first().map(|f| f.extent).unwrap_or(4096);
        let mut hit_index = SpatialIndex::new(extent);
        for (i, f) in interactive.iter().enumerate() {
            // Constant 4 tile-local-unit tolerance so thin lines /
            // point-features always land in at least one cell. The
            // real per-click tolerance is applied later in
            // `geometry_hit`.
            hit_index.insert(i as u32, &f.feature.geometry, 4.0);
        }
        hit_index.finish();
        let bytes = mesh_bytes + label_bytes + icon_bytes + interactive_bytes + hit_index.bytes();
        self.entries.insert(
            id,
            VectorEntry {
                vertices,
                indices,
                index_count,
                labels,
                icons,
                interactive,
                hit_index,
                bytes,
                created_at: Instant::now(),
            },
        );
        self.lru.push_back(id);
        self.bytes_used += bytes;
        self.evict_to_budget()
    }

    fn touch(&mut self, id: TileId) {
        if let Some(pos) = self.lru.iter().position(|&t| t == id) {
            self.lru.remove(pos);
            self.lru.push_back(id);
        }
    }

    fn evict_to_budget(&mut self) -> Vec<TileId> {
        let mut evicted = Vec::new();
        while self.bytes_used > self.budget_bytes && self.lru.len() > 1 {
            let Some(victim) = self.lru.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&victim) {
                self.bytes_used = self.bytes_used.saturating_sub(entry.bytes);
                evicted.push(victim);
            }
        }
        evicted
    }
}

/// One mesh as Run memory, made through `account`: its vertices and its index list as storage buffers, its index
/// count, and its bytes. wgpu rejects zero-sized buffers, so an empty mesh gets 4-byte placeholders and an index count
/// of 0 (its tile draws nothing).
fn make_mesh_buffers(
    account: &vermeer_gpu::Account,
    mesh: &Mesh,
    label: &str,
) -> (vermeer_passes::run::Memory, vermeer_passes::run::Memory, u32, usize) {
    let storage = |contents: &[u8]| {
        vermeer_passes::run::Memory::buffer(account.buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage: wgpu::BufferUsages::STORAGE,
        }))
    };
    if mesh.is_empty() {
        return (storage(&[0; 4]), storage(&[0; 4]), 0, 8);
    }
    let bytes = mesh.vertices.len() * std::mem::size_of::<crate::tessellate::VectorVertex>()
        + mesh.indices.len() * 4;
    (storage(bytemuck::cast_slice(&mesh.vertices)), storage(bytemuck::cast_slice(&mesh.indices)), mesh.indices.len() as u32, bytes)
}
