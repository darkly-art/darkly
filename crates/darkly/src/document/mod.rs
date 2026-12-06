pub mod filter;
pub mod filters;
pub mod layer_kind;
pub mod layer_kinds;
pub mod pixel_transform;

pub use filter::{Filter, FilterEntityRegistration, FilterKind, FilterRegistry};
pub use filters::mask::MaskFilter;
pub use filters::selection::{SelectionCpuCache, SelectionFilter};
pub use layer_kind::{LayerKindRegistration, LayerKindRegistry};
pub use pixel_transform::{
    PixelTransformBoundsPolicy, PixelTransformOperation, PixelTransformPlan,
    PixelTransformSampling, PixelTransformSemantics, PixelTransformTarget, PixelValue,
    TransformCapabilityError, TransformLinkPolicy, TransformMembershipSnapshot, TransformPlanError,
};

use std::collections::HashMap;

use slotmap::{SecondaryMap, SlotMap};

use crate::coord::{CanvasPoint, CanvasRect};
use crate::layer::*;

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub enum SelectionMode {
    Replace,
    Add,
    Subtract,
    Intersect,
}

/// Where an entity sat in the tree: its container and its index within it.
/// The viewport divider is a node among the root's children, so an index says
/// everything, including which side of the boundary the slot is on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeSlot {
    /// Container the entity was linked under. `None` means the root group.
    pub parent: Option<LayerId>,
    /// Index within the container's `children` (tree node) or `filters`
    /// (modifier) list.
    pub position: usize,
}

/// Where a move/group operation drops its payload, relative to an anchor node.
///
/// Wire-native: an adjacently-tagged enum deserializes straight from the
/// `{ target_type, target_id }` request shape, so move handlers forward the
/// decoded value without a hand-written `&str → variant` map.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(tag = "target_type", content = "target_id")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub enum MoveTarget {
    #[serde(rename = "before")]
    Before(LayerId),
    #[serde(rename = "after")]
    After(LayerId),
    #[serde(rename = "into_top")]
    IntoGroupTop(LayerId),
    #[serde(rename = "into_bottom")]
    IntoGroupBottom(LayerId),
}

impl MoveTarget {
    /// The node this target is stated relative to. Every variant names one.
    pub fn reference(&self) -> LayerId {
        match *self {
            MoveTarget::Before(id)
            | MoveTarget::After(id)
            | MoveTarget::IntoGroupTop(id)
            | MoveTarget::IntoGroupBottom(id) => id,
        }
    }
}

/// One slot in [`Document::entities`]. Tree nodes (layers + groups) and
/// filters share a single id space and a single storage map so callers can
/// pass any [`LayerId`] through the same lookup surface.
pub enum Entity {
    Node(LayerNode),
    Filter(Filter),
}

impl Entity {
    pub fn as_node(&self) -> Option<&LayerNode> {
        match self {
            Entity::Node(n) => Some(n),
            Entity::Filter(_) => None,
        }
    }

    pub fn as_node_mut(&mut self) -> Option<&mut LayerNode> {
        match self {
            Entity::Node(n) => Some(n),
            Entity::Filter(_) => None,
        }
    }

    pub fn as_modifier(&self) -> Option<&Filter> {
        match self {
            Entity::Filter(m) => Some(m),
            Entity::Node(_) => None,
        }
    }

    pub fn as_modifier_mut(&mut self) -> Option<&mut Filter> {
        match self {
            Entity::Filter(m) => Some(m),
            Entity::Node(_) => None,
        }
    }
}

/// Physical area of the **reference document**, the one physical anchor in
/// the system: 1920x1080 pixels shown on a 22-inch 16:9 monitor, so 19.2 by
/// 10.8 inches, 207.36 square inches.
///
/// Every other physical quantity is derived from this. A 1080p document is,
/// physically, a monitor, and a monitor-sized image doubles as a
/// poster-sized print, so the default document's feel is what anchors the
/// system rather than a paper convention.
pub const REFERENCE_AREA_SQ_IN: f32 = 19.2 * 10.8;

/// DPI of the reference document: `sqrt(1920 * 1080 / REFERENCE_AREA_SQ_IN)`,
/// which is exactly 100. Not chosen; it falls out of [`REFERENCE_AREA_SQ_IN`].
///
/// A **reference pixel** is a pixel of that document, and it is the unit the
/// brush graph computes in: [`crate::brush::DAB_REFERENCE_SIZE`] and every
/// `UnitType::Pixels` port is a reference-pixel length, converted to canvas
/// pixels once by [`canvas_per_reference_px`] at the boundary where a graph
/// value becomes a dab footprint, a spacing distance or a sample coordinate.
///
/// Written as the literal rather than computed: an `f32` square root of that
/// quotient is not bit-exact, so a computed constant would make the factor at
/// the reference `1.0` plus or minus an ulp instead of exactly `1.0`. The
/// derivation is pinned by a test.
pub const REFERENCE_DPI: f32 = 100.0;

/// Rounding grid for [`auto_dpi`], and its floor (one step). Rounding moves a
/// document's physical size by a few percent at most, which is invisible in
/// the brush, and the floor keeps very small documents off zero.
const AUTO_DPI_STEP: f32 = 50.0;

/// DPI a new document of this pixel size gets when the artist has not named
/// one: the value that gives it the reference document's physical area,
/// rounded to the nearest [`AUTO_DPI_STEP`] and floored at one step.
///
/// This is what makes a brush behave the same on any document without the
/// artist thinking about DPI: every auto document is the same physical size,
/// so the ratio of mark to artwork is the same on all of them.
pub fn auto_dpi(width: u32, height: u32) -> f32 {
    let derived = ((width as f32 * height as f32) / REFERENCE_AREA_SQ_IN).sqrt();
    ((derived / AUTO_DPI_STEP).round() * AUTO_DPI_STEP).max(AUTO_DPI_STEP)
}

/// Canvas pixels per reference pixel for a document at `dpi`: the one
/// reference-to-canvas factor, and the only place the ratio is written.
///
/// Applied at the boundary sites (dab footprint, spacing distance, shader
/// sample coordinate) and nowhere else: inside the graph a length is a
/// reference pixel, past the boundary it is a canvas pixel.
pub fn canvas_per_reference_px(dpi: f32) -> f32 {
    dpi / REFERENCE_DPI
}

/// Lower bound on [`Document::dpi`]. Both reference editors reject rather
/// than clamp an out-of-band DPI (`gimp_image_set_resolution` returns
/// early, `KisImage::setResolution` warns and ignores), and so does
/// `rescale_image` for an explicitly passed value. Our band is narrower than
/// GIMP's `5e-3 .. 1048576` because GIMP has a unit system in which sub-1
/// DPIs are meaningful and Darkly does not.
pub const MIN_DPI: f32 = 1.0;

/// Upper bound on [`Document::dpi`]. See [`MIN_DPI`].
pub const MAX_DPI: f32 = 10_000.0;

pub struct Document {
    /// Artist-visible document name. Sourced by the tab strip, used as the
    /// default filename in the Save As picker, and serialized at the top
    /// of `manifest.json`. Defaults to `"Untitled"` for fresh documents.
    ///
    /// Single source of truth: there is no JS-side parallel name map
    /// (the engine's `document_name()` query backs the tab title).
    pub name: String,
    pub width: u32,
    pub height: u32,

    /// Offset of the **canvas window** within the fixed canvas/plane space.
    ///
    /// There is one coordinate frame (canvas/plane space) in which layer
    /// extents, undo rects, and selection regions all live (and may be
    /// negative, e.g. paste). The canvas *window* is the visible/exported
    /// rectangle `(canvas_origin, width, height)` within that plane.
    /// Default `(0, 0)`; canvas resize / crop move the window by changing
    /// this and `width`/`height` while content stays put in the plane.
    /// Serialized beside `width`/`height`; undoable via `CanvasResizeAction`.
    pub canvas_origin: CanvasPoint,

    /// Pixels per inch: how many pixels of this document make up one
    /// physical inch. Describes the document's intended physical size; it
    /// never resamples pixels and nothing in the compositor mirrors it.
    /// Serialized beside `width`/`height`; undoable through the shared
    /// [`CanvasGeometryAction`], alongside dims and origin, and carried by
    /// image rescale so resampling preserves the document's physical extent.
    ///
    /// Read by the brush runner as the reference-to-canvas factor
    /// ([`canvas_per_reference_px`]), so every brush keeps its physical size
    /// on this document whatever its pixel dimensions.
    ///
    /// [`CanvasGeometryAction`]: crate::undo::CanvasGeometryAction
    pub dpi: f32,

    /// Monotonic mutation counter, bumped only by [`Self::mark_changed`],
    /// which the undo stack runs for every push and the engine for every
    /// undo/redo application. Observers that need "did the document change
    /// since I last looked?" (the process recorder, [`Self::is_dirty`])
    /// sample and compare it. Not serialized, not undoable: it describes
    /// session history, not file content.
    pub revision: u64,

    /// The [`Self::revision`] whose contents last reached the artist's file
    /// ([`Self::mark_saved`]). Starts equal to `revision`, so a fresh or
    /// freshly loaded document is clean. Not serialized: it describes this
    /// session's relationship to the file, not file content.
    saved_revision: u64,

    /// Single shared slot store for every layer, group, and filter in this
    /// document. Lookups are O(1); generational keys mean stale ids return
    /// `None` instead of aliasing onto a recycled slot.
    pub entities: SlotMap<LayerId, Entity>,

    /// Parent pointer for every linked entity:
    /// - For a tree node: its tree parent (a group). Root has no entry.
    /// - For a filter: its host node. Selection has no entry.
    ///
    /// Entities present in `entities` but absent from `parent` are *orphans*:
    /// either the root itself, the selection filter, or a subtree that has
    /// been detached for undo and is waiting to be reattached.
    pub parent: SecondaryMap<LayerId, LayerId>,

    /// The implicit root group's id. Allocated in [`Document::new`]; replaces
    /// the old well-known `ROOT_ID = 0` constant. The root group itself is
    /// never exposed to the UI; only its children are.
    pub root: LayerId,

    /// Global selection filter id, if allocated. The filter itself lives
    /// in [`Self::entities`]; this just remembers which entry it is. Once
    /// allocated it stays for the document's lifetime, with `common.visible`
    /// toggling whether ops respect the selection.
    pub selection: Option<LayerId>,

    /// Monotonic per-base-name counters for default display names. A fresh
    /// add yields `"{base} 1"`, `"{base} 2"`, … keyed by whatever base label
    /// the caller passes ([`Self::next_name`]). Counters survive deletes
    /// within a session (the next add doesn't reuse a freed number, just
    /// like Photoshop and Krita), giving stable, readable labels even
    /// after heavy churn.
    ///
    /// One uniform mechanism across every kind that lays down a layer or
    /// filter: raster, group, mask, void (per void-type), and any future
    /// kind. The base label is the caller's responsibility: hardcoded for
    /// fixed kinds (`"Layer"`, `"Group"`, `"Mask"`), registry-resolved for
    /// dynamic ones (the void's display name, e.g. `"Noise"`).
    name_counters: HashMap<String, u32>,
}

impl Document {
    /// Record a new mutation: the document now has unsaved changes, and
    /// observers comparing [`Self::revision`] see it. The undo stack runs
    /// this for every pushed action; an edit whose undo entry is pushed
    /// later (a brush stroke, which settles after pen-up) runs it when its
    /// pixels change.
    pub fn mark_changed(&mut self) {
        self.revision += 1;
    }

    /// Whether the document differs from what last reached the artist's
    /// file. Sticky: `revision` only grows, so undoing back to the saved
    /// state still reads dirty (the artist did work, then undid it), while
    /// undoing or redoing after a save reads dirty because it moved the
    /// document away from the file.
    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }

    /// Record that the document's contents as of `revision` reached the
    /// artist's file. Unconditional: the last confirmation to land is what
    /// is on disk, so a stale one (an older save whose write finished last)
    /// leaves the document dirty, as does any edit, undo or redo made after
    /// the save captured `revision`.
    pub fn mark_saved(&mut self, revision: u64) {
        self.saved_revision = revision;
    }

    /// A bare document at the reference DPI, so its reference-to-canvas
    /// factor is exactly 1.0 and brush constants read in canvas pixels
    /// unchanged. The engine constructors install the artist's DPI or the
    /// derived one ([`auto_dpi`]); the loader installs the manifest's.
    pub fn new(width: u32, height: u32) -> Self {
        let mut entities: SlotMap<LayerId, Entity> = SlotMap::with_key();
        // Allocate the root with a placeholder id, then patch the id after
        // insertion. SlotMap::insert_with_key does this in one step. The
        // root is never shown in the UI, so its name is internal only.
        let root = entities.insert_with_key(|key| {
            Entity::Node(LayerNode::Group(LayerGroup::new(key, "Root".to_string())))
        });
        let mut doc = Document {
            name: "Untitled".to_string(),
            width,
            height,
            canvas_origin: CanvasPoint::new(0, 0),
            dpi: REFERENCE_DPI,
            revision: 0,
            saved_revision: 0,
            entities,
            parent: SecondaryMap::new(),
            root,
            selection: None,
            name_counters: HashMap::new(),
        };
        // The viewport divider is born with the document: the root always
        // holds exactly one, and a fresh document's divider sits at the top,
        // nothing is viewport-only until the user drags it down.
        let divider = doc.entities.insert_with_key(|key| {
            Entity::Node(LayerNode::Layer(Layer::Divider(DividerLayer::new(key))))
        });
        doc.link(divider, root, None);
        doc
    }

    /// Produce the next default display name for a given base label,
    /// bumping the per-base counter. `next_name("Layer")` yields
    /// `"Layer 1"`, then `"Layer 2"`, …; `next_name("Noise")` runs an
    /// independent sequence. The single chokepoint for default naming
    /// across every add-* path.
    fn next_name(&mut self, base: &str) -> String {
        let counter = self.name_counters.entry(base.to_string()).or_insert(1);
        let name = format!("{base} {counter}");
        *counter += 1;
        name
    }

    /// Id of the implicit root group. Replaces the old `ROOT_ID` constant.
    pub fn root_id(&self) -> LayerId {
        self.root
    }

    /// The canvas window as a plane-space rect: `(canvas_origin, width,
    /// height)`. Single source of truth for "the canvas region" used as
    /// layer / selection / undo bounds. Equals `(0, 0, width, height)` for
    /// a fresh document and moves with crop / resize.
    pub fn canvas_rect(&self) -> CanvasRect {
        CanvasRect::new(self.canvas_origin, self.width, self.height)
    }

    // ---------------------------------------------------------------
    // Lookup: every method is O(1) (tree walks happen only in the
    // explicitly-named whole-tree queries: `flat_layers`, `all_*`,
    // `node_count`).
    // ---------------------------------------------------------------

    pub fn find_node(&self, id: LayerId) -> Option<&LayerNode> {
        self.entities.get(id).and_then(Entity::as_node)
    }

    pub fn find_node_mut(&mut self, id: LayerId) -> Option<&mut LayerNode> {
        self.entities.get_mut(id).and_then(Entity::as_node_mut)
    }

    pub fn find_filter(&self, id: LayerId) -> Option<&Filter> {
        self.entities.get(id).and_then(Entity::as_modifier)
    }

    pub fn find_filter_mut(&mut self, id: LayerId) -> Option<&mut Filter> {
        self.entities.get_mut(id).and_then(Entity::as_modifier_mut)
    }

    /// Canvas-space pixel bounds of any pixel-bearing node: a raster layer or
    /// a mask/selection filter. `None` for nodes that have no pixels (groups,
    /// void layers) or unknown ids. Lets callers treat "things with pixels"
    /// uniformly without branching on layer vs filter or on layer kind.
    pub fn node_pixel_bounds(&self, id: LayerId) -> Option<CanvasRect> {
        if let Some(b) = self.find_node(id).and_then(|n| n.pixels()) {
            return Some(b.bounds);
        }
        self.find_filter(id)
            .and_then(|m| m.pixels())
            .map(|b| b.bounds)
    }

    /// Set the canvas-space pixel bounds of a raster layer or filter. No-op
    /// for nodes without pixels or unknown ids. Pairs with
    /// [`node_pixel_bounds`](Self::node_pixel_bounds); used by image rescale to
    /// keep the document's extents in step with the resampled GPU textures.
    pub fn set_node_pixel_bounds(&mut self, id: LayerId, bounds: CanvasRect) {
        if let Some(b) = self.find_node_mut(id).and_then(|n| n.pixels_mut()) {
            b.bounds = bounds;
        } else if let Some(b) = self.find_filter_mut(id).and_then(|m| m.pixels_mut()) {
            b.bounds = bounds;
        }
    }

    /// Find the host node a filter is attached to (the layer or group that
    /// owns it on its `filters` list).
    pub fn find_filter_host(&self, filter_id: LayerId) -> Option<&LayerNode> {
        let host_id = *self.parent.get(filter_id)?;
        self.find_node(host_id)
    }

    pub fn find_filter_host_mut(&mut self, filter_id: LayerId) -> Option<&mut LayerNode> {
        let host_id = *self.parent.get(filter_id)?;
        self.find_node_mut(host_id)
    }

    pub fn layer(&self, id: LayerId) -> Option<&Layer> {
        match self.find_node(id)? {
            LayerNode::Layer(l) => Some(l),
            LayerNode::Group(_) => None,
        }
    }

    pub fn layer_mut(&mut self, id: LayerId) -> Option<&mut Layer> {
        match self.find_node_mut(id)? {
            LayerNode::Layer(l) => Some(l),
            LayerNode::Group(_) => None,
        }
    }

    /// True if `id` refers to a filter (rather than a layer/group). Cheap
    /// disambiguator for callers that hold a node id and need to dispatch.
    pub fn is_filter(&self, id: LayerId) -> bool {
        matches!(self.entities.get(id), Some(Entity::Filter(_)))
    }

    /// True when `id` may be mutated by the artist.
    ///
    /// `false` when the node itself or any ancestor (host for a filter;
    /// parent group for a layer/group, walked to the root) carries
    /// `locked = true`. Mirrors Krita's `KisBaseNode::isEditable`; locks
    /// cascade down the tree so locking a group also protects its contents.
    ///
    /// Unknown ids return `true`; the caller's existing "node not found"
    /// path handles them. The lock check is *policy*; this predicate is the
    /// single source of truth for "may this be modified?" and is called
    /// from every mutating engine entry point.
    pub fn is_node_editable(&self, id: LayerId) -> bool {
        let mut cur = id;
        loop {
            match self.entities.get(cur) {
                Some(Entity::Node(n)) if n.common().locked => return false,
                Some(Entity::Filter(m)) if m.common.locked => return false,
                Some(_) => {}
                None => return true,
            }
            match self.parent.get(cur) {
                Some(&p) if p != cur => cur = p,
                _ => return true,
            }
        }
    }

    /// Pixel-buffer accessor that works for any pixel-bearing entity: raster
    /// layers and pixel-storing filters (today: masks, selection). Returns
    /// `None` for groups, pure-effect filters, or unknown ids.
    pub fn pixel_buffer(&self, id: LayerId) -> Option<&PixelBuffer> {
        match self.entities.get(id)? {
            Entity::Node(n) => n.pixels(),
            Entity::Filter(m) => m.pixels(),
        }
    }

    pub fn pixel_buffer_mut(&mut self, id: LayerId) -> Option<&mut PixelBuffer> {
        match self.entities.get_mut(id)? {
            Entity::Node(n) => n.pixels_mut(),
            Entity::Filter(m) => m.pixels_mut(),
        }
    }

    pub fn parent_of(&self, id: LayerId) -> Option<LayerId> {
        self.parent.get(id).copied()
    }

    /// True iff `ancestor` appears on the parent chain above `descendant`.
    /// A node is not its own ancestor. Detached or orphaned nodes have no
    /// ancestors. Used by batch ops to dedupe a selection that contains
    /// both a group and one of its descendants.
    pub fn is_ancestor_of(&self, ancestor: LayerId, descendant: LayerId) -> bool {
        let mut cur = self.parent_of(descendant);
        while let Some(p) = cur {
            if p == ancestor {
                return true;
            }
            cur = self.parent_of(p);
        }
        false
    }

    /// True iff this node and every ancestor up to the root are individually
    /// `visible`. The compositor's `compose_children` walk already short-
    /// circuits invisible subtrees ([`crate::gpu::compositor::Compositor`]
    /// line ~2665), so this is the corresponding read-side helper for
    /// callers (engine, frontend) that need the same answer without walking
    /// the tree themselves, e.g. deciding whether to keep a camera void's
    /// MediaStream uploading frames when a parent group hid it.
    pub fn effective_visible(&self, id: LayerId) -> bool {
        let mut current = id;
        loop {
            match self.find_node(current) {
                Some(n) if !n.visible() => return false,
                Some(_) => {}
                None => return false,
            }
            match self.parent_of(current) {
                Some(p) => current = p,
                None => return true,
            }
        }
    }

    /// Index of an entity within its parent container.
    /// - For a tree node: position in its parent group's `children` Vec.
    /// - For a filter: position in its host node's `filters` Vec.
    pub fn position_in_parent(&self, id: LayerId) -> Option<usize> {
        let parent_id = *self.parent.get(id)?;
        let parent_node = self.find_node(parent_id)?;
        if self.is_filter(id) {
            parent_node.filters().iter().position(|c| *c == id)
        } else {
            match parent_node {
                LayerNode::Group(g) => g.children.iter().position(|c| *c == id),
                LayerNode::Layer(_) => None,
            }
        }
    }

    /// First mask filter on a host, if any. Replaces the old
    /// `host.filters().mask()` pattern; that helper used to live on
    /// `ModifierList`, but with id-references it needs the document to
    /// resolve.
    pub fn mask_filter_id(&self, host_id: LayerId) -> Option<LayerId> {
        let host = self.find_node(host_id)?;
        host.filters().iter().copied().find(|mid| {
            self.find_filter(*mid)
                .map(|m| matches!(m.kind, FilterKind::Mask(_)))
                .unwrap_or(false)
        })
    }

    pub fn mask_filter(&self, host_id: LayerId) -> Option<&Filter> {
        self.find_filter(self.mask_filter_id(host_id)?)
    }

    /// The host's mask filter id when that mask is *visible*: the one
    /// derivation every masked compose / uniform / snapshot path keys off.
    /// `None` for a missing mask and a hidden one alike, so consumers never
    /// re-check visibility themselves.
    pub fn visible_mask_of(&self, host: LayerId) -> Option<LayerId> {
        self.mask_filter(host)
            .filter(|m| m.common.visible)
            .map(|m| m.id)
    }

    pub fn has_mask(&self, host_id: LayerId) -> bool {
        self.mask_filter_id(host_id).is_some()
    }

    /// Filter-id list for a host node, in bottom-up order.
    pub fn filters_of(&self, host_id: LayerId) -> &[LayerId] {
        match self.find_node(host_id) {
            Some(n) => n.filters(),
            None => &[],
        }
    }

    /// Children of a group, in display order.
    pub fn children_of(&self, group_id: LayerId) -> &[LayerId] {
        match self.find_node(group_id) {
            Some(LayerNode::Group(g)) => &g.children,
            _ => &[],
        }
    }

    // ---------------------------------------------------------------
    // The screen-space boundary. The divider is a node among the root's
    // children; its index *is* the boundary. Screen space is everything
    // above it, canvas space everything below.
    // ---------------------------------------------------------------

    /// Index of the divider among the root's children, or `None` when the
    /// tree does not hold one: a state that exists only inside load staging,
    /// before normalization re-establishes the invariant. Every public
    /// boundary query degrades to "nothing is viewport-only" in that window.
    fn divider_position(&self) -> Option<usize> {
        self.children_of(self.root).iter().position(|&c| {
            self.find_node(c)
                .is_some_and(|n| n.is_screen_space_boundary())
        })
    }

    /// The divider's id. The root always holds exactly one: established by
    /// [`Document::new`], defended by the kind's capability flags and the move
    /// validation, normalized on load.
    pub fn divider_id(&self) -> LayerId {
        let i = self
            .divider_position()
            .expect("document invariant: the root always holds the divider");
        self.children_of(self.root)[i]
    }

    /// The root children realized in screen space, bottom-to-top, everything
    /// above the divider.
    pub fn screen_space_run(&self) -> &[LayerId] {
        let children = self.children_of(self.root);
        match self.divider_position() {
            Some(i) => &children[i + 1..],
            None => &children[children.len()..],
        }
    }

    /// The effect layers realized in screen space, bottom-to-top: the run,
    /// flattened.
    ///
    /// A group above the divider is treated as passthrough whatever its stored
    /// flag says: it is unmasked and holds only nodes that themselves qualify
    /// ([`LayerNode::supports_screen_space`]), so it contributes no compositing
    /// of its own (no accumulator, no mask to project through) and its
    /// passthrough flag, opacity and blend mode are read only in canvas space.
    /// The flag itself is left untouched so it re-applies isolation the moment
    /// the group moves back below the divider. Its effects are therefore
    /// siblings of the run's leaves as far as the present chain is concerned,
    /// and that chain consumes this list rather than the run's root-level
    /// members.
    ///
    /// Structure only: visibility is not consulted here. An invisible ancestor
    /// group is handled by the caller's `effective_visible` filter, which walks
    /// the same parent chain.
    ///
    /// [`LayerNode::supports_screen_space`]: crate::layer::LayerNode::supports_screen_space
    pub fn screen_space_effects(&self) -> Vec<LayerId> {
        let mut out = Vec::new();
        for &id in self.screen_space_run() {
            self.collect_screen_space_effects(id, &mut out);
        }
        out
    }

    fn collect_screen_space_effects(&self, id: LayerId, out: &mut Vec<LayerId>) {
        match self.find_node(id) {
            Some(LayerNode::Layer(Layer::Filter(_))) => out.push(id),
            Some(LayerNode::Group(g)) => {
                for &child in &g.children {
                    self.collect_screen_space_effects(child, out);
                }
            }
            _ => {}
        }
    }

    /// The root children composited in canvas space, bottom-to-top: the
    /// document's content, and the complement of [`Self::screen_space_run`].
    /// What export, flatten and merge operate on. The divider itself is in
    /// neither list.
    pub fn canvas_space_children(&self) -> &[LayerId] {
        let children = self.children_of(self.root);
        match self.divider_position() {
            Some(i) => &children[..i],
            None => children,
        }
    }

    /// Is this node currently realized in screen space? Root-level membership
    /// only: the run is a slice of the root's children, and undo restores a
    /// node's side of the divider through this same notion.
    pub fn renders_in_screen_space(&self, id: LayerId) -> bool {
        self.screen_space_run().contains(&id)
    }

    /// Is `id` anywhere inside the screen-space region: a run member itself,
    /// or held by one? The question [`Self::renders_in_screen_space`] cannot
    /// answer, and the one that matters for "may this land here".
    pub fn in_screen_space_region(&self, id: LayerId) -> bool {
        let run = self.screen_space_run();
        std::iter::successors(Some(id), |&n| self.parent_of(n)).any(|n| run.contains(&n))
    }

    /// Would `target` land a node in the screen-space region? Resolved against
    /// the current tree, with the prospective mover still in place: the mover
    /// is never the divider or the reference, so unlinking it cannot change
    /// which side of the divider the slot is on.
    fn target_in_screen_space(&self, target: MoveTarget) -> bool {
        let (parent, position) = self.resolve_target_slot(target);
        if parent != self.root {
            return self.in_screen_space_region(parent);
        }
        let Some(div) = self.divider_position() else {
            return false;
        };
        let children = self.children_of(self.root);
        let at = position.map_or(children.len(), |p| p.min(children.len()));
        // Inserting *at* the divider's index pushes the divider up and lands
        // below it; only a strictly higher index is above the boundary.
        at > div
    }

    /// The node that would stop `id` from being moved to `target` (`id`
    /// itself, or a descendant of it) paired with why, or `None` if the move
    /// is legal.
    ///
    /// Two rules, both answered here so [`Self::move_layer`]'s debug assert
    /// covers every illegal shape:
    /// - an ordinary node moving into the screen-space region must
    ///   [`LayerNode::supports_screen_space`];
    /// - the divider itself may only move among the root's children, and only
    ///   to an index that leaves nothing above it that cannot render there.
    pub fn screen_space_move_blocker(
        &self,
        id: LayerId,
        target: MoveTarget,
    ) -> Option<(LayerId, &'static str)> {
        let node = self.find_node(id)?;
        if node.is_screen_space_boundary() {
            return self.divider_move_blocker(target);
        }
        if !self.target_in_screen_space(target) {
            return None;
        }
        node.screen_space_blocker(self)
    }

    /// What stops the divider itself from moving to `target`, if anything.
    /// The prospective run (every other root child that would end up above
    /// the divider) must consist of nodes that can render in screen space.
    fn divider_move_blocker(&self, target: MoveTarget) -> Option<(LayerId, &'static str)> {
        let (parent, _) = self.resolve_target_slot(target);
        if parent != self.root {
            return Some((self.divider_id(), "can only live among the root's children"));
        }
        let div = self.divider_id();
        let others: Vec<LayerId> = self
            .children_of(self.root)
            .iter()
            .copied()
            .filter(|&c| c != div)
            .collect();
        // Where the divider lands in the list without it: `Before` takes the
        // reference's slot (the reference ends up above), `After` the next.
        let landing = match target {
            MoveTarget::Before(r) => others.iter().position(|&c| c == r),
            MoveTarget::After(r) => others.iter().position(|&c| c == r).map(|i| i + 1),
            MoveTarget::IntoGroupTop(_) => Some(others.len()),
            MoveTarget::IntoGroupBottom(_) => Some(0),
        };
        let landing = landing?;
        others[landing..]
            .iter()
            .find_map(|&c| self.find_node(c)?.screen_space_blocker(self))
    }

    /// Where `id` sits in the tree, for undo to restore verbatim.
    pub fn slot_of(&self, id: LayerId) -> Option<TreeSlot> {
        let position = self.position_in_parent(id)?;
        Some(TreeSlot {
            parent: self.parent_of(id),
            position,
        })
    }

    // ---------------------------------------------------------------
    // Whole-tree queries: these enumerate the world by definition,
    // so they're O(N). They walk from `root` and so naturally exclude
    // any orphans parked in the slotmap awaiting undo reattach.
    // ---------------------------------------------------------------

    pub fn flat_layers(&self) -> Vec<&Layer> {
        let mut out = Vec::new();
        self.flatten_into(self.root, &mut out);
        out
    }

    fn flatten_into<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a Layer>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                // The divider composites nothing; a "flat layers" view has no
                // row for it.
                Some(node) if node.is_screen_space_boundary() => {}
                Some(LayerNode::Layer(l)) => out.push(l),
                Some(LayerNode::Group(child)) if !child.common.visible => {}
                Some(LayerNode::Group(_)) => {
                    // Passthrough groups: children composited directly into
                    // parent. Normal groups need an isolated compositing
                    // buffer (TODO). For now, flatten children in both modes.
                    self.flatten_into(child_id, out);
                }
                None => {}
            }
        }
    }

    /// All raster layers in the tree, regardless of visibility. Used for GPU
    /// sync: we keep GPU textures in sync even for hidden layers.
    pub fn all_raster_layers(&self) -> Vec<&RasterLayer> {
        let mut out = Vec::new();
        self.collect_raster_layers(self.root, &mut out);
        out
    }

    fn collect_raster_layers<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a RasterLayer>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                Some(LayerNode::Layer(Layer::Raster(r))) => out.push(r),
                Some(LayerNode::Group(_)) => self.collect_raster_layers(child_id, out),
                _ => {}
            }
        }
    }

    /// Every content layer (raster + void) in the tree, regardless of
    /// visibility. Both kinds share the standard blend pipeline and live
    /// in the unified compositor `layer_cache`, so the GPU sync path only
    /// needs to know "this is a layer the compositor manages"; kind
    /// dispatch happens once, inside the compositor's `ensure_layer`.
    pub fn all_content_layers(&self) -> Vec<&Layer> {
        let mut out = Vec::new();
        self.collect_content_layers(self.root, &mut out);
        out
    }

    /// Move every content layer that carries its content through a document
    /// transform by the plane affine `m` (see [`Layer::apply_plane_affine`]),
    /// returning `(id, old, new)` for each one moved so the operation can be
    /// undone. The document half of a canvas flip, rotate or rescale.
    pub fn apply_plane_affine_to_layers(
        &mut self,
        m: &crate::transform::Affine2D,
    ) -> Vec<(
        LayerId,
        crate::transform::Transform,
        crate::transform::Transform,
    )> {
        let ids: Vec<LayerId> = self.all_content_layers().iter().map(|l| l.id()).collect();
        ids.into_iter()
            .filter_map(|id| {
                let (old, new) = self.layer_mut(id)?.apply_plane_affine(m)?;
                Some((id, old, new))
            })
            .collect()
    }

    fn collect_content_layers<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a Layer>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                // Filter layers transform the group accumulator rather than
                // contributing a texture; they are realized by the
                // compositor's filter arm, not the standard blend walk.
                Some(LayerNode::Layer(l)) if l.is_blend_content() => out.push(l),
                Some(LayerNode::Group(_)) => self.collect_content_layers(child_id, out),
                _ => {}
            }
        }
    }

    /// The nearest ancestor of `id` whose children composite into their own
    /// accumulator: where `id`'s contribution actually lands.
    ///
    /// A passthrough group has no accumulator of its own: its children inline
    /// into whatever accumulator it inlines into, which is what makes an effect
    /// inside one transform its grandparent's content rather than just its
    /// siblings'. So the walk skips passthrough groups and stops at the first
    /// isolated one, or at the root, which always owns one.
    ///
    /// Structural and GPU-free, which is why it lives here rather than being
    /// re-derived from whatever the compose walk happens to be carrying.
    pub fn accumulator_host_of(&self, id: LayerId) -> Option<LayerId> {
        let mut cursor = self.parent_of(id)?;
        loop {
            if cursor == self.root {
                return Some(self.root);
            }
            match self.find_node(cursor) {
                Some(LayerNode::Group(g)) if !g.passthrough => return Some(cursor),
                _ => cursor = self.parent_of(cursor)?,
            }
        }
    }

    pub fn all_groups(&self) -> Vec<&LayerGroup> {
        let mut out = Vec::new();
        self.collect_groups(self.root, &mut out);
        out
    }

    fn collect_groups<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a LayerGroup>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            if let Some(LayerNode::Group(child)) = self.find_node(child_id) {
                out.push(child);
                self.collect_groups(child_id, out);
            }
        }
    }

    /// Host ids of every node whose in-place result must be captured before it
    /// runs *and* which carries a visible mask: the set the compositor must
    /// keep a snapshot buffer for. Kind-agnostic: it asks each node
    /// [`LayerNode::needs_before_snapshot`] rather than enumerating which kinds
    /// qualify, so a new in-place kind is picked up with no edit here.
    pub fn snapshot_in_place_hosts(&self) -> Vec<LayerId> {
        let mut out = Vec::new();
        self.collect_masked_in_place(self.root, &mut out);
        out
    }

    fn collect_masked_in_place(&self, group_id: LayerId, out: &mut Vec<LayerId>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            let Some(node) = self.find_node(child_id) else {
                continue;
            };
            if node.needs_before_snapshot() && self.visible_mask_of(child_id).is_some() {
                out.push(child_id);
            }
            if matches!(node, LayerNode::Group(_)) {
                self.collect_masked_in_place(child_id, out);
            }
        }
    }

    /// Every filter attached to any host in the tree. The global selection
    /// filter is *not* included (it has no host); use
    /// [`Document::selection_id`] for that.
    pub fn all_filters(&self) -> Vec<&Filter> {
        let mut out = Vec::new();
        self.collect_filters(self.root, &mut out);
        out
    }

    fn collect_filters<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a Filter>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        // Filters on the group itself.
        for &mid in &g.filters {
            if let Some(m) = self.find_filter(mid) {
                out.push(m);
            }
        }
        // Then descend.
        for &child_id in &g.children {
            match self.find_node(child_id) {
                Some(LayerNode::Layer(l)) => {
                    for &mid in l.filters() {
                        if let Some(m) = self.find_filter(mid) {
                            out.push(m);
                        }
                    }
                }
                Some(LayerNode::Group(_)) => self.collect_filters(child_id, out),
                None => {}
            }
        }
    }

    /// Count of the user's tree nodes (layers + groups, excluding the root,
    /// filters, and structural singletons the user cannot delete: the
    /// divider). Backs the "cannot delete the last layer" floor, so it counts
    /// exactly the nodes deletion could take.
    pub fn node_count(&self) -> usize {
        fn walk(doc: &Document, group_id: LayerId, counter: &mut usize) {
            let Some(LayerNode::Group(g)) = doc.find_node(group_id) else {
                return;
            };
            for &child_id in &g.children {
                match doc.find_node(child_id) {
                    Some(n) if n.kind().can_delete => *counter += 1,
                    _ => continue,
                }
                if matches!(doc.find_node(child_id), Some(LayerNode::Group(_))) {
                    walk(doc, child_id, counter);
                }
            }
        }
        let mut n = 0;
        walk(self, self.root, &mut n);
        n
    }

    pub fn flat_layer_index(&self, id: LayerId) -> Option<usize> {
        self.flat_layers().iter().position(|l| l.id() == id)
    }

    /// All tree-node ids (layers + groups) in display order (DFS over the
    /// full tree, descending into every group regardless of visibility or
    /// collapsed-state). Excludes the implicit root and filters. Used by
    /// batch ops that need a stable total order across a selection that
    /// mixes layers and groups, including cross-parent selections.
    ///
    /// Iteration is bottom-of-stack first within each parent's
    /// `children` Vec, so for a panel that displays "top of stack first,"
    /// the last entry in this Vec for a given selection is the
    /// **panel-topmost** member. `merge_layers` uses this to locate the
    /// topmost selected layer across arbitrary parents.
    pub fn all_node_ids_in_order(&self) -> Vec<LayerId> {
        let mut out = Vec::new();
        self.collect_node_ids(self.root, &mut out);
        out
    }

    fn collect_node_ids(&self, group_id: LayerId, out: &mut Vec<LayerId>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            out.push(child_id);
            if matches!(self.find_node(child_id), Some(LayerNode::Group(_))) {
                self.collect_node_ids(child_id, out);
            }
        }
    }

    // ---------------------------------------------------------------
    // Mutation: every entry point that adds, removes, or reparents an
    // entity goes through here so the slotmap, the parent map, and the
    // children/filter Vecs stay consistent.
    // ---------------------------------------------------------------

    /// Add a new raster layer, positioning it relative to `anchor` per
    /// [`Document::resolve_anchor_target`].
    pub fn add_raster_layer(&mut self, anchor: Option<LayerId>) -> LayerId {
        let bounds = self.canvas_rect();
        let name = self.next_name("Layer");
        let id = self.entities.insert_with_key(|key| {
            Entity::Node(LayerNode::Layer(Layer::Raster(RasterLayer::new(
                key, bounds, name,
            ))))
        });
        let target = self.resolve_anchor_target(anchor);
        self.attach_at_target(id, target);
        id
    }

    /// Add a new vector-object layer. Carries no pixel buffer: the compositor
    /// realizes a texture from its `objects` (text/paths) on the next frame and
    /// re-realizes only when the objects/style/transform change. Starts empty;
    /// the engine seeds the first object (e.g. a text block) atomically. Named
    /// `"<stem> N"` after what it is seeded with.
    pub fn add_vector_layer(&mut self, stem: &str, anchor: Option<LayerId>) -> LayerId {
        let name = self.next_name(stem);
        let id = self.entities.insert_with_key(|key| {
            Entity::Node(LayerNode::Layer(Layer::Vector(VectorLayer::new(key, name))))
        });
        let target = self.resolve_anchor_target(anchor);
        self.attach_at_target(id, target);
        id
    }

    /// Add a new void (procedural) layer. Carries no pixel buffer: the
    /// compositor regenerates content each frame from `void_type` + `params`.
    /// Caller is responsible for ensuring `void_type` is a registered void
    /// kind and `params` matches its schema; the engine wrapper does that.
    ///
    /// `display_label` is the registry's `display_name` for the void type
    /// (e.g. `"Noise"`), used as the default layer name so the panel shows
    /// `"Noise 1"`, `"Noise 2"`, … rather than a generic `"Void N"`. The
    /// label is the doc's only knowledge of the registry; the registry
    /// itself lives on the compositor (GPU-coupled) so it can't be
    /// dereferenced here.
    ///
    /// `initial_transform` is the void kind's seeded gizmo affine (the camera's
    /// selfie flip; identity for everything else), set atomically with creation
    /// so it's part of the single add-undo step and round-trips through
    /// save/load like any later gizmo edit.
    pub fn add_void_layer(
        &mut self,
        void_type: String,
        display_label: &str,
        params: Vec<crate::gpu::params::ParamValue>,
        initial_transform: crate::transform::Transform,
        anchor: Option<LayerId>,
    ) -> LayerId {
        let name = self.next_name(display_label);
        let id = self.entities.insert_with_key(|key| {
            let mut layer = VoidLayer::new(key, name, void_type, params);
            layer.transform = initial_transform;
            Entity::Node(LayerNode::Layer(Layer::Void(layer)))
        });
        let target = self.resolve_anchor_target(anchor);
        self.attach_at_target(id, target);
        id
    }

    /// Add a new filter layer: a non-destructive procedural transform that
    /// filters the composite of everything below it. Carries no pixel buffer;
    /// the compositor runs the shared filter pipeline named by `pipeline` over
    /// the running group accumulator each frame.
    ///
    /// `display_label` is the registry's display name for the filter type
    /// (e.g. `"Invert Colors"`), used as the default layer name. The caller
    /// (engine wrapper) is responsible for validating `pipeline` against the
    /// [`FilterPipelineRegistry`](crate::gpu::effect::EffectRegistry);
    /// that registry is GPU-coupled and lives on the compositor, so it can't be
    /// dereferenced here.
    pub fn add_filter_layer(
        &mut self,
        pipeline: String,
        display_label: &str,
        params: Vec<crate::gpu::params::ParamValue>,
        anchor: Option<LayerId>,
    ) -> LayerId {
        let name = self.next_name(display_label);
        let id = self.entities.insert_with_key(|key| {
            Entity::Node(LayerNode::Layer(Layer::Filter(
                crate::layer::FilterLayer::new(key, name, pipeline, params),
            )))
        });
        let target = self.resolve_anchor_target(anchor);
        self.attach_at_target(id, target);
        id
    }

    /// Iterate every void layer in the tree, regardless of visibility. Used
    /// for GPU sync: same shape as [`Self::all_raster_layers`].
    pub fn all_void_layers(&self) -> Vec<&VoidLayer> {
        let mut out = Vec::new();
        self.collect_void_layers(self.root, &mut out);
        out
    }

    fn collect_void_layers<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a VoidLayer>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                Some(LayerNode::Layer(Layer::Void(v))) => out.push(v),
                Some(LayerNode::Group(_)) => self.collect_void_layers(child_id, out),
                _ => {}
            }
        }
    }

    /// Iterate every vector layer in the tree, regardless of visibility. Used
    /// for GPU sync: same shape as [`Self::all_void_layers`].
    pub fn all_vector_layers(&self) -> Vec<&VectorLayer> {
        let mut out = Vec::new();
        self.collect_vector_layers(self.root, &mut out);
        out
    }

    fn collect_vector_layers<'a>(&'a self, group_id: LayerId, out: &mut Vec<&'a VectorLayer>) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                Some(LayerNode::Layer(Layer::Vector(v))) => out.push(v),
                Some(LayerNode::Group(_)) => self.collect_vector_layers(child_id, out),
                _ => {}
            }
        }
    }

    /// Iterate every filter layer in the tree, regardless of visibility or
    /// nesting depth. The compositor uses this to build/refresh each parametric
    /// filter's GPU resources (curves LUT) in the pre-compose ensure phase.
    /// Same shape as [`Self::all_void_layers`].
    pub fn all_filter_layers(&self) -> Vec<&crate::layer::FilterLayer> {
        let mut out = Vec::new();
        self.collect_filter_layers(self.root, &mut out);
        out
    }

    fn collect_filter_layers<'a>(
        &'a self,
        group_id: LayerId,
        out: &mut Vec<&'a crate::layer::FilterLayer>,
    ) {
        let Some(LayerNode::Group(g)) = self.find_node(group_id) else {
            return;
        };
        for &child_id in &g.children {
            match self.find_node(child_id) {
                Some(LayerNode::Layer(Layer::Filter(f))) => out.push(f),
                Some(LayerNode::Group(_)) => self.collect_filter_layers(child_id, out),
                _ => {}
            }
        }
    }

    /// Add a new empty group; positioning follows the same rules as
    /// [`Document::add_raster_layer`].
    pub fn add_group(&mut self, anchor: Option<LayerId>) -> LayerId {
        let name = self.next_name("Group");
        let id = self
            .entities
            .insert_with_key(|key| Entity::Node(LayerNode::Group(LayerGroup::new(key, name))));
        let target = self.resolve_anchor_target(anchor);
        self.attach_at_target(id, target);
        id
    }

    /// Add a [`MaskFilter`] to a host node, returning the new filter's id.
    /// Bounds default to the full canvas for every host kind; the mask then
    /// owns and grows its bounds independently (see [`Self::host_default_bounds`]).
    /// Returns `None` if the host id is unknown.
    ///
    /// Note: only one mask per host is enforced at the UI layer, not here;
    /// the model supports N. Callers that want the singleton invariant should
    /// check [`Document::has_mask`] before adding.
    pub fn add_mask_filter(&mut self, host_id: LayerId) -> Option<LayerId> {
        let bounds = self.host_default_bounds(host_id)?;
        let name = self.next_name("Mask");
        let id = self.entities.insert_with_key(|key| {
            Entity::Filter(Filter {
                id: key,
                common: NodeCommon::new(name),
                kind: FilterKind::mask_with_bounds(bounds),
            })
        });
        // Patch the filter's id field to match its slot key.
        if let Some(Entity::Filter(m)) = self.entities.get_mut(id) {
            m.id = id;
        }
        // Link to the host.
        if let Some(host) = self.find_node_mut(host_id) {
            host.modifiers_mut().push(id);
            self.parent.insert(id, host_id);
            Some(id)
        } else {
            self.entities.remove(id);
            None
        }
    }

    /// Allocate the global selection filter if not already present, sized
    /// to the canvas. Idempotent: returns the filter id either way.
    pub fn ensure_selection_filter(&mut self) -> LayerId {
        if let Some(id) = self.selection {
            return id;
        }
        let bounds = self.canvas_rect();
        let id = self.entities.insert_with_key(|key| {
            let mut m = Filter {
                id: key,
                common: NodeCommon::new("Selection".to_string()),
                kind: FilterKind::selection_with_bounds(bounds),
            };
            // Default `visible = false` mirrors today's "always allocated,
            // .active toggles whether ops respect it" semantics.
            m.common.visible = false;
            Entity::Filter(m)
        });
        // Patch id field to slot key.
        if let Some(Entity::Filter(m)) = self.entities.get_mut(id) {
            m.id = id;
        }
        self.selection = Some(id);
        // Per the plan, the selection lives "at the document root rather than
        // on a host's `filters` list", so no entry in `parent`.
        id
    }

    /// Selection filter id, if allocated.
    pub fn selection_id(&self) -> Option<LayerId> {
        self.selection
    }

    /// True when the selection filter is allocated AND its `common.visible`
    /// flag is set, equivalent to today's `gpu_selection.active`.
    pub fn selection_active(&self) -> bool {
        self.selection
            .and_then(|id| self.find_filter(id))
            .is_some_and(|m| m.common.visible)
    }

    /// Move a tree node to a new position. Filters have no position in the
    /// tree (they hang off a host), so a filter id is refused rather than
    /// smuggled into some group's children.
    pub fn move_layer(&mut self, layer_id: LayerId, target: MoveTarget) {
        if self.is_filter(layer_id) {
            return;
        }
        // A move is a statement about position, applied verbatim. The engine
        // refuses illegal ones before they get here
        // (`check_screen_space_move`); this assert catches a caller that
        // skipped it. The divider is a node in the children list, so the slot
        // alone says which side of the boundary the mover lands on.
        debug_assert!(
            self.screen_space_move_blocker(layer_id, target).is_none(),
            "illegal screen-space move reached Document::move_layer"
        );
        if self.unlink(layer_id).is_none() {
            return;
        }
        let (parent, position) = self.resolve_target_slot(target);
        self.link(layer_id, parent, position);
    }

    /// Place an entity that carries no placement statement of its own (a
    /// paste landing relative to an anchor) at `target`, through the same
    /// boundary policy as any add: the nearest legal slot, never a failure.
    /// The move twin is [`Self::move_layer`], which applies a user-stated
    /// position verbatim.
    pub fn place_layer(&mut self, layer_id: LayerId, target: MoveTarget) {
        if self.is_filter(layer_id) {
            return;
        }
        if self.unlink(layer_id).is_none() {
            return;
        }
        self.attach_at_target(layer_id, target);
    }

    /// Detach `id` and re-link it at `slot`, through the placement policy:
    /// for callers that *derive* a position (grouping, rearranges) rather than
    /// restore a recorded one. The undo twin is [`Self::reinsert_entity`],
    /// which attaches verbatim because it restores a previously-legal state.
    pub fn place_at_slot(&mut self, id: LayerId, slot: TreeSlot) {
        if self.unlink(id).is_none() {
            return;
        }
        let parent = match slot.parent {
            Some(p) if self.find_node(p).is_some() => p,
            _ => self.root,
        };
        self.link_placed(id, parent, Some(slot.position));
    }

    /// Detach an entity (tree node or filter) from its parent, leaving it
    /// parked in `entities` so its id stays stable across undo/redo. Returns
    /// the id on success. Reattach with [`Document::reinsert_entity`]; if the
    /// undo entry is later discarded, call [`Document::remove_entity`] to
    /// actually free it.
    pub fn detach_for_undo(&mut self, id: LayerId) -> Option<LayerId> {
        self.unlink(id)
    }

    /// Reattach a previously detached entity under `parent` at `position`.
    /// `parent` of `None` means the root. The entity's kind decides which of
    /// the parent's lists it lands in, so a filter always returns to a
    /// `filters` list and a node to a `children` list.
    pub fn reinsert_entity(&mut self, id: LayerId, slot: TreeSlot) {
        if !self.entities.contains_key(id) {
            return;
        }
        let parent_id = match slot.parent {
            Some(p) if self.find_node(p).is_some() => p,
            _ => self.root,
        };
        // Verbatim position restore. The divider is a node in the same list,
        // so the index alone says which side of the boundary this is.
        self.link(id, parent_id, Some(slot.position));
    }

    /// Permanently remove an entity (tree node or filter) from `entities`,
    /// along with everything beneath it (descendant nodes, and all filters on
    /// every node in the subtree). Call [`Document::detach_for_undo`] instead
    /// when the caller wants an id-stable detach for undo.
    pub fn remove_entity(&mut self, id: LayerId) {
        if id == self.root {
            return;
        }
        // Unlink first so the parent's list is consistent if anyone observes
        // mid-purge.
        self.unlink(id);
        // Selection sentinel: if this was the selection, clear the field too.
        if self.selection == Some(id) {
            self.selection = None;
        }
        self.purge_subtree(id);
    }

    // ---------------------------------------------------------------
    // Internal helpers: every mutation path funnels through these so
    // the slotmap / parent map / children Vec stay in sync.
    // ---------------------------------------------------------------

    /// Resolve an `Option<LayerId>` parent into a concrete group id, defaulting
    /// to `self.root` on `None` or on an id that isn't a group.
    fn resolve_parent_group(&self, parent: Option<LayerId>) -> LayerId {
        match parent {
            Some(id) if matches!(self.find_node(id), Some(LayerNode::Group(_))) => id,
            _ => self.root,
        }
    }

    /// Link `child` under `parent`, into the list its kind belongs in: a
    /// filter joins `parent`'s modifiers, a tree node joins its children, at
    /// `position` (clamped) or at the end. No-op when `parent` can't hold the
    /// child, so a leaf layer never acquires tree children.
    ///
    /// Verbatim: the slot is attached exactly as given. A caller with no
    /// placement statement of its own (an add, a paste) goes through
    /// [`Self::link_placed`] instead, which applies the boundary policy first.
    fn link(&mut self, child: LayerId, parent: LayerId, position: Option<usize>) {
        let slot = if self.is_filter(child) {
            ChildSlot::Filter
        } else {
            ChildSlot::Child
        };
        let Some(node) = self.find_node_mut(parent) else {
            return;
        };
        if node.attach_child(child, slot, position) {
            self.parent.insert(child, parent);
        }
    }

    /// [`Self::link`], preceded by the screen-space placement policy: the
    /// child lands at the nearest slot to the requested one that keeps the
    /// boundary invariant, nothing above the divider that cannot render
    /// there.
    ///
    /// This is why an add or a paste never fails. Landing a new layer is not a
    /// statement about placement, so a child that does not qualify for a
    /// screen-space slot is redirected to the topmost canvas-space slot
    /// (directly below the divider), which is the closest position it is
    /// allowed to occupy. A *move* is such a statement, and the engine refuses
    /// those outright rather than quietly putting the node somewhere else.
    ///
    /// The redirect crosses parents because it has to: every position inside a
    /// run group is above the divider, so for a disqualified child there is no
    /// legal slot anywhere in that subtree and the nearest one is out at the
    /// root, below the divider.
    fn link_placed(&mut self, child: LayerId, parent: LayerId, position: Option<usize>) {
        let slot = if self.is_filter(child) {
            ChildSlot::Filter
        } else {
            ChildSlot::Child
        };
        let (parent, position) = self.redirect_ineligible_insert(child, parent, slot, position);
        self.link(child, parent, position);
    }

    /// The placement policy behind [`Self::link_placed`]: the requested slot,
    /// or (for a child that cannot render in screen space asked to land there
    ///) the topmost canvas-space slot, directly below the divider.
    fn redirect_ineligible_insert(
        &self,
        child: LayerId,
        parent: LayerId,
        slot: ChildSlot,
        position: Option<usize>,
    ) -> (LayerId, Option<usize>) {
        // A filter hangs off its host and has no position relative to the
        // divider, so the boundary has nothing to say about it.
        if slot != ChildSlot::Child {
            return (parent, position);
        }
        if self
            .find_node(child)
            .is_some_and(|node| node.supports_screen_space(self))
        {
            return (parent, position);
        }
        let Some(div) = self.divider_position() else {
            return (parent, position);
        };
        if parent != self.root {
            if self.in_screen_space_region(parent) {
                return (self.root, Some(div));
            }
            return (parent, position);
        }
        let n = self.children_of(self.root).len();
        let at = position.map_or(n, |p| p.min(n));
        if at > div {
            return (parent, Some(div));
        }
        (parent, position)
    }

    /// Unlink an entity from its parent, whichever of the parent's two lists
    /// held it, and drop the parent-map entry. Returns the id if it was
    /// linked, `None` if it was the root or already orphaned.
    ///
    /// Kind-agnostic on purpose: the parent knows which list a child is in, so
    /// no caller has to, and a filter can't be half-detached by being unlinked
    /// through the wrong path.
    fn unlink(&mut self, id: LayerId) -> Option<LayerId> {
        if id == self.root {
            return None;
        }
        let parent_id = self.parent.remove(id)?;
        if let Some(parent) = self.find_node_mut(parent_id) {
            parent.detach_child(id);
        }
        Some(id)
    }

    /// Resolve a UI "anchor" (typically the currently selected node in the
    /// layers panel) into a [`MoveTarget`] that places a newly-created node
    /// where the artist expects.
    ///
    /// - `None` / unknown / stale id → top of canvas space.
    /// - Filter id → recurse against the filter's host.
    /// - Group id → top of that group's children.
    /// - Layer id → sibling immediately above the anchor.
    pub fn resolve_anchor_target(&self, anchor: Option<LayerId>) -> MoveTarget {
        // One shared fallback for every case with no usable anchor: the top of
        // canvas space, directly below the divider. "Top of root" would mean
        // the top of *screen* space, which no anchorless add is asking for.
        let fallback = || MoveTarget::Before(self.divider_id());
        let Some(id) = anchor else {
            return fallback();
        };
        if self.is_filter(id) {
            return match self.parent.get(id).copied() {
                Some(host) => self.resolve_anchor_target(Some(host)),
                None => fallback(),
            };
        }
        match self.find_node(id) {
            // An add anchored on the divider itself is not asking for screen
            // space; it gets the same top-of-canvas default.
            Some(n) if n.is_screen_space_boundary() => fallback(),
            Some(LayerNode::Group(_)) => MoveTarget::IntoGroupTop(id),
            Some(LayerNode::Layer(_)) => MoveTarget::After(id),
            None => fallback(),
        }
    }

    /// Where a [`MoveTarget`] points right now: the parent to attach under
    /// and the position within it, `None` meaning "at the end". Resolved
    /// against the current tree, so a mover must unlink first.
    fn resolve_target_slot(&self, target: MoveTarget) -> (LayerId, Option<usize>) {
        match target {
            MoveTarget::Before(ref_id) => match self.parent_of(ref_id) {
                Some(parent_id) => {
                    let pos = self
                        .children_of(parent_id)
                        .iter()
                        .position(|c| *c == ref_id)
                        .unwrap_or(0);
                    (parent_id, Some(pos))
                }
                None => (self.root, None),
            },
            MoveTarget::After(ref_id) => match self.parent_of(ref_id) {
                Some(parent_id) => {
                    let pos = self
                        .children_of(parent_id)
                        .iter()
                        .position(|c| *c == ref_id)
                        .map(|p| p + 1);
                    (parent_id, pos)
                }
                None => (self.root, None),
            },
            MoveTarget::IntoGroupTop(group_id) => (self.resolve_parent_group(Some(group_id)), None),
            MoveTarget::IntoGroupBottom(group_id) => {
                (self.resolve_parent_group(Some(group_id)), Some(0))
            }
        }
    }

    /// Apply a [`MoveTarget`] to a node already unlinked from the tree, through
    /// the placement policy: the add/paste path, for callers with no placement
    /// statement of their own.
    fn attach_at_target(&mut self, node: LayerId, target: MoveTarget) {
        let (parent, position) = self.resolve_target_slot(target);
        self.link_placed(node, parent, position);
    }

    /// Recursively remove a subtree (the node, its descendants, and every
    /// filter on every node in the subtree) from `entities` and the parent
    /// map. Caller is responsible for unlinking the subtree's root from its
    /// parent first.
    fn purge_subtree(&mut self, id: LayerId) {
        // Collect ids depth-first so we can remove them all without holding
        // borrows across `entities.remove` calls.
        let mut nodes_to_purge = Vec::new();
        self.collect_subtree_ids(id, &mut nodes_to_purge);
        for nid in nodes_to_purge {
            // Drop filters attached to this node first.
            let mod_ids: Vec<LayerId> = match self.find_node(nid) {
                Some(n) => n.filters().to_vec(),
                None => Vec::new(),
            };
            for mid in mod_ids {
                self.parent.remove(mid);
                self.entities.remove(mid);
            }
            self.parent.remove(nid);
            self.entities.remove(nid);
        }
    }

    fn collect_subtree_ids(&self, id: LayerId, out: &mut Vec<LayerId>) {
        out.push(id);
        if let Some(LayerNode::Group(g)) = self.find_node(id) {
            // Clone to avoid holding the borrow while recursing.
            let children: Vec<LayerId> = g.children.clone();
            for child in children {
                self.collect_subtree_ids(child, out);
            }
        }
    }

    /// Creation-default bounds for a fresh mask on `host_id`: the full canvas,
    /// for every host kind. A mask owns its bounds independently of its host
    /// (it grows itself via `grow_filter`); the host's extent is only a
    /// historical seed, not a runtime dependency, mirroring Krita's
    /// parent-extent *fallback* (a default bbox, not a coupling). The
    /// mask-apply pass samples the mask in its own space, so the default size
    /// is just "cover the visible canvas".
    fn host_default_bounds(&self, host_id: LayerId) -> Option<CanvasRect> {
        // `?` keeps the "unknown host → no mask" guard the callers rely on.
        self.find_node(host_id)?;
        Some(self.canvas_rect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_layers() {
        let mut doc = Document::new(256, 256);
        let id = doc.add_raster_layer(None);
        assert_eq!(doc.flat_layers().len(), 1);
        assert_eq!(doc.flat_layers()[0].id(), id);
    }

    #[test]
    fn effective_visible_walks_ancestors() {
        // Camera void's GPU-saving gates rely on this helper being honest
        // about parent visibility: a layer whose own eye is on but whose
        // parent group is hidden must report effective_visible = false,
        // otherwise the camera keeps uploading frames behind a hidden group.
        let mut doc = Document::new(256, 256);
        let outer = doc.add_group(None);
        let inner = doc.add_group(Some(outer));
        let leaf = doc.add_raster_layer(Some(inner));

        assert!(doc.effective_visible(leaf), "all visible → true");

        if let Some(LayerNode::Group(g)) = doc.find_node_mut(outer) {
            g.common.visible = false;
        }
        assert!(
            !doc.effective_visible(leaf),
            "outer group hidden → leaf not effective-visible even though its own eye is on",
        );

        if let Some(LayerNode::Group(g)) = doc.find_node_mut(outer) {
            g.common.visible = true;
        }
        if let Some(node) = doc.find_node_mut(leaf) {
            // SAFETY of pattern: this is just toggling the bool on the
            // raster's LayerCommon; using the trait getter would require
            // an extra borrow gymnastics.
            match node {
                LayerNode::Layer(crate::layer::Layer::Raster(r)) => r.common.visible = false,
                _ => unreachable!(),
            }
        }
        assert!(!doc.effective_visible(leaf), "leaf's own eye off → false");
    }

    #[test]
    fn mask_on_filter_layer_resolves_without_colliding_with_the_effect() {
        // A mask added to a filter layer must land in the filter's polymorphic
        // `filters` list, resolve via `mask_filter`, and leave the procedural
        // effect (`pipeline`/`params`) untouched: the no-collision property
        // that makes filter layers carry masks like any other host. Pins it so
        // a future change to the `filters` Vec can't silently break it.
        let mut doc = Document::new(64, 64);
        let filter = doc.add_filter_layer("invert".to_string(), "Invert", Vec::new(), None);

        let mask_id = doc.add_mask_filter(filter).expect("filter is a valid host");

        // Resolves through the generic host-mask path.
        assert_eq!(
            doc.mask_filter(filter).map(|m| m.id),
            Some(mask_id),
            "mask must resolve via the generic mask_filter() path",
        );
        // Landed in the filter's own `filters` list.
        let node = doc.find_node(filter).expect("filter node present");
        assert!(
            node.filters().contains(&mask_id),
            "mask id must be in the filter layer's filters list",
        );
        // The procedural effect is untouched; `compose_filter_arm` builds it
        // from `pipeline`/`params`, never from `filters`.
        match node {
            LayerNode::Layer(Layer::Filter(f)) => {
                assert_eq!(f.pipeline, "invert", "filter pipeline must be untouched");
                assert!(f.params.is_empty(), "invert is parameter-free");
                assert_eq!(f.filters, vec![mask_id], "only the mask is attached");
            }
            _ => unreachable!("filter node is a Filter layer"),
        }

        // A visible mask on the filter makes it an in-place masked host, so the
        // compositor's ensure-trigger picks it up.
        assert!(
            node.composites_in_place(),
            "filter layer composites in place"
        );
        assert_eq!(
            doc.snapshot_in_place_hosts(),
            Vec::<LayerId>::new(),
            "an effect layer redirects into a scratch, so it needs no snapshot",
        );
    }

    #[test]
    fn flat_layers_respects_group_visibility() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let g1 = doc.add_group(None);
        let l2 = doc.add_raster_layer(Some(g1));

        let flat = doc.flat_layers();
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].id(), l1);
        assert_eq!(flat[1].id(), l2);

        if let Some(LayerNode::Group(g)) = doc.find_node_mut(g1) {
            g.common.visible = false;
        }
        let flat = doc.flat_layers();
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].id(), l1);
    }

    #[test]
    fn move_layer_between_groups() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let g1 = doc.add_group(None);
        let l2 = doc.add_raster_layer(Some(g1));

        doc.move_layer(l2, MoveTarget::Before(l1));
        let flat = doc.flat_layers();
        assert_eq!(flat[0].id(), l2);
        assert_eq!(flat[1].id(), l1);
    }

    #[test]
    fn nested_groups_flatten_correctly() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let g1 = doc.add_group(None);
        let l2 = doc.add_raster_layer(Some(g1));

        let flat = doc.flat_layers();
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].id(), l1);
        assert_eq!(flat[1].id(), l2);
    }

    #[test]
    fn remove_group_removes_children() {
        let mut doc = Document::new(256, 256);
        let g1 = doc.add_group(None);
        let _l1 = doc.add_raster_layer(Some(g1));

        doc.remove_entity(g1);
        assert!(doc.flat_layers().is_empty());
    }

    #[test]
    fn detach_insert_roundtrip() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);
        let l3 = doc.add_raster_layer(None);

        doc.move_layer(l1, MoveTarget::After(l3));
        let flat = doc.flat_layers();
        assert_eq!(flat[0].id(), l2);
        assert_eq!(flat[1].id(), l3);
        assert_eq!(flat[2].id(), l1);
    }

    #[test]
    fn add_modifier_attaches_to_host() {
        let mut doc = Document::new(256, 256);
        let l = doc.add_raster_layer(None);
        assert!(doc.filters_of(l).is_empty());

        let mod_id = doc.add_mask_filter(l).unwrap();
        assert_eq!(doc.filters_of(l).len(), 1);
        assert_eq!(doc.mask_filter_id(l), Some(mod_id));

        assert!(doc.is_filter(mod_id));
        assert!(!doc.is_filter(l));
    }

    #[test]
    fn remove_modifier_detaches() {
        let mut doc = Document::new(256, 256);
        let l = doc.add_raster_layer(None);
        let mod_id = doc.add_mask_filter(l).unwrap();

        doc.remove_entity(mod_id);
        assert!(doc.filters_of(l).is_empty());
        assert!(!doc.is_filter(mod_id));
        // Truly purged from entities (not just unlinked).
        assert!(doc.find_filter(mod_id).is_none());
    }

    #[test]
    fn pixel_buffer_dispatches_layer_or_modifier() {
        let mut doc = Document::new(256, 256);
        let l = doc.add_raster_layer(None);
        let mod_id = doc.add_mask_filter(l).unwrap();

        let layer_buf = doc.pixel_buffer(l).unwrap();
        assert_eq!(layer_buf.format, wgpu::TextureFormat::Rgba8Unorm);

        let mask_buf = doc.pixel_buffer(mod_id).unwrap();
        assert_eq!(mask_buf.format, wgpu::TextureFormat::R8Unorm);

        let g = doc.add_group(None);
        assert!(doc.pixel_buffer(g).is_none());
    }

    #[test]
    fn modifier_host_lookup() {
        let mut doc = Document::new(256, 256);
        let l = doc.add_raster_layer(None);
        let mod_id = doc.add_mask_filter(l).unwrap();

        let host = doc.find_filter_host(mod_id).unwrap();
        assert_eq!(host.id(), l);
        assert_eq!(doc.parent_of(mod_id), Some(l));
    }

    // -----------------------------------------------------------------
    // Slotmap-invariant regression tests.
    // -----------------------------------------------------------------

    #[test]
    fn stale_id_returns_none() {
        // After purging a layer, looking it up by its old id MUST return
        // None; slotmap's generational keys make this safe even after
        // another layer is allocated into the same slot.
        let mut doc = Document::new(256, 256);
        let stale = doc.add_raster_layer(None);
        doc.remove_entity(stale);
        // Allocate something else; the slot may be recycled with a bumped
        // generation. The stale key must still not resolve.
        let _other = doc.add_raster_layer(None);
        assert!(doc.find_node(stale).is_none());
        assert!(doc.layer(stale).is_none());
        assert!(doc.parent_of(stale).is_none());
        assert!(!doc.is_filter(stale));
    }

    #[test]
    fn parent_index_consistent_after_move() {
        let mut doc = Document::new(256, 256);
        let g1 = doc.add_group(None);
        let g2 = doc.add_group(None);
        let l = doc.add_raster_layer(Some(g1));
        assert_eq!(doc.parent_of(l), Some(g1));
        doc.move_layer(l, MoveTarget::IntoGroupTop(g2));
        assert_eq!(doc.parent_of(l), Some(g2));
        // And g1 no longer references it.
        assert!(!doc.children_of(g1).contains(&l));
        assert!(doc.children_of(g2).contains(&l));
    }

    #[test]
    fn detach_for_undo_preserves_id() {
        // Detach is orphan-keep: id stays valid in `entities`, filters
        // attached to the detached node stay attached, and reattach restores
        // everything at the requested position.
        let mut doc = Document::new(256, 256);
        let l = doc.add_raster_layer(None);
        let m = doc.add_mask_filter(l).unwrap();

        let slot = doc.slot_of(l).unwrap();

        let detached = doc.detach_for_undo(l).unwrap();
        assert_eq!(detached, l);
        assert!(doc.parent_of(l).is_none());
        // Still resolvable in entities.
        assert!(doc.find_node(l).is_some());
        // Filter still attached to the detached node.
        assert_eq!(doc.parent_of(m), Some(l));
        assert_eq!(doc.filters_of(l), &[m]);
        // Not in the tree.
        assert!(doc.flat_layers().is_empty());

        doc.reinsert_entity(l, slot);
        assert_eq!(doc.parent_of(l), slot.parent.or(Some(doc.root)));
        assert_eq!(doc.flat_layers().len(), 1);
        assert_eq!(doc.mask_filter_id(l), Some(m));
    }

    #[test]
    fn purge_subtree_frees_descendants() {
        // remove_node must actually purge from `entities`, not just unlink.
        let mut doc = Document::new(256, 256);
        let g = doc.add_group(None);
        let l = doc.add_raster_layer(Some(g));
        let m = doc.add_mask_filter(l).unwrap();
        let inner_g = doc.add_group(None);
        // Reparent inner_g under g.
        doc.move_layer(inner_g, MoveTarget::IntoGroupTop(g));
        let inner_l = doc.add_raster_layer(Some(inner_g));

        doc.remove_entity(g);
        for id in [g, l, m, inner_g, inner_l] {
            assert!(
                doc.entities.get(id).is_none(),
                "{:?} should have been purged from entities",
                id.to_ffi()
            );
        }
    }

    // -----------------------------------------------------------------
    // Anchor-aware insertion (`add_raster_layer` / `add_group` with an
    // optional anchor that points at the currently-selected node).
    // -----------------------------------------------------------------

    #[test]
    fn add_raster_layer_no_anchor_lands_at_root_top() {
        let mut doc = Document::new(256, 256);
        let _l1 = doc.add_raster_layer(None);
        let _l2 = doc.add_raster_layer(None);
        let new_id = doc.add_raster_layer(None);
        assert_eq!(doc.canvas_space_children().last().copied(), Some(new_id));
    }

    #[test]
    fn add_raster_layer_with_layer_anchor_lands_above() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);
        let l3 = doc.add_raster_layer(None);
        let new_id = doc.add_raster_layer(Some(l1));
        assert_eq!(doc.canvas_space_children(), &[l1, new_id, l2, l3]);
    }

    #[test]
    fn add_raster_layer_with_layer_anchor_inside_group() {
        let mut doc = Document::new(256, 256);
        let g = doc.add_group(None);
        let inner_a = doc.add_raster_layer(Some(g));
        let inner_b = doc.add_raster_layer(Some(g));
        let new_id = doc.add_raster_layer(Some(inner_a));
        assert_eq!(doc.parent_of(new_id), Some(g));
        assert_eq!(doc.children_of(g), &[inner_a, new_id, inner_b]);
    }

    #[test]
    fn add_raster_layer_with_group_anchor_lands_inside_group_top() {
        let mut doc = Document::new(256, 256);
        let g = doc.add_group(None);
        let inner_a = doc.add_raster_layer(Some(g));
        let new_id = doc.add_raster_layer(Some(g));
        assert_eq!(doc.parent_of(new_id), Some(g));
        assert_eq!(doc.children_of(g), &[inner_a, new_id]);
    }

    #[test]
    fn add_raster_layer_with_mask_anchor_lands_above_host() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);
        let mask = doc.add_mask_filter(l1).unwrap();
        let new_id = doc.add_raster_layer(Some(mask));
        // Filter resolves to its host layer → After(host) in root.
        assert_eq!(doc.canvas_space_children(), &[l1, new_id, l2]);
    }

    #[test]
    fn add_raster_layer_with_stale_anchor_falls_back_to_root_top() {
        let mut doc = Document::new(256, 256);
        let stale = doc.add_raster_layer(None);
        doc.remove_entity(stale);
        let _other = doc.add_raster_layer(None);
        let new_id = doc.add_raster_layer(Some(stale));
        assert_eq!(doc.canvas_space_children().last().copied(), Some(new_id));
    }

    #[test]
    fn add_group_with_layer_anchor_lands_above() {
        let mut doc = Document::new(256, 256);
        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);
        let new_g = doc.add_group(Some(l1));
        assert_eq!(doc.canvas_space_children(), &[l1, new_g, l2]);
    }

    #[test]
    fn add_group_with_group_anchor_lands_inside() {
        let mut doc = Document::new(256, 256);
        let outer = doc.add_group(None);
        let inner_l = doc.add_raster_layer(Some(outer));
        let new_g = doc.add_group(Some(outer));
        assert_eq!(doc.parent_of(new_g), Some(outer));
        assert_eq!(doc.children_of(outer), &[inner_l, new_g]);
    }

    /// A filter belongs to its host's `filters` list and to no `children`
    /// list, whichever detach/attach pair moved it. The two lists used to be
    /// reachable from the wrong primitive, so a mask could be detached as a
    /// node (leaving it in `filters`) or reattached as one (landing it in
    /// `root.children`).
    #[test]
    fn detaching_a_filter_by_the_node_path_still_unlinks_it_from_its_host() {
        let mut doc = Document::new(256, 256);
        let host = doc.add_raster_layer(None);
        let mask = doc.add_mask_filter(host).expect("mask");

        doc.detach_for_undo(mask);

        assert!(
            !doc.filters_of(host).contains(&mask),
            "mask must leave its host's filter list, got {:?}",
            doc.filters_of(host)
        );
        assert_eq!(doc.parent_of(mask), None);
    }

    #[test]
    fn reinserting_a_filter_puts_it_back_on_its_host_not_in_root_children() {
        let mut doc = Document::new(256, 256);
        let host = doc.add_raster_layer(None);
        let mask = doc.add_mask_filter(host).expect("mask");
        let slot = doc.slot_of(mask).expect("filter slot");

        doc.detach_for_undo(mask);
        doc.reinsert_entity(mask, slot);

        assert_eq!(doc.filters_of(host), &[mask]);
        assert_eq!(doc.parent_of(mask), Some(host));
        assert!(
            !doc.children_of(doc.root).contains(&mask),
            "a filter must never appear in a children list, got {:?}",
            doc.children_of(doc.root)
        );
    }

    /// Restoring a filter puts it back at its original index rather than
    /// appending, so undoing the removal of one of several modifiers doesn't
    /// silently reorder the stack.
    #[test]
    fn reinserting_a_filter_restores_its_original_index() {
        let mut doc = Document::new(256, 256);
        let host = doc.add_raster_layer(None);
        let first = doc.add_mask_filter(host).expect("first filter");
        let second = doc.add_mask_filter(host).expect("second filter");
        assert_eq!(doc.filters_of(host), &[first, second]);

        let slot = doc.slot_of(first).expect("filter slot");
        doc.detach_for_undo(first);
        doc.reinsert_entity(first, slot);

        assert_eq!(doc.filters_of(host), &[first, second]);
    }

    /// Moving a filter id through the node-move path must not smuggle it into
    /// a `children` list; a mask has no position in the tree.
    #[test]
    fn move_layer_refuses_to_relocate_a_filter() {
        let mut doc = Document::new(256, 256);
        let host = doc.add_raster_layer(None);
        let other = doc.add_raster_layer(None);
        let mask = doc.add_mask_filter(host).expect("mask");

        doc.move_layer(mask, MoveTarget::Before(other));

        assert_eq!(
            doc.filters_of(host),
            &[mask],
            "mask must stay on its host after an attempted node move"
        );
        assert_eq!(doc.parent_of(mask), Some(host));
        assert!(!doc.children_of(doc.root).contains(&mask));
    }

    /// `remove_entity` frees descendants as well as the entity itself, for both
    /// kinds: the node path used to purge the subtree while the filter path
    /// only dropped the entity.
    #[test]
    fn remove_entity_purges_a_subtree_and_a_filter_alike() {
        let mut doc = Document::new(256, 256);
        let group = doc.add_group(None);
        let child = doc.add_raster_layer(Some(group));
        let child_mask = doc.add_mask_filter(child).expect("mask");

        doc.remove_entity(group);
        assert!(doc.find_node(group).is_none());
        assert!(doc.find_node(child).is_none());
        assert!(doc.find_filter(child_mask).is_none());

        let host = doc.add_raster_layer(None);
        let mask = doc.add_mask_filter(host).expect("mask");
        doc.remove_entity(mask);
        assert!(doc.find_filter(mask).is_none());
        assert!(doc.filters_of(host).is_empty());
        assert!(doc.find_node(host).is_some());
    }

    #[test]
    fn auto_dpi_rounds_to_the_step_with_a_floor() {
        assert_eq!(auto_dpi(1920, 1080), 100.0);
        assert_eq!(auto_dpi(2480, 3508), 200.0);
        assert_eq!(auto_dpi(3840, 2160), 200.0);
        assert_eq!(auto_dpi(5000, 5000), 350.0);
        assert_eq!(auto_dpi(4096, 4096), 300.0);
        // Below the floor the "same physical area" rule bends rather than
        // handing a tiny document a DPI near zero.
        assert_eq!(auto_dpi(500, 500), AUTO_DPI_STEP);
        assert_eq!(auto_dpi(100, 100), AUTO_DPI_STEP);
        assert_eq!(auto_dpi(1, 1), AUTO_DPI_STEP);
    }

    #[test]
    fn reference_document_derives_the_reference_dpi() {
        // The literal is pinned to the one physical anchor: the reference
        // document's own pixel count over its area is the reference DPI.
        let derived = ((1920.0 * 1080.0) / REFERENCE_AREA_SQ_IN).sqrt();
        assert!(
            (derived - REFERENCE_DPI).abs() < 1e-3,
            "derived {derived} should be the reference DPI"
        );
        assert_eq!(auto_dpi(1920, 1080), REFERENCE_DPI);
    }

    #[test]
    fn factor_is_one_at_the_reference() {
        assert_eq!(canvas_per_reference_px(REFERENCE_DPI), 1.0);
        assert_eq!(canvas_per_reference_px(200.0), 2.0);
        assert_eq!(canvas_per_reference_px(25.0), 0.25);
    }

    #[test]
    fn a_fresh_document_is_a_reference_pixel_document() {
        assert_eq!(Document::new(64, 64).dpi, REFERENCE_DPI);
    }
}
