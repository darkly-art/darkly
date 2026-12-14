//! Copy Merged: copying the canvas as every visible layer composites it.
//!
//! The source is the root composite, so hidden layers, groups, masks, blend
//! modes and an open floating session come out exactly as the canvas shows
//! them, clipped to the canvas window and to the selection. The clip keeps
//! its plane position, so paste in place lands it where it was copied from.
//!
//! Run with: `cargo test -p darkly --features testing --test copy_merged -- --test-threads=1`

use darkly::coord::CanvasRect;
use darkly::document::SelectionMode;
use darkly::engine::types::ClipboardExport;
use darkly::engine::DarklyEngine;
use darkly::gpu::context::GpuContext;
use darkly::gpu::test_utils::test_device;
use darkly::layer::LayerId;

const W: u32 = 64;
const H: u32 = 48;

fn engine() -> DarklyEngine {
    let (device, queue) = test_device();
    DarklyEngine::new(GpuContext::new_headless(device, queue), W, H)
}

fn solid(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    rgba.repeat((w * h) as usize)
}

/// An opaque layer whose every texel names its own plane position, so a clip
/// read from any frame can be checked against where it came from.
fn paste_positional(e: &mut DarklyEngine, x: i32, y: i32, w: u32, h: u32) -> LayerId {
    let rgba: Vec<u8> = (0..h as i32)
        .flat_map(|j| (0..w as i32).flat_map(move |i| [(x + i) as u8, (y + j) as u8, 0, 255]))
        .collect();
    e.paste_image(w, h, &rgba, x, y, None)
}

/// Drive in-flight readbacks (and any copy they resume) to completion.
fn settle(e: &mut DarklyEngine) {
    for _ in 0..8 {
        e.test_flush_readbacks();
        e.render(0.0);
    }
}

fn copy_merged(e: &mut DarklyEngine) -> ClipboardExport {
    e.copy_merged();
    settle(e);
    e.poll_copy_result().expect("copy merged produced a clip")
}

/// The composite's pixels over the window-local rect `(x, y, w, h)` of a
/// window `cw` pixels wide.
fn composite_over(e: &mut DarklyEngine, cw: u32, (x, y, w, h): (u32, u32, u32, u32)) -> Vec<u8> {
    let canvas = e.test_readback_canvas();
    (y..y + h)
        .flat_map(|j| {
            let row = ((j * cw + x) * 4) as usize;
            canvas[row..row + (w * 4) as usize].to_vec()
        })
        .collect()
}

/// A scene that exercises what only the composite knows: a group with a blend
/// mode and opacity holding a masked layer over a base, and a hidden layer.
fn layered_scene(e: &mut DarklyEngine) -> LayerId {
    e.paste_image(W, H, &solid(W, H, [200, 180, 40, 255]), 0, 0, None);
    let inner = e.paste_image(32, 24, &solid(32, 24, [40, 90, 220, 255]), 8, 8, None);
    e.add_mask(inner).expect("add mask");
    let group = e.group_layers(vec![inner]).expect("group");
    e.set_blend_mode(group, "multiply");
    e.set_opacity(group, 0.5);
    let hidden = e.paste_image(W, H, &solid(W, H, [0, 255, 0, 255]), 0, 0, None);
    e.set_layer_visible(hidden, false);
    settle(e);
    inner
}

#[test]
fn copy_merged_is_the_composite_over_the_window() {
    let mut e = engine();
    layered_scene(&mut e);
    let clip = copy_merged(&mut e);
    assert_eq!((clip.width, clip.height), (W, H));
    assert_eq!((clip.offset_x, clip.offset_y), (0, 0));
    assert_eq!(clip.rgba, e.test_readback_canvas());
    assert!(
        clip.rgba.chunks(4).all(|p| p != [0, 255, 0, 255]),
        "a hidden layer contributes nothing"
    );
}

#[test]
fn copy_merged_after_crop_is_selection_clipped_at_plane_offset() {
    let mut e = engine();
    // Larger than the canvas and starting off it.
    paste_positional(&mut e, -16, -16, 96, 80);
    let window = CanvasRect::from_xywh(16, 12, 40, 40);
    e.resize_canvas(window);
    settle(&mut e);

    e.select_rect(20.0, 20.0, 10.0, 8.0, SelectionMode::Replace, false, 0.0);
    // Inverting twice keeps the rect but drops the CPU cache until the
    // selection readback lands.
    e.invert_selection();
    e.invert_selection();
    assert!(
        e.test_selection_cpu_cache().is_none(),
        "the copy must wait for the selection's CPU cache"
    );
    let clip = copy_merged(&mut e);
    assert_eq!((clip.offset_x, clip.offset_y), (20, 20));
    assert_eq!((clip.width, clip.height), (10, 8));
    assert_eq!(clip.rgba[..4], [20, 20, 0, 255]);
    assert_eq!(clip.rgba, composite_over(&mut e, 40, (4, 8, 10, 8)));

    e.clear_selection();
    settle(&mut e);
    let clip = copy_merged(&mut e);
    assert_eq!(
        (clip.offset_x, clip.offset_y, clip.width, clip.height),
        (16, 12, 40, 40),
        "content off the canvas is clipped to the window"
    );
    assert_eq!(clip.rgba[..4], [16, 12, 0, 255]);
}

#[test]
fn copy_merged_soft_selection_scales_alpha_only() {
    let mut e = engine();
    e.paste_image(W, H, &solid(W, H, [90, 140, 30, 255]), 0, 0, None);
    e.select_rect(16.0, 12.0, 24.0, 20.0, SelectionMode::Replace, true, 3.0);
    settle(&mut e);
    let clip = copy_merged(&mut e);
    let selection = e
        .test_selection_cpu_cache()
        .expect("selection cached")
        .to_vec();
    let mut partial = 0;
    for (k, px) in clip.rgba.chunks(4).enumerate() {
        let x = clip.offset_x as u32 + k as u32 % clip.width;
        let y = clip.offset_y as u32 + k as u32 / clip.width;
        let s = selection[(y * W + x) as usize];
        assert!(
            px[3].abs_diff(s) <= 1,
            "alpha follows the selection at ({x}, {y})"
        );
        if px[3] > 0 {
            assert_eq!(px[..3], [90, 140, 30], "colour is untouched at ({x}, {y})");
        }
        partial += usize::from(s > 0 && s < 255);
    }
    assert!(partial > 0, "the feather must produce partial coverage");
}

#[test]
fn copy_merged_is_a_plain_image_copy() {
    let mut e = engine();
    layered_scene(&mut e);
    copy_merged(&mut e);
    assert_eq!(e.poll_copy_rich_result(), None, "no layer payload");
}

#[test]
fn copy_merged_paste_in_place_lands_where_it_was_visible() {
    let mut e = engine();
    let layer = paste_positional(&mut e, -16, -16, 96, 80);
    e.resize_canvas(CanvasRect::from_xywh(16, 12, 40, 40));
    e.select_rect(24.0, 18.0, 12.0, 10.0, SelectionMode::Replace, false, 0.0);
    settle(&mut e);
    let clip = copy_merged(&mut e);

    e.set_layer_visible(layer, false);
    let target = e.add_raster_layer(None);
    e.paste_in_place(Some(target)).expect("pasted in place");
    settle(&mut e);
    assert_eq!(
        composite_over(&mut e, 40, (8, 6, 12, 10)),
        clip.rgba,
        "the merged pixels land where they were copied from"
    );
}

#[test]
fn copy_merged_changes_nothing() {
    let mut e = engine();
    layered_scene(&mut e);
    let undo = e.test_undo_len();
    let layers = e.layer_tree().layers.len();
    let before = e.test_readback_canvas();
    copy_merged(&mut e);
    assert_eq!(e.test_undo_len(), undo);
    assert_eq!(e.layer_tree().layers.len(), layers);
    assert_eq!(e.test_readback_canvas(), before);
}

/// Copy merged copies what the canvas shows, so an isolated node's view is
/// what lands on the clipboard (as export and save read it).
#[test]
fn copy_merged_copies_the_isolated_view() {
    let mut e = engine();
    let inner = layered_scene(&mut e);
    let whole = e.test_readback_canvas();
    e.set_isolated_node(Some(inner));
    settle(&mut e);
    let isolated = e.test_readback_canvas();
    assert_ne!(isolated, whole, "isolation changes the view");
    assert_eq!(copy_merged(&mut e).rgba, isolated);
}

#[test]
fn copy_then_copy_merged_in_one_frame_keep_their_own_payloads() {
    let mut e = engine();
    let inner = layered_scene(&mut e);
    e.copy_layer_rich(inner);
    e.copy_merged();
    settle(&mut e);
    let clip = e.poll_copy_result().expect("a clip landed");
    assert_eq!(clip.rgba, e.test_readback_canvas(), "the last copy wins");
    assert_eq!(
        e.poll_copy_rich_result(),
        None,
        "the rich copy's payload does not outlive the merged copy"
    );
}

#[test]
fn copy_merged_includes_an_open_floating_session() {
    let mut e = engine();
    let red = e.paste_image(16, 16, &solid(16, 16, [255, 0, 0, 255]), 20, 10, None);
    settle(&mut e);
    e.copy(red);
    settle(&mut e);
    e.poll_copy_result().expect("copied");
    e.set_layer_visible(red, false);
    let target = e.add_raster_layer(None);
    assert!(e.paste_in_place_floating(target), "floated");
    settle(&mut e);

    let clip = copy_merged(&mut e);
    assert_eq!(clip.rgba, e.test_readback_canvas());
    assert_eq!(
        composite_over(&mut e, W, (20, 10, 16, 16)),
        solid(16, 16, [255, 0, 0, 255]),
        "the floating content is in the copy"
    );
    let i = ((10 * W + 20) * 4) as usize;
    assert_eq!(clip.rgba[i..i + 4], [255, 0, 0, 255]);
}
