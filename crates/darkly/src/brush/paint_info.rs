//! Pen input data and stroke vector storage.
//!
//! `PaintInformation` captures everything the tablet reports for a single
//! sample.  `StrokeRecord` accumulates these as raw vectors for the
//! duration of a stroke, enabling re-rendering with different parameters.

use serde::{Deserialize, Serialize};

/// Per-axis [`PaintInformation::motion`] magnitude, in canvas pixels, below
/// which a dab has not moved from the previous one: there is no "one dab
/// ago" to read, so a reader of the stroke at `-motion` (the live canvas
/// sampler) contributes nothing for it.
pub const STATIONARY_MOTION_PX: f32 = 0.5;

/// All sensor data for a single pen sample.
///
/// Modelled after Krita's `KisPaintInformation`: every field the tablet
/// can provide, plus derived values computed by the stroke engine.
///
/// All values are normalised to 0-1 unless noted otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaintInformation {
    // ── Raw tablet data (0-1 normalised) ────────────────────────────
    /// Canvas-space position in pixels.
    pub pos: [f32; 2],
    /// Pen pressure (0 = no contact, 1 = max).
    pub pressure: f32,
    /// X-axis tilt, normalised from hardware range to 0-1.
    pub x_tilt: f32,
    /// Y-axis tilt, normalised from hardware range to 0-1.
    pub y_tilt: f32,
    /// Barrel rotation (0-1 maps to 0-360°).
    pub rotation: f32,
    /// Tangential pressure (airbrush wheel), 0-1.
    pub tangential_pressure: f32,
    /// Timestamp in seconds since stroke start.
    pub time: f32,

    // ── Derived values (computed by stroke engine) ──────────────────
    /// Pen speed in pixels/second, normalised to 0-1 via a reference max.
    pub speed: f32,
    /// Cumulative distance travelled in pixels (not normalised; used for
    /// spacing calculations, normalised on demand by sensor nodes).
    pub distance: f32,
    /// Drawing angle in radians (0 = right). `derive_sensors` computes the
    /// directed angle of pen travel; for dabs emitted through
    /// `StrokeEngine::place_dab` that value is then replaced by the stamp
    /// orientation: the stroke's undirected axis, approached no faster than
    /// the brush's turn rate. Paths with no stroke engine behind them (the
    /// hover preview) keep the raw directed value.
    pub drawing_angle: f32,
    /// Per-dab motion vector in canvas pixels: the position delta from the
    /// previous *emitted dab* into this one. Populated by the stroke engine
    /// at dab-emission time (`StrokeEngine::place_dab`); interpolators and
    /// `derive_sensors` leave it zero because at their layer there is no
    /// previous-dab to delta against. Smudge depends on per-dab magnitude
    /// (the smear sample offset = previous dab position); liquify uses
    /// `drawing_angle` only and is indifferent to magnitude.
    pub motion: [f32; 2],
    /// Combined tilt magnitude (0-1), derived from x_tilt and y_tilt.
    pub tilt_magnitude: f32,
    /// Tilt direction in radians.
    pub tilt_direction: f32,
    /// Index of this sample within the current stroke (0-based).
    pub index: u32,

    /// Fade sensor (0-1): normalized distance along the stroke, 0 at start,
    /// 1 at the configured fade length.  Clamps to 1 beyond the fade distance.
    pub fade: f32,
}

/// Speed normalization cutoff: `speed_px_per_sec / MAX_SPEED_PX_PER_SEC`
/// clamped to [0, 1] gives the `speed` sensor value.
pub const MAX_SPEED_PX_PER_SEC: f32 = 4000.0;

/// Number of [`PaintInformation::raw_sensors`].
pub const RAW_SENSORS: usize = 5;

impl PaintInformation {
    /// The sensors the tablet measures per sample, as opposed to position,
    /// time and the values derived from the path: pressure, x and y tilt,
    /// rotation and tangential pressure, in that order. What the stroke
    /// stabilizer smooths.
    pub fn raw_sensors(&self) -> [f32; RAW_SENSORS] {
        [
            self.pressure,
            self.x_tilt,
            self.y_tilt,
            self.rotation,
            self.tangential_pressure,
        ]
    }

    /// Replace the [`Self::raw_sensors`], in the same order.
    pub fn set_raw_sensors(&mut self, sensors: [f32; RAW_SENSORS]) {
        [
            self.pressure,
            self.x_tilt,
            self.y_tilt,
            self.rotation,
            self.tangential_pressure,
        ] = sensors;
    }

    /// Synthetic pen input for dry-run previews.
    /// Full pressure so pressure-driven sensors show the brush at its
    /// fully-engaged tip: the silhouette the artist expects when previewing
    /// "what this brush looks like."
    pub fn cursor_preview_dummy() -> Self {
        Self {
            pressure: 1.0,
            ..Default::default()
        }
    }

    /// Fill derived sensor fields from this sample's raw data and an
    /// optional previous sample. Used by both the stroke engine and the
    /// hover preview so a compiled graph sees the same sensor values
    /// regardless of which path is driving it.
    ///
    /// Tilt-derived sensors (`tilt_magnitude`, `tilt_direction`) always
    /// fill; they depend only on this sample.
    ///
    /// Segment-derived sensors (`drawing_angle`, `distance`, `speed`) fill
    /// only when `prev` is present. `segment_length` is the chord length
    /// between prev and this sample.
    /// `motion` is NOT filled here; it's a per-dab quantity owned by
    /// `StrokeEngine::place_dab`.
    pub fn derive_sensors(&mut self, prev: Option<&Self>, segment_length: f32) {
        self.tilt_magnitude = (self.x_tilt * self.x_tilt + self.y_tilt * self.y_tilt)
            .sqrt()
            .min(1.0);
        self.tilt_direction = self.y_tilt.atan2(self.x_tilt);

        let Some(prev) = prev else {
            return;
        };

        let dx = self.pos[0] - prev.pos[0];
        let dy = self.pos[1] - prev.pos[1];
        // Coalesced pointer events at the same coords would make
        // `atan2(0, 0) = 0` snap drawing_angle to 0 on stationary
        // frames, flickering the cursor preview between the real
        // direction and 0. Mirrors `stroke_engine.rs`'s 0.001 px
        // arc-length floor: preserve prev's direction across a
        // stationary segment.
        if segment_length > 1.0e-3 {
            self.drawing_angle = dy.atan2(dx);
        } else {
            self.drawing_angle = prev.drawing_angle;
        }
        self.distance = prev.distance + segment_length;

        let dt = self.time - prev.time;
        if dt > 0.0 {
            let speed_px_per_sec = segment_length / dt;
            self.speed = (speed_px_per_sec / MAX_SPEED_PX_PER_SEC).min(1.0);
        } else {
            self.speed = prev.speed;
        }
    }
}

/// A complete vector record of a stroke, retained for re-rendering.
///
/// Stores raw pre-smoothing events so the stroke can be replayed with
/// different smoothing, dynamics, or brush parameters.  Discarded on
/// the next artist action (Darkly is raster; layer pixels are truth).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StrokeRecord {
    /// Raw pen events in chronological order (pre-smoothing).
    pub events: Vec<PaintInformation>,
    /// Foreground color at stroke start (linear RGBA).
    pub color: [f32; 4],
    /// Identifier of the brush graph used for this stroke.
    pub brush_graph_id: String,
}

impl StrokeRecord {
    pub fn new(color: [f32; 4], brush_graph_id: String) -> Self {
        Self {
            events: Vec::with_capacity(256),
            color,
            brush_graph_id,
        }
    }

    /// Append a raw pen event. Its time is held to at least the previous
    /// event's, so the record's times never decrease whatever order the
    /// source stamped them in: pressure settle and the stroke engine search
    /// the record by time.
    pub fn push(&mut self, mut info: PaintInformation) {
        if let Some(last) = self.events.last() {
            info.time = info.time.max(last.time);
        }
        self.events.push(info);
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A timestamp that runs backwards is held at the previous event's, so
    /// the record's times never decrease.
    #[test]
    fn record_times_never_decrease() {
        let mut record = StrokeRecord::new([0.0; 4], String::new());
        for time in [0.0, 0.01, 0.005, 0.02, 0.015, 0.03] {
            record.push(PaintInformation {
                time,
                ..Default::default()
            });
        }
        let times: Vec<f32> = record.events.iter().map(|e| e.time).collect();
        assert_eq!(times, [0.0, 0.01, 0.01, 0.02, 0.02, 0.03]);
    }
}
