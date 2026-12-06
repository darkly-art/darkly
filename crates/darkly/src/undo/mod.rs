mod canvas_geometry;
mod canvas_resize;
mod compound;
mod filter;
mod gpu_region;
mod layer;
mod mask_property;
mod pixel_bounds;
pub mod property;
mod selection;
mod selection_metadata;
mod tombstones;

pub use canvas_geometry::CanvasGeometryAction;
pub use canvas_resize::CanvasResizeAction;
pub use compound::CompoundAction;
pub use filter::{NodeLockedAction, NodeVisibleAction};
pub use gpu_region::GpuRegionAction;
pub use layer::{
    BakeLayersAction, BakeSourceSlot, DuplicateAction, EntityAddAction, EntityRemoveAction,
    LayerMoveAction,
};
pub use mask_property::MaskLinkedToHostAction;
pub use pixel_bounds::PixelBoundsAction;
pub use property::PropertyAction;
pub use selection::SelectionAction;
pub use selection_metadata::SelectionMetadataAction;

use crate::document::Document;
use crate::gpu::compositor::Compositor;
use crate::gpu::region_store::UndoRegionEntry;

/// A reversible action that can be undone and redone.
///
/// Each action stores enough state to flip-flop: calling `undo()` transforms
/// the internal state so that a subsequent `redo()` reverses it, and vice versa.
/// The action is moved between the undo and redo stacks as a single `Box<dyn UndoAction>`.
pub trait UndoAction {
    /// Reverse this action's document changes. GPU pixel restores are run by
    /// the engine through [`gpu_region_entries_mut`](Self::gpu_region_entries_mut).
    fn undo(&mut self, doc: &mut Document);

    /// Re-apply this action's document changes.
    fn redo(&mut self, doc: &mut Document);

    /// Try to coalesce a property change into this action.
    /// Only `PropertyAction` overrides this; all others return false.
    fn try_coalesce_property(&mut self, _other: &PropertyAction) -> bool {
        false
    }

    /// If this is a GPU region action, return a mutable reference to its entry.
    /// The engine uses this to execute GPU texture restores during undo/redo,
    /// then swaps the entry with the forward entry produced by the restore.
    fn gpu_region_entry_mut(&mut self) -> Option<&mut UndoRegionEntry> {
        None
    }

    /// Every GPU region entry this action owns. The engine restores each one
    /// during undo/redo. Defaults to the single [`gpu_region_entry_mut`] entry;
    /// actions that bundle per-node snapshots (image rescale) or aggregate
    /// children (compound) override this to return all of them. The single-
    /// entry default preserves the existing one-region-per-step behaviour.
    ///
    /// [`gpu_region_entry_mut`]: Self::gpu_region_entry_mut
    fn gpu_region_entries_mut(&mut self) -> Vec<&mut UndoRegionEntry> {
        self.gpu_region_entry_mut().into_iter().collect()
    }

    /// If this is a selection GPU action, return a mutable reference to its region entry.
    /// The engine uses this to restore the selection GPU texture during undo/redo.
    fn selection_region_entry_mut(&mut self) -> Option<&mut UndoRegionEntry> {
        None
    }

    /// Swap the selection active flag for undo/redo. `current_active` is the
    /// engine's current `gpu_selection.active` state. Returns the flag value
    /// the engine should set after the swap (i.e. the state before this action).
    /// Returns `None` for non-selection actions.
    fn swap_selection_active(&mut self, _current_active: bool) -> Option<bool> {
        None
    }

    /// Whether this action restores exact document-side selection bounds/cache.
    fn restores_selection_metadata(&self) -> bool {
        false
    }

    /// Called when this action is permanently dropped from both undo and redo
    /// stacks (max_steps overflow, byte-cap eviction, redo-history clear on a
    /// fresh push, or teardown). Owners of tombstoned GPU textures dispose
    /// them here so the compositor's `node_textures` pool never outlives its
    /// owning action.
    fn on_evict(&mut self, _compositor: &mut Compositor) {}

    /// Approximate memory cost of this action, used by [`UndoStack`]'s memory
    /// cap to evict oldest actions when the total exceeds the budget.
    ///
    /// Defaults to `0`: most actions (layer add/remove, property changes,
    /// filter add/remove) hold only structural metadata. GPU region actions
    /// override this to return the pixel byte_size; compound actions sum
    /// children.
    fn byte_cost(&self) -> u64 {
        0
    }
}

/// Memory budget for undo entries. Tiered for WASM vs native because the
/// binding constraint in production is the 32-bit WASM linear-memory heap
/// (shared with layer pixel caches, thumbnails, document state, …), not the
/// host's physical DRAM.
///
/// - **WASM: 128 MB.** Defensive against the 4 GB linear-memory ceiling and
///   stricter per-tab budgets browsers impose. Still admits ~8 full-canvas
///   2048² commits before the cap kicks in.
/// - **Native: 512 MB.** Wider headroom for desktop dev / CI / integration
///   tests so synthetic full-canvas workloads don't fight the budget.
#[cfg(target_arch = "wasm32")]
const DEFAULT_MEMORY_CAP: u64 = 128 << 20;
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_MEMORY_CAP: u64 = 512 << 20;

pub struct UndoStack {
    undo_steps: Vec<Box<dyn UndoAction>>,
    redo_steps: Vec<Box<dyn UndoAction>>,
    max_steps: usize,
    /// Soft cap on `sum(byte_cost) across both stacks`. When exceeded after
    /// a push, oldest entries are evicted FIFO until the total fits.
    memory_cap: u64,
    /// Running sum of `byte_cost` over `undo_steps + redo_steps`. Maintained
    /// incrementally on push/eviction to avoid an O(n) recompute per push.
    total_bytes: u64,
}

impl UndoStack {
    pub fn new(max_steps: usize) -> Self {
        UndoStack {
            undo_steps: Vec::new(),
            redo_steps: Vec::new(),
            max_steps,
            memory_cap: DEFAULT_MEMORY_CAP,
            total_bytes: 0,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn test_undo_len(&self) -> usize {
        self.undo_steps.len()
    }

    /// Running byte cost over both stacks, the figure the memory cap
    /// compares against.
    #[cfg(any(test, feature = "testing"))]
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Push a completed action. Clears redo history.
    ///
    /// Takes `&mut Document` so the chokepoint can run
    /// [`Document::mark_changed`]: every undoable mutation funnels through
    /// here, which makes this the only place change-tracking has to live.
    /// The engine's undo/redo application records a change too, so the
    /// document reads dirty after either; dirtiness is sticky because the
    /// revision only grows (see [`Document::is_dirty`]).
    ///
    /// Returns every action that leaves the stack as a result of this push:
    /// the entire previous redo history (cleared because a fresh action
    /// invalidates it) plus any actions evicted by the `max_steps` cap. The
    /// caller is responsible for invoking `on_evict` on each, typically
    /// through [`crate::engine::DarklyEngine::push_undo`], which threads the
    /// compositor in.
    #[must_use = "evicted actions must have on_evict called to release tombstones"]
    pub fn push(
        &mut self,
        doc: &mut Document,
        action: Box<dyn UndoAction>,
    ) -> Vec<Box<dyn UndoAction>> {
        doc.mark_changed();
        self.push_recorded(action)
    }

    /// [`Self::push`] for an action whose change the document has already
    /// recorded ([`Document::mark_changed`] ran when its pixels changed, as a
    /// brush stroke's does at pen-up), so pushing it is bookkeeping rather
    /// than a new edit: a document saved in between stays clean.
    #[must_use = "evicted actions must have on_evict called to release tombstones"]
    pub fn push_recorded(&mut self, action: Box<dyn UndoAction>) -> Vec<Box<dyn UndoAction>> {
        let mut evicted: Vec<Box<dyn UndoAction>> = std::mem::take(&mut self.redo_steps);
        for a in &evicted {
            self.total_bytes = self.total_bytes.saturating_sub(a.byte_cost());
        }
        self.total_bytes = self.total_bytes.saturating_add(action.byte_cost());
        self.undo_steps.push(action);

        // Step cap.
        if self.undo_steps.len() > self.max_steps {
            let remove = self.undo_steps.len() - self.max_steps;
            let drained: Vec<_> = self.undo_steps.drain(0..remove).collect();
            for a in &drained {
                self.total_bytes = self.total_bytes.saturating_sub(a.byte_cost());
            }
            evicted.extend(drained);
        }

        // Memory cap: drop oldest until the running total fits. Only
        // entries with non-zero byte_cost meaningfully shrink the total;
        // structural-only actions still leave the stack but contribute zero
        // to the budget, so the loop terminates after evicting whichever
        // GPU-region action ends up at the front.
        while self.total_bytes > self.memory_cap && !self.undo_steps.is_empty() {
            let a = self.undo_steps.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(a.byte_cost());
            evicted.push(a);
        }

        evicted
    }

    /// Try to coalesce a `PropertyAction` with the most recent undo step.
    /// If the top of the stack is a `PropertyAction` on the same layer and same
    /// property kind, update its `new_value` instead of pushing a new entry.
    /// This collapses rapid slider drags into a single undo step.
    ///
    /// Marks the document dirty whether the action coalesces or pushes
    /// fresh: coalescing means the artist did something mid-drag, which
    /// is just as much "unsaved work" as a brand-new action.
    ///
    /// Returns evicted actions like [`Self::push`], empty when the action
    /// coalesces into the existing top step (no stack change).
    #[must_use = "evicted actions must have on_evict called to release tombstones"]
    pub fn coalesce_property(
        &mut self,
        doc: &mut Document,
        action: PropertyAction,
    ) -> Vec<Box<dyn UndoAction>> {
        if let Some(top) = self.undo_steps.last_mut() {
            if top.try_coalesce_property(&action) {
                doc.mark_changed();
                return Vec::new();
            }
        }
        self.push(doc, Box::new(action))
    }

    /// Drain both stacks for teardown. Caller must run `on_evict` on every
    /// returned action so tombstoned textures release.
    #[must_use = "drained actions must have on_evict called to release tombstones"]
    pub fn drain_all(&mut self) -> Vec<Box<dyn UndoAction>> {
        let mut all: Vec<Box<dyn UndoAction>> = std::mem::take(&mut self.undo_steps);
        all.append(&mut self.redo_steps);
        self.total_bytes = 0;
        all
    }

    /// Undo the most recent action, if any.
    pub fn undo(&mut self, doc: &mut Document) {
        if let Some(mut action) = self.undo_steps.pop() {
            action.undo(doc);
            self.redo_steps.push(action);
        }
    }

    /// Redo the most recently undone action, if any.
    pub fn redo(&mut self, doc: &mut Document) {
        if let Some(mut action) = self.redo_steps.pop() {
            action.redo(doc);
            self.undo_steps.push(action);
        }
    }

    /// Pop the top undo action without executing it.
    /// The caller is responsible for calling `action.undo(doc)` and then
    /// `complete_undo(action)` to move it to the redo stack.
    pub fn pop_for_undo(&mut self) -> Option<Box<dyn UndoAction>> {
        self.undo_steps.pop()
    }

    /// Move an action to the redo stack after the caller has executed its undo.
    pub fn complete_undo(&mut self, action: Box<dyn UndoAction>) {
        self.redo_steps.push(action);
    }

    /// Pop the top redo action without executing it.
    pub fn pop_for_redo(&mut self) -> Option<Box<dyn UndoAction>> {
        self.redo_steps.pop()
    }

    /// Move an action to the undo stack after the caller has executed its redo.
    pub fn complete_redo(&mut self, action: Box<dyn UndoAction>) {
        self.undo_steps.push(action);
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_steps.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_steps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::Layer;

    #[test]
    fn undo_layer_add_remove() {
        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);

        let id = doc.add_raster_layer(None);

        // Record the add as undoable.
        let slot = doc.slot_of(id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(id, slot)));

        assert_eq!(doc.flat_layers().len(), 1);

        // Undo the add: layer should be removed.
        undo.undo(&mut doc);
        assert_eq!(doc.flat_layers().len(), 0);

        // Redo: layer comes back.
        undo.redo(&mut doc);
        assert_eq!(doc.flat_layers().len(), 1);
    }

    #[test]
    fn undo_layer_remove() {
        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);

        let id = doc.add_raster_layer(None);

        // Remove the layer (undoable).
        let slot = doc.slot_of(id).unwrap();
        let node = doc.detach_for_undo(id).unwrap();
        let _ = undo.push(
            &mut doc,
            Box::new(EntityRemoveAction::new(node, slot, Vec::new())),
        );

        assert_eq!(doc.flat_layers().len(), 0);

        // Undo the remove: layer should come back.
        undo.undo(&mut doc);
        assert_eq!(doc.flat_layers().len(), 1);

        // Redo the remove: layer gone again.
        undo.redo(&mut doc);
        assert_eq!(doc.flat_layers().len(), 0);
    }

    #[test]
    fn undo_layer_move() {
        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);

        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);
        let l3 = doc.add_raster_layer(None);

        // Order: l1, l2, l3 (bottom to top).
        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l1, l2, l3]);

        // Move l1 to the top (after l3).
        let old = doc.slot_of(l1).unwrap();
        doc.move_layer(l1, crate::document::MoveTarget::After(l3));
        let new = doc.slot_of(l1).unwrap();

        let _ = undo.push(&mut doc, Box::new(LayerMoveAction::new(l1, old, new)));

        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l2, l3, l1]);

        // Undo: back to original order.
        undo.undo(&mut doc);
        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l1, l2, l3]);

        // Redo: moved again.
        undo.redo(&mut doc);
        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l2, l3, l1]);
    }

    #[test]
    fn undo_property_change() {
        use super::property::Property;

        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);

        let id = doc.add_raster_layer(None);

        // Change opacity.
        let _ = undo.push(
            &mut doc,
            Box::new(PropertyAction::new(
                id,
                Property::Opacity(1.0),
                Property::Opacity(0.5),
            )),
        );
        if let Some(Layer::Raster(r)) = doc.layer_mut(id) {
            r.blend.opacity = 0.5;
        }

        // Undo: opacity back to 1.0.
        undo.undo(&mut doc);
        if let Some(Layer::Raster(r)) = doc.layer(id) {
            assert!((r.blend.opacity - 1.0).abs() < f32::EPSILON);
        }

        // Redo: opacity back to 0.5.
        undo.redo(&mut doc);
        if let Some(Layer::Raster(r)) = doc.layer(id) {
            assert!((r.blend.opacity - 0.5).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn coalesce_opacity_slider_drag() {
        use super::property::Property;

        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);
        let id = doc.add_raster_layer(None);

        // Simulate a slider drag: opacity goes 1.0 → 0.9 → 0.7 → 0.5 → 0.3
        // Each step captures old from the document, applies new, then coalesces.
        let steps = [0.9_f32, 0.7, 0.5, 0.3];
        for &new_val in &steps {
            let old_val = match doc.layer(id) {
                Some(Layer::Raster(r)) => r.blend.opacity,
                _ => unreachable!(),
            };
            if let Some(Layer::Raster(r)) = doc.layer_mut(id) {
                r.blend.opacity = new_val;
            }
            let _ = undo.coalesce_property(
                &mut doc,
                PropertyAction::new(id, Property::Opacity(old_val), Property::Opacity(new_val)),
            );
        }

        // Should be exactly 1 undo step, not 4.
        assert!(undo.can_undo());
        assert_eq!(doc.layer(id).map(|l| l.blend().opacity), Some(0.3),);

        // Single undo should restore original opacity (1.0), not 0.5.
        undo.undo(&mut doc);
        let after_undo = match doc.layer(id) {
            Some(Layer::Raster(r)) => r.blend.opacity,
            _ => unreachable!(),
        };
        assert!(
            (after_undo - 1.0).abs() < f32::EPSILON,
            "undo should restore original opacity 1.0, got {after_undo}"
        );

        // No more undo steps (the drag was one step).
        assert!(!undo.can_undo());

        // Redo should go back to 0.3.
        undo.redo(&mut doc);
        let after_redo = match doc.layer(id) {
            Some(Layer::Raster(r)) => r.blend.opacity,
            _ => unreachable!(),
        };
        assert!(
            (after_redo - 0.3).abs() < f32::EPSILON,
            "redo should restore final opacity 0.3, got {after_redo}"
        );
    }

    #[test]
    fn dirty_flag_set_by_undo_push() {
        // The single test that proves the chokepoint works: `push` is
        // the one place dirty-tracking lives, so a passing push must
        // flip the bit and every higher-level mutation is wired up by
        // construction.
        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);
        assert!(!doc.is_dirty(), "fresh doc starts clean");

        let id = doc.add_raster_layer(None);
        let slot = doc.slot_of(id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(id, slot)));
        assert!(doc.is_dirty(), "push must flip dirty");
    }

    #[test]
    fn dirty_flag_set_by_coalesce_property() {
        // Slider drags go through `coalesce_property` rather than
        // `push`. The chokepoint flips dirty in both: a mid-drag
        // coalesce is just as much "unsaved work" as a fresh push.
        use super::property::Property;

        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);
        let id = doc.add_raster_layer(None);
        doc.mark_saved(doc.revision); // reset after the add_raster_layer setup

        let _ = undo.coalesce_property(
            &mut doc,
            PropertyAction::new(id, Property::Opacity(1.0), Property::Opacity(0.5)),
        );
        assert!(doc.is_dirty(), "first coalesce push flips dirty");

        doc.mark_saved(doc.revision);
        let _ = undo.coalesce_property(
            &mut doc,
            PropertyAction::new(id, Property::Opacity(0.5), Property::Opacity(0.3)),
        );
        assert!(
            doc.is_dirty(),
            "subsequent coalesce (merging into existing step) still flips dirty"
        );
    }

    #[test]
    fn dirty_flag_sticky_through_undo_redo() {
        // Sticky semantics: undoing back to the original state must
        // *not* clear dirty. The artist worked, then undid; from a
        // "should this prompt before close?" POV the file is still
        // different from the last saved state.
        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);

        let id = doc.add_raster_layer(None);
        let slot = doc.slot_of(id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(id, slot)));
        assert!(doc.is_dirty());

        undo.undo(&mut doc);
        assert!(
            doc.is_dirty(),
            "undo back to original state must NOT clear dirty"
        );

        undo.redo(&mut doc);
        assert!(doc.is_dirty(), "redo also leaves dirty set");
    }

    #[test]
    fn last_confirmed_save_decides_dirty() {
        // Two saves whose writes land out of order: whichever confirmation
        // lands last is what is on disk, so a stale one leaves the document
        // dirty and a current one leaves it clean.
        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);
        let id = doc.add_raster_layer(None);
        let slot = doc.slot_of(id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(id, slot)));
        let stale = doc.revision;
        doc.mark_changed();
        let current = doc.revision;

        doc.mark_saved(current);
        doc.mark_saved(stale);
        assert!(doc.is_dirty(), "the older save's bytes are what is on disk");

        doc.mark_saved(stale);
        doc.mark_saved(current);
        assert!(
            !doc.is_dirty(),
            "the current save's bytes are what is on disk"
        );
    }

    #[test]
    fn revision_bumped_by_undo_push() {
        // The revision counter shares the dirty chokepoint: every push
        // must advance it so observers (e.g. the process recorder) see
        // a change.
        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);
        let before = doc.revision;

        let id = doc.add_raster_layer(None);
        let slot = doc.slot_of(id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(id, slot)));
        assert!(doc.revision > before, "push must bump revision");
    }

    #[test]
    fn revision_bumped_by_coalesce_property_both_branches() {
        // Both coalesce outcomes (fresh push and merge-into-top) are
        // document mutations, so both must advance the revision.
        use super::property::Property;

        let mut doc = Document::new(64, 64);
        let mut undo = UndoStack::new(50);
        let id = doc.add_raster_layer(None);

        let before = doc.revision;
        let _ = undo.coalesce_property(
            &mut doc,
            PropertyAction::new(id, Property::Opacity(1.0), Property::Opacity(0.5)),
        );
        assert!(
            doc.revision > before,
            "fresh-push branch must bump revision"
        );

        let before = doc.revision;
        let _ = undo.coalesce_property(
            &mut doc,
            PropertyAction::new(id, Property::Opacity(0.5), Property::Opacity(0.3)),
        );
        assert!(
            doc.revision > before,
            "merge-into-top branch must bump revision"
        );
    }

    #[test]
    fn undo_add_raster_layer_with_anchor_restores_position() {
        // Adding a layer with an anchor lands it above the anchor; undo +
        // redo must replay it back to the same anchored slot, not to the top
        // of root.
        let mut doc = Document::new(128, 128);
        let mut undo = UndoStack::new(100);

        let l1 = doc.add_raster_layer(None);
        let l2 = doc.add_raster_layer(None);

        // "Add above l1" should land between l1 and l2.
        let new_id = doc.add_raster_layer(Some(l1));
        let slot = doc.slot_of(new_id).unwrap();
        let _ = undo.push(&mut doc, Box::new(EntityAddAction::new(new_id, slot)));

        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l1, new_id, l2]);

        // Undo removes the layer.
        undo.undo(&mut doc);
        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l1, l2]);

        // Redo restores the layer at its anchored position, not at the top.
        undo.redo(&mut doc);
        let flat: Vec<_> = doc.flat_layers().iter().map(|l| l.id()).collect();
        assert_eq!(flat, vec![l1, new_id, l2]);
    }
}
