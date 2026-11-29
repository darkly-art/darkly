//! Copy, cut, paste operations.

use darkly_macros::handlers;

use super::rendering::commit_undo_region;
use super::types::ClipboardExport;
use super::{CopyRequest, DarklyEngine, ReadbackContext, RichCopyMask, RichCopyMetadata};
use crate::clipboard::{
    Clipboard, ClipboardRect, ImageClip, LayerClipboard, MaskClipboard,
    LAYER_CLIPBOARD_SCHEMA_VERSION,
};
use crate::document::{Document, PixelTransformBoundsPolicy};
use crate::gpu::blend_mode;
use crate::gpu::compositor::Compositor;
use crate::gpu::layer_readback::{self, LayerReadbackExtent};
use crate::gpu::paint_target::GpuPaintTarget;
use crate::layer::{Layer, LayerId};
use crate::undo::GpuRegionAction;

#[handlers]
impl DarklyEngine {
    /// Copy the active layer's content (masked by selection) into the internal
    /// clipboard. Kicks off an async GPU readback; the result is available via
    /// `poll_copy_result()` on the next frame. Returns `None` immediately.
    #[handler]
    pub fn copy(&mut self, id: LayerId) -> Option<ClipboardExport> {
        // The copy target is any pixel-bearing node: a raster/void layer, or a
        // filter (the active paint target when editing a mask is the mask
        // filter id directly). `start_copy_readback` gates on the node's
        // texture, so a non-pixel target simply no-ops there.
        if self.doc.layer(id).is_none() && !self.doc.is_filter(id) {
            return None;
        }
        self.start_copy_readback(CopyRequest {
            source: CopySource::Node { id, cut: false },
            rich: None,
        });
        None
    }

    /// Copy the canvas as every visible layer composites it, clipped to the
    /// selection, to the clipboard as an image. Fire-and-forget like
    /// `copy_layer_rich`: the pixels land on `poll_copy_result`.
    #[handler]
    pub fn copy_merged(&mut self) {
        self.start_copy_readback(CopyRequest {
            source: CopySource::Merged,
            rich: None,
        });
    }

    /// Poll for a completed copy result. Returns the ClipboardExport once the
    /// GPU readback has completed (typically the next frame after copy/cut).
    #[handler]
    pub fn poll_copy_result(&mut self) -> Option<ClipboardExport> {
        self.pending_copy_result.take()
    }

    /// Start the readback for a copy, cut or rich copy.
    ///
    /// With a selection whose CPU cache has not landed yet, the request waits
    /// in `pending_copy` and resumes here on `SelectionReadback`.
    ///
    /// The clip is the source's content over the copied region (the
    /// selection's bounds, or the window), built on the CPU by
    /// [`LayerReadbackExtent::clip_rgba`] once the readback lands, with the
    /// selection scaling its coverage. See [`CopySource::carries_uncovered`]
    /// for how much of the region a source carries.
    ///
    /// A cut erases the node in the same submit, after the read: through the
    /// selection (`node.a *= 1 - sel`) with a whole-node undo snapshot, or the
    /// whole node without one.
    pub(crate) fn start_copy_readback(&mut self, req: CopyRequest) {
        if self.has_selection() && self.selection_cpu_cache().is_none() {
            self.pending_copy = Some(req);
            return;
        }
        let CopyRequest { source, rich } = req;
        source.prepare(self);

        let canvas_w = self.doc.width;
        let canvas_h = self.doc.height;
        let canvas_origin = self.doc.canvas_origin;

        let Some((source_extent, format)) = source
            .target(&self.compositor, self.doc.canvas_rect())
            .map(|t| (t.canvas_extent(), t.format()))
        else {
            return;
        };

        let [rx, ry, rw, rh] = self.copy_region_from_selection(canvas_w, canvas_h);
        if rw == 0 || rh == 0 {
            return;
        }
        let region_plane = crate::coord::WindowRect::from_xywh(rx as i32, ry as i32, rw, rh)
            .to_canvas(canvas_origin);
        let clip = if source.carries_uncovered(&self.doc) {
            region_plane
        } else {
            match source_extent.intersect(region_plane) {
                Some(r) => r,
                None => return,
            }
        };
        let clip_window = clip.to_window(canvas_origin);
        // The selection's CPU cache is ready (checked above), so with a
        // selection active this is always `Some`.
        let selection = self.cropped_selection_pixels(
            (clip_window.x0(), clip_window.y0()),
            clip.width,
            clip.height,
        );
        let cut = source.erases();
        let erase_selection = cut.is_some() && selection.is_some();

        // Save the whole node for the selection cut's undo before any modification.
        let cut_snapshot = if erase_selection {
            cut.and_then(|id| self.compositor.node_texture(id))
                .map(|t| t.canvas_frame())
                .and_then(|frame| {
                    self.gpu.encode_ret("cut-save", |encoder| {
                        self.region_scratch.save_region(
                            &self.gpu.device,
                            encoder,
                            &frame,
                            format,
                            frame.canvas_extent,
                        )
                    })
                })
        } else {
            None
        };

        let target = source
            .target(&self.compositor, self.doc.canvas_rect())
            .expect("source target checked above");
        let mut encoder = crate::gpu::paint_target::PaintCommandEncoder::new(
            &self.gpu.device,
            &self.gpu.queue,
            &self.paint_pipelines,
            "copy",
            1,
        );
        let (request, extent) = encoder.with_raw(|raw| {
            layer_readback::request_layer_region_readback(&self.gpu.device, raw, &target, clip)
        });
        if erase_selection {
            target.multiply_alpha_by_inverse_mask(
                &mut encoder,
                &self.paint_pipelines,
                &self.gpu.queue,
                self.compositor
                    .selection_state()
                    .expect("has_selection true → selection_state allocated")
                    .selection_bind_group(),
            );
        }
        if let Some(request) = request {
            self.readbacks.submit(
                request,
                ReadbackContext::Copy {
                    region: clip,
                    extent,
                    selection,
                    rich,
                },
            );
            encoder.submit();
        } else {
            // The texture does not reach the clip: it is all uncovered value.
            encoder.submit();
            self.complete_copy(clip, extent, selection, rich, Vec::new());
        }

        match (cut, cut_snapshot) {
            (Some(id), Some(snap)) => {
                let entry = commit_undo_region(
                    &self.gpu,
                    &self.region_scratch,
                    &mut self.readbacks,
                    "cut-commit",
                    id,
                    &snap,
                );
                self.push_undo(Box::new(GpuRegionAction::new(entry)));
                self.compositor.mark_node_pixels_dirty(id);
            }
            // gpu_clear_layer handles its own undo save/commit.
            (Some(id), None) if !erase_selection => self.gpu_clear_layer(id),
            _ => {}
        }
    }

    /// Determine the copy region from the selection (or full canvas). The
    /// caller has waited for the selection's CPU cache, which backs bounds
    /// that are not known yet.
    fn copy_region_from_selection(&mut self, canvas_w: u32, canvas_h: u32) -> [u32; 4] {
        if !self.has_selection() {
            return [0, 0, canvas_w, canvas_h];
        }
        if self.selection_pixel_bounds().is_none() {
            // Recompute bounds from the CPU cache (populated by the async
            // SelectionReadback after every mutating op).
            let bounds = self.selection_cpu_cache().and_then(|data| {
                crate::mask::pixel_bounds_r8(data, self.doc.width, self.doc.height).map(
                    |[x, y, w, h]| crate::coord::WindowRect::from_xywh(x as i32, y as i32, w, h),
                )
            });
            self.set_selection_pixel_bounds(bounds);
        }
        if let Some(bounds) = self.selection_pixel_bounds() {
            let x = bounds.x0().max(0) as u32;
            let y = bounds.y0().max(0) as u32;
            let w = bounds.width.min(canvas_w.saturating_sub(x));
            let h = bounds.height.min(canvas_h.saturating_sub(y));
            [x, y, w, h]
        } else {
            [0, 0, canvas_w, canvas_h]
        }
    }

    /// Complete a pending copy once its readback is available: project the
    /// source's texels into the clip over the plane rect `region`, which is
    /// also the clip's plane position (paste in place lands it there). With
    /// `rich` the clip is promoted to a `LayerClipboard`; without, it is an
    /// image and no layer payload is left for the frontend to drain.
    pub(crate) fn complete_copy(
        &mut self,
        region: crate::coord::CanvasRect,
        extent: LayerReadbackExtent,
        selection: Option<Vec<u8>>,
        rich: Option<RichCopyMetadata>,
        pixels: Vec<u8>,
    ) {
        let rgba = extent.clip_rgba(&pixels, region, selection.as_deref());
        let clip =
            ImageClip::from_rgba(region.width, region.height, rgba, region.x0(), region.y0());
        let (export_rgba, ew, eh, eox, eoy) = clip.to_rgba();
        self.pending_copy_result = Some(ClipboardExport {
            rgba: export_rgba.to_vec(),
            width: ew,
            height: eh,
            offset_x: eox,
            offset_y: eoy,
        });

        // Promote to a `LayerClipboard` if `copy_layer_rich` captured the
        // source layer's metadata. The pixels we just received become the
        // base64 payload; everything else (blend mode, opacity, …) was
        // snapshotted at copy time.
        self.pending_layer_clip = None;
        if let Some(meta) = rich {
            use base64::{engine::general_purpose::STANDARD, Engine as _};
            let layer_clip = LayerClipboard {
                schema_version: LAYER_CLIPBOARD_SCHEMA_VERSION,
                name: meta.name,
                visible: meta.visible,
                locked: meta.locked,
                opacity: meta.opacity,
                blend_mode: meta.blend_mode,
                bounds: ClipboardRect {
                    x: eox,
                    y: eoy,
                    width: ew,
                    height: eh,
                },
                pixels_b64: STANDARD.encode(export_rgba),
                mask: meta.mask.map(|m| MaskClipboard {
                    name: m.name,
                    visible: m.visible,
                    bounds: ClipboardRect {
                        x: m.bounds.x0(),
                        y: m.bounds.y0(),
                        width: m.bounds.width,
                        height: m.bounds.height,
                    },
                    pixels_b64: String::new(),
                }),
            };
            self.pending_layer_clip = Some(layer_clip.to_json());
            self.clipboard = Some(Clipboard::Layer(layer_clip));
        } else {
            self.clipboard = Some(Clipboard::ImageData(clip));
        }
    }

    /// Cut = copy + clear. The clear happens on GPU during start_copy_readback.
    /// Returns `None` immediately; result available via `poll_copy_result()`.
    #[handler]
    pub fn cut(&mut self, id: LayerId) -> Option<ClipboardExport> {
        // Accept a filter id (mask edit target) as well as a layer; see
        // `copy`. The actual texture gate lives in `start_copy_readback`.
        if self.doc.layer(id).is_none() && !self.doc.is_filter(id) {
            return None;
        }
        if !self.doc.is_node_editable(id) {
            return None;
        }
        self.start_copy_readback(CopyRequest {
            source: CopySource::Node { id, cut: true },
            rich: None,
        });
        None
    }

    /// Paste raw RGBA bytes as a new layer. Used for both internal and external
    /// clipboard content. Returns the new layer ID.
    pub fn paste_image(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
        offset_x: i32,
        offset_y: i32,
        active_layer_id: Option<LayerId>,
    ) -> LayerId {
        // Size the new layer to fit the paste exactly, so out-of-canvas
        // pixels are preserved.
        let layer_bounds = crate::coord::CanvasRect::from_xywh(offset_x, offset_y, width, height);

        // Create a new layer and insert above the active layer.
        let id = self.doc.add_raster_layer(None);
        if let Some(Layer::Raster(r)) = self.doc.layer_mut(id) {
            r.common.name = "Pasted Layer".to_string();
            r.pixels.bounds = layer_bounds;
        }

        self.compositor
            .ensure_raster_layer(&self.gpu.device, &self.gpu.queue, id, layer_bounds);

        // Single helper writes the bytes AND marks the node's pixels
        // dirty so the next render queues a thumbnail readback;
        // forgetting the dirty mark was the bug that left
        // `open_document`-loaded layers without thumbnails until the
        // artist's first edit.
        self.compositor
            .upload_node_pixels(&self.gpu.queue, id, rgba);

        // Position relative to the active node. `resolve_anchor_target` maps a
        // filter anchor (the active id while editing a mask) to its host, so
        // the pasted layer lands as the host's sibling rather than nested under
        // it: the same anchor resolution the document's `add_*` helpers use.
        // A paste is an add, not a move: `place_layer` takes the boundary
        // policy, so an anchor above the viewport divider cannot pull a raster
        // into the run.
        let target = self.doc.resolve_anchor_target(active_layer_id);
        self.doc.place_layer(id, target);

        self.record_entity_add(id);

        id
    }

    /// Paste the internal clipboard INTO the active target (layer or mask) at
    /// the source's original position, committed immediately with no transform
    /// session. This is the committed counterpart of `paste_in_place_floating`
    /// (used when "activate transform after paste" is off); both float the clip
    /// onto the active node and share the single `commit_floating` path, which
    /// writes RGBA layers and R8 masks alike. Returns the target id, or `None`
    /// when there's no active target or nothing to paste.
    pub fn paste_in_place(&mut self, active_layer_id: Option<LayerId>) -> Option<LayerId> {
        let id = active_layer_id?;
        if !self.paste_in_place_floating(id) {
            return None;
        }
        self.commit_floating();
        Some(id)
    }

    // -----------------------------------------------------------------------
    // Rich (layer-with-metadata) copy/paste: cross-tab interop
    // -----------------------------------------------------------------------

    /// Like `copy`, but also captures CPU-side layer metadata (blend mode,
    /// opacity, name, mask presence) so the receiving tab can restore it on
    /// paste. Pixel bytes still flow through the existing async readback;
    /// the metadata is stitched in when `complete_copy` runs.
    ///
    /// Returns `None` immediately. The result is available via
    /// `poll_copy_rich_result()` once the readback lands (next frame), so the
    /// wire verb is fire-and-forget despite the non-`()` return.
    #[handler(post)]
    pub fn copy_layer_rich(&mut self, id: LayerId) -> Option<()> {
        // Snapshot metadata up-front. Layers can mutate while the readback
        // is in flight; pinning at copy time matches artist intent and keeps
        // the snapshot independent of whatever happens before completion.
        //
        // Rich metadata (blend mode, opacity, …) only exists for raster
        // layers. The active paint target when editing a mask is the mask
        // *filter* id, which has no layer metadata, so fall through to a plain
        // pixel copy (no metadata → `complete_copy` builds an image clip).
        // Voids regenerate from params, so there's nothing to read back;
        // cross-tab clipboard for voids would need its own JSON path.
        //
        // A region copy (selection active) captures flat composited pixels and
        // must NOT carry the mask: a mask belongs only to a whole-layer copy
        // (which is a layer duplication in spirit). Gate the mask capture on
        // provenance.
        let is_region_copy = self.has_selection();
        let meta = match self.doc.layer(id) {
            Some(Layer::Raster(layer)) => {
                let mask = if is_region_copy {
                    None
                } else {
                    layer.filters.iter().find_map(|mid| {
                        let m = self.doc.find_filter(*mid)?;
                        if !m.is_mask() {
                            return None;
                        }
                        let bounds = m.pixels().map(|p| p.bounds).unwrap_or(layer.pixels.bounds);
                        Some(RichCopyMask {
                            name: m.common.name.clone(),
                            visible: m.common.visible,
                            bounds,
                        })
                    })
                };
                Some(RichCopyMetadata {
                    name: layer.common.name.clone(),
                    visible: layer.common.visible,
                    locked: layer.common.locked,
                    opacity: layer.blend.opacity,
                    blend_mode: layer.blend.blend_mode.type_id.to_string(),
                    mask,
                })
            }
            // Mask filter: copy pixels only, no rich metadata.
            _ if self.doc.is_filter(id) => None,
            // Groups / voids / unknown ids have no pixel-readback path here.
            _ => return None,
        };
        // Reuse the standard copy path for the pixel readback. The metadata
        // travels with the request; `complete_copy` builds the
        // `LayerClipboard` JSON from it and stashes it on
        // `pending_layer_clip`.
        self.start_copy_readback(CopyRequest {
            source: CopySource::Node { id, cut: false },
            rich: meta,
        });
        None
    }

    /// Drain the most recent rich-copy result. Returns the JSON-serialised
    /// `LayerClipboard` when the async readback has completed, otherwise
    /// `None`. Mirrors `poll_copy_result`.
    #[handler]
    pub fn poll_copy_rich_result(&mut self) -> Option<String> {
        self.pending_layer_clip.take()
    }

    /// Paste a `LayerClipboard` JSON envelope as a new layer. Restores the
    /// source's name, blend mode, opacity, visibility, and pixel data. If
    /// the source had a mask, an empty (fully opaque) mask is attached at
    /// the recorded bounds (v1 doesn't carry mask pixels yet, see
    /// [`crate::clipboard::LayerClipboard`]).
    ///
    /// Returns the new layer's id, or `None` if the JSON failed to parse
    /// or the blend-mode/pixel data was malformed.
    pub fn paste_layer_rich(
        &mut self,
        json: &str,
        active_layer_id: Option<LayerId>,
    ) -> Option<LayerId> {
        let clip = LayerClipboard::from_json(json).ok()?;
        let pixels = clip.decode_pixels().ok()?;
        let expected_len = (clip.bounds.width * clip.bounds.height * 4) as usize;
        if pixels.len() != expected_len {
            return None;
        }

        let id = self.paste_image(
            clip.bounds.width,
            clip.bounds.height,
            &pixels,
            clip.bounds.x,
            clip.bounds.y,
            active_layer_id,
        );

        // Restore metadata onto the freshly-created raster layer.
        if let Some(Layer::Raster(r)) = self.doc.layer_mut(id) {
            r.common.name = clip.name.clone();
            r.common.visible = clip.visible;
            r.common.locked = clip.locked;
            r.blend.opacity = clip.opacity;
            if let Some(reg) = blend_mode::registry().get(&clip.blend_mode) {
                r.blend.blend_mode = reg;
            }
        }

        // Restore mask presence (without pixels, v1). Use the unseeded attach:
        // the pasted layer's `EntityAddAction` already covers the mask in its
        // subtree, and seeding from the receiving document's active selection
        // would wrongly turn that selection into the mask.
        if clip.mask.is_some() {
            self.add_mask_unseeded(id);
            self.compositor.mark_dirty();
        }

        Some(id)
    }
}

/// What a copy reads. Everything else about a copy (region, selection, clip,
/// clipboard) is the same for every source.
#[derive(Clone, Copy)]
pub(crate) enum CopySource {
    /// One pixel-bearing node (raster or void layer, or a mask filter).
    /// `cut` erases what was read, through the selection.
    Node { id: LayerId, cut: bool },
    /// The root composite: the canvas as every visible layer renders it.
    Merged,
}

impl CopySource {
    /// Make the source current before it is read.
    fn prepare(self, engine: &mut DarklyEngine) {
        match self {
            Self::Node { .. } => {}
            Self::Merged => {
                engine.refresh_composite();
            }
        }
    }

    /// The texture the copy reads, or `None` when the node has none.
    fn target(
        self,
        compositor: &Compositor,
        canvas: crate::coord::CanvasRect,
    ) -> Option<GpuPaintTarget<'_>> {
        match self {
            Self::Node { id, .. } => compositor
                .node_texture(id)
                .map(|t| GpuPaintTarget::from_node(t, canvas)),
            Self::Merged => Some(compositor.composite_target(canvas)),
        }
    }

    /// Whether the clip spans the whole copied region rather than only what
    /// the texture holds. A node whose transform extraction spans its whole
    /// document extent (a mask, whose white past its texture is content)
    /// carries the region. The composite covers the whole window, so the clip
    /// is the region either way.
    fn carries_uncovered(self, doc: &Document) -> bool {
        match self {
            Self::Node { id, .. } => doc
                .pixel_transform_semantics(id)
                .is_some_and(|s| s.bounds_policy == PixelTransformBoundsPolicy::DocumentExtent),
            Self::Merged => false,
        }
    }

    /// The node a cut erases after reading it.
    fn erases(self) -> Option<LayerId> {
        match self {
            Self::Node { id, cut: true } => Some(id),
            _ => None,
        }
    }
}
