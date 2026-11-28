//! `plan_zone_stitching`: find the pieces of a net's copper pours that are cut
//! off from the rest of the net, and propose stitching vias (or a via and one
//! short track) for each, without changing the board.
//!
//! The answer is a plan in `apply_copper`'s argument shape. Nothing here
//! writes: the caller dry-runs and applies the plan with `apply_copper`, then
//! `refill_zones` and `run_drc` show whether the stitching took.
//!
//! # Connectivity
//!
//! Polygon count says little: a pour can be in dozens of pieces and still be
//! one conductor. Each filled piece is a node, and so is every pad, via and
//! track of the net. Two nodes join when their copper touches on a layer they
//! share: a piece and a pad it overlaps (a thermal spoke reaches into the pad),
//! a piece and a via or track inside it, two pieces of overlapping zones, a
//! track ending on a pad. A via or through-hole pad is one node across all its
//! layers, so it carries the join from one layer to another. The groups that
//! hold fill are counted; the main group is the one with the largest total
//! fill area, and every other group holding fill is an island.
//!
//! # Proposals
//!
//! For each island, a via site is searched on a grid over each of its pieces:
//! the via's whole disc inside the piece and inside main-group fill on another
//! layer, and clear of other nets' tracks, vias and pads, of every pad, of
//! existing and already proposed vias, of holes (hole clearance and hole to
//! hole) and of rule areas that keep vias out. The valid site nearest the
//! piece's centre wins. When no site fits, a via is searched within
//! [`TRACK_REACH_MM`] of each of the island's pads, inside main fill on another
//! layer, with one straight track from the pad centre to it that clears other
//! nets, holes and track keep-outs. Otherwise the island is reported
//! unresolved, with why.
//!
//! Other nets' zone fills are not obstacles: `refill_zones` pours them again
//! around new copper. Clearances come from the project's net classes (the
//! larger of the two nets' class clearances and the board minimum); custom
//! rules in a `.kicad_dru` are not evaluated, which DRC covers.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{self, BoardRead, BoardSource};
use crate::tools::{get_path, invalid_arg, BoardAccess, ToolContext, ToolDef};
use copperpour_ipc::builders::{any_is, layer_name, nm_to_mm};
use copperpour_ipc::client::KiCadIpcClient;
use copperpour_ipc::gen::kiapi;
use copperpour_sexp::{parse_sexp, read_consistent, SexpNode};
use prost::Message;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How far from an island's pad a via may sit when it needs a track.
pub(crate) const TRACK_REACH_MM: f64 = 3.0;

/// Copper closer than this is touching: well below KiCad's 1 nm grid
/// rounding of written coordinates.
const TOUCH_MM: f64 = 1e-6;

/// The step of the fallback search around a pad.
const PAD_SEARCH_STEP_MM: f64 = 0.1;

/// Bounds of the site search step over a piece: fine enough for small
/// islands, coarse enough that a large one stays a few tens of thousands of
/// candidates.
const MIN_STEP_MM: f64 = 0.1;
const MAX_STEP_MM: f64 = 0.5;
const TARGET_CANDIDATES: f64 = 40_000.0;

/// Arcs (tracks, outlines) are flattened into this many chords.
const ARC_CHORDS: usize = 8;

/// Polygon sides for a circle or a rounded corner quarter.
const CIRCLE_SIDES: usize = 16;

pub(crate) fn tool() -> ToolDef {
    tool!(
        "plan_zone_stitching",
        "Find the pieces of a net's copper pours that are electrically cut off from the \
         rest of the net, and propose how to stitch each one, without changing the board. \
         Reads every zone fill of the net on every copper layer (zones must be filled) and \
         joins pieces through the net's pads, vias and tracks across layers, so it counts \
         connected groups, not polygons: many pour pieces can still be one conductor. The main \
         group is the one with the largest total fill area; every other group with fill is an \
         island, reported with its layers, area, bounding box, pieces, the pads and vias it \
         holds and why it is cut off. For each island it proposes a via inside the island and \
         inside main fill on another layer, clear of other nets, pads, holes, existing vias and \
         via keep-outs by the project's clearances; when the island is too small, a via within \
         3 mm of one of its pads plus one straight track to it; otherwise it reports the island \
         unresolved with the reason. Via size defaults to the net's net class (the project's \
         Default, or KiCad's defaults without a .kicad_pro). Other nets' zone fills are not \
         obstacles (a refill pours them around new copper) and .kicad_dru custom rules are not \
         evaluated. The result is a proposal: 'plan' has apply_copper's exact 'tracks' and \
         'vias' shape, so dry-run and apply it with apply_copper, then refill_zones and run_drc \
         verify that the islands joined.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file; the sibling .kicad_pro supplies the design rules" },
                "net": { "type": "string", "default": "GND", "description": "Net whose pours to check" },
                "via_diameter_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Via pad diameter for proposed vias; default: the net's net class via diameter" },
                "via_drill_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Via drill diameter for proposed vias, smaller than the diameter; default: the net's net class via drill" },
                "board_source": board_source::board_source_schema()
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_plan_zone_stitching(args, ctx).await }
    )
    .with_board_access(BoardAccess::MixedSource)
}

// ─── Geometry ────────────────────────────────────────────────────────────────

/// A point in board millimetres, y down as KiCad has it.
type P = (f64, f64);

fn dist(a: P, b: P) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn seg_point_dist(p: P, a: P, b: P) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    dist(p, (a.0 + t * dx, a.1 + t * dy))
}

fn cross(o: P, a: P, b: P) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

/// Whether two closed segments meet, touching included.
fn segs_cross(a: P, b: P, c: P, d: P) -> bool {
    let (d1, d2) = (cross(c, d, a), cross(c, d, b));
    let (d3, d4) = (cross(a, b, c), cross(a, b, d));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    seg_point_dist(a, c, d) <= TOUCH_MM
        || seg_point_dist(b, c, d) <= TOUCH_MM
        || seg_point_dist(c, a, b) <= TOUCH_MM
        || seg_point_dist(d, a, b) <= TOUCH_MM
}

fn seg_seg_dist(a: P, b: P, c: P, d: P) -> f64 {
    if segs_cross(a, b, c, d) {
        return 0.0;
    }
    seg_point_dist(a, c, d)
        .min(seg_point_dist(b, c, d))
        .min(seg_point_dist(c, a, b))
        .min(seg_point_dist(d, a, b))
}

fn ring_signed_area(ring: &[P]) -> f64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum::<f64>()
        / 2.0
}

fn ring_edges(ring: &[P]) -> impl Iterator<Item = (P, P)> + '_ {
    let n = ring.len();
    (0..n).map(move |i| (ring[i], ring[(i + 1) % n]))
}

/// Even-odd point in ring.
fn ring_contains(ring: &[P], p: P) -> bool {
    let mut inside = false;
    for (a, b) in ring_edges(ring) {
        if (a.1 > p.1) != (b.1 > p.1) {
            let x = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
            if x > p.0 {
                inside = !inside;
            }
        }
    }
    inside
}

/// Distance from `p` to a small closed ring's area: zero inside.
fn ring_point_dist(ring: &[P], p: P) -> f64 {
    if ring_contains(ring, p) {
        return 0.0;
    }
    ring_edges(ring)
        .map(|(a, b)| seg_point_dist(p, a, b))
        .fold(f64::INFINITY, f64::min)
}

/// Distance from segment `a`–`b` to a small closed ring's area.
fn ring_seg_dist(ring: &[P], a: P, b: P) -> f64 {
    if ring_contains(ring, a) || ring_contains(ring, b) {
        return 0.0;
    }
    ring_edges(ring)
        .map(|(c, d)| seg_seg_dist(a, b, c, d))
        .fold(f64::INFINITY, f64::min)
}

/// Rotate `(dx, dy)` by `deg` screen-counter-clockwise in KiCad's y-down
/// space, the convention of `copperpour_sexp::geometry::transform_pad`.
fn rotate(dx: f64, dy: f64, deg: f64) -> P {
    let (s, c) = deg.to_radians().sin_cos();
    (dx * c + dy * s, -dx * s + dy * c)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BBox {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl BBox {
    fn of(points: impl IntoIterator<Item = P>) -> Option<Self> {
        let mut b: Option<BBox> = None;
        for (x, y) in points {
            b = Some(match b {
                None => BBox {
                    min_x: x,
                    min_y: y,
                    max_x: x,
                    max_y: y,
                },
                Some(b) => BBox {
                    min_x: b.min_x.min(x),
                    min_y: b.min_y.min(y),
                    max_x: b.max_x.max(x),
                    max_y: b.max_y.max(y),
                },
            });
        }
        b
    }

    fn inflate(self, r: f64) -> Self {
        BBox {
            min_x: self.min_x - r,
            min_y: self.min_y - r,
            max_x: self.max_x + r,
            max_y: self.max_y + r,
        }
    }

    fn overlaps(&self, o: &BBox) -> bool {
        self.min_x <= o.max_x
            && o.min_x <= self.max_x
            && self.min_y <= o.max_y
            && o.min_y <= self.max_y
    }

    fn union(self, o: BBox) -> Self {
        BBox {
            min_x: self.min_x.min(o.min_x),
            min_y: self.min_y.min(o.min_y),
            max_x: self.max_x.max(o.max_x),
            max_y: self.max_y.max(o.max_y),
        }
    }

    fn center(&self) -> P {
        (
            (self.min_x + self.max_x) / 2.0,
            (self.min_y + self.max_y) / 2.0,
        )
    }

    fn json(&self) -> Value {
        json!({
            "min_x": round3(self.min_x),
            "min_y": round3(self.min_y),
            "max_x": round3(self.max_x),
            "max_y": round3(self.max_y),
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// A filled area as KiCad stores it: closed rings under the even-odd rule.
/// The saved file writes each piece as one fractured ring, its holes joined
/// to the outline by zero-width bridges (an edge and its exact reverse);
/// IPC sends an outline and separate holes. Both read the same here.
///
/// Edges are bucketed in a grid so that containment and distance queries
/// look only at edges near the query.
#[derive(Debug, Clone)]
struct Region {
    edges: Vec<(P, P)>,
    /// A fracture bridge: inside the area, so never the boundary.
    bridge: Vec<bool>,
    bbox: BBox,
    area: f64,
    cell: f64,
    nx: usize,
    ny: usize,
    cells: Vec<Vec<u32>>,
}

fn nm_key(p: P) -> (i64, i64) {
    ((p.0 * 1e6).round() as i64, (p.1 * 1e6).round() as i64)
}

impl Region {
    /// `rings[0]` is the outline; any further rings are holes.
    fn new(rings: Vec<Vec<P>>) -> Option<Self> {
        let rings: Vec<Vec<P>> = rings.into_iter().filter(|r| r.len() >= 3).collect();
        let outline = rings.first()?;
        let bbox = BBox::of(outline.iter().copied())?;
        let area = ring_signed_area(outline).abs()
            - rings[1..]
                .iter()
                .map(|r| ring_signed_area(r).abs())
                .sum::<f64>();
        let edges: Vec<(P, P)> = rings
            .iter()
            .flat_map(|r| ring_edges(r))
            .filter(|(a, b)| a != b)
            .collect();
        let keys: HashSet<((i64, i64), (i64, i64))> = edges
            .iter()
            .map(|(a, b)| (nm_key(*a), nm_key(*b)))
            .collect();
        let bridge = edges
            .iter()
            .map(|(a, b)| keys.contains(&(nm_key(*b), nm_key(*a))))
            .collect();
        let span = (bbox.max_x - bbox.min_x).max(bbox.max_y - bbox.min_y);
        let cell = (span / 128.0).max(0.05);
        let nx = (((bbox.max_x - bbox.min_x) / cell).floor() as usize + 1).max(1);
        let ny = (((bbox.max_y - bbox.min_y) / cell).floor() as usize + 1).max(1);
        let mut region = Region {
            edges,
            bridge,
            bbox,
            area,
            cell,
            nx,
            ny,
            cells: vec![Vec::new(); nx * ny],
        };
        for (i, (a, b)) in region.edges.iter().enumerate() {
            let eb = BBox::of([*a, *b]).expect("two points");
            let (i0, i1, j0, j1) = region.cell_range(&eb);
            for j in j0..=j1 {
                for k in i0..=i1 {
                    region.cells[j * nx + k].push(i as u32);
                }
            }
        }
        Some(region)
    }

    fn col(&self, x: f64) -> usize {
        (((x - self.bbox.min_x) / self.cell).floor().max(0.0) as usize).min(self.nx - 1)
    }

    fn row(&self, y: f64) -> usize {
        (((y - self.bbox.min_y) / self.cell).floor().max(0.0) as usize).min(self.ny - 1)
    }

    fn cell_range(&self, b: &BBox) -> (usize, usize, usize, usize) {
        (
            self.col(b.min_x),
            self.col(b.max_x),
            self.row(b.min_y),
            self.row(b.max_y),
        )
    }

    /// Edge ids registered in the cells `b` covers; may repeat.
    fn edges_near(&self, b: &BBox) -> impl Iterator<Item = usize> + '_ {
        let (i0, i1, j0, j1) = self.cell_range(b);
        (j0..=j1).flat_map(move |j| {
            (i0..=i1).flat_map(move |i| self.cells[j * self.nx + i].iter().map(|e| *e as usize))
        })
    }

    fn contains(&self, p: P) -> bool {
        if p.0 < self.bbox.min_x
            || p.0 > self.bbox.max_x
            || p.1 < self.bbox.min_y
            || p.1 > self.bbox.max_y
        {
            return false;
        }
        let j = self.row(p.1);
        let mut inside = false;
        for i in self.col(p.0)..self.nx {
            for &e in &self.cells[j * self.nx + i] {
                let (a, b) = self.edges[e as usize];
                if (a.1 > p.1) != (b.1 > p.1) {
                    let x = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
                    // Count each crossing once: in the cell that holds it.
                    if x > p.0 && self.col(x) == i {
                        inside = !inside;
                    }
                }
            }
        }
        inside
    }

    /// Whether any boundary edge comes closer to `p` than `r`.
    fn boundary_within(&self, p: P, r: f64) -> bool {
        let q = BBox::of([p]).expect("one point").inflate(r);
        if !q.overlaps(&self.bbox) {
            return false;
        }
        self.edges_near(&q).any(|e| {
            !self.bridge[e] && {
                let (a, b) = self.edges[e];
                seg_point_dist(p, a, b) < r
            }
        })
    }

    fn seg_boundary_within(&self, a: P, b: P, r: f64) -> bool {
        let q = BBox::of([a, b]).expect("two points").inflate(r);
        if !q.overlaps(&self.bbox) {
            return false;
        }
        self.edges_near(&q).any(|e| {
            !self.bridge[e] && {
                let (c, d) = self.edges[e];
                seg_seg_dist(a, b, c, d) < r
            }
        })
    }

    /// The disc of radius `r` at `p` lies wholly inside.
    fn holds_disc(&self, p: P, r: f64) -> bool {
        self.contains(p) && !self.boundary_within(p, r)
    }

    /// The disc of radius `r` at `p` meets the area.
    fn touches_disc(&self, p: P, r: f64) -> bool {
        self.contains(p) || self.boundary_within(p, r + TOUCH_MM)
    }

    /// A stroke of half-width `r` along `a`–`b` meets the area.
    fn touches_stroke(&self, a: P, b: P, r: f64) -> bool {
        self.contains(a) || self.contains(b) || self.seg_boundary_within(a, b, r + TOUCH_MM)
    }

    /// A small closed ring meets the area.
    fn touches_ring(&self, ring: &[P], ring_bbox: &BBox) -> bool {
        if !ring_bbox.overlaps(&self.bbox) {
            return false;
        }
        if ring.iter().any(|p| self.contains(*p)) {
            return true;
        }
        let near: Vec<usize> = self.edges_near(&ring_bbox.inflate(TOUCH_MM)).collect();
        near.iter().any(|&e| {
            let (c, d) = self.edges[e];
            ring_contains(ring, c) || ring_edges(ring).any(|(a, b)| segs_cross(a, b, c, d))
        })
    }

    fn touches_region(&self, other: &Region) -> bool {
        if !self.bbox.overlaps(&other.bbox) {
            return false;
        }
        if self.edges.first().is_some_and(|(a, _)| other.contains(*a))
            || other.edges.first().is_some_and(|(a, _)| self.contains(*a))
        {
            return true;
        }
        self.edges.iter().any(|(a, b)| {
            let q = BBox::of([*a, *b]).expect("two points").inflate(TOUCH_MM);
            q.overlaps(&other.bbox)
                && other.edges_near(&q).any(|e| {
                    let (c, d) = other.edges[e];
                    segs_cross(*a, *b, c, d)
                })
        })
    }
}

/// A closed polygon approximating a rounded rectangle centred on the origin,
/// unrotated, drawn outside the true shape so that a clearance measured to it
/// is never short. `radius` is clamped to half the smaller side; a radius of
/// half both sides is a circle, of half the smaller one an oval.
fn rounded_rect(w: f64, h: f64, radius: f64) -> Vec<P> {
    let radius = radius.clamp(0.0, w.min(h) / 2.0);
    let (hx, hy) = (w / 2.0 - radius, h / 2.0 - radius);
    if radius <= 0.0 {
        return vec![
            (-w / 2.0, -h / 2.0),
            (w / 2.0, -h / 2.0),
            (w / 2.0, h / 2.0),
            (-w / 2.0, h / 2.0),
        ];
    }
    let steps = CIRCLE_SIDES / 4;
    // Circumscribe the arc: vertices at radius / cos(half step).
    let half_step = std::f64::consts::FRAC_PI_2 / steps as f64 / 2.0;
    let outer = radius / half_step.cos();
    let mut out = Vec::new();
    for (cx, cy, start) in [
        (hx, hy, 0.0),
        (-hx, hy, 90.0),
        (-hx, -hy, 180.0),
        (hx, -hy, 270.0),
    ] {
        for k in 0..steps {
            let angle = f64::to_radians(start) + half_step * (2 * k + 1) as f64;
            out.push((cx + outer * angle.cos(), cy + outer * angle.sin()));
        }
    }
    out
}

/// A pad's copper outline in board coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PadShape {
    Circle,
    Rect,
    Oval,
    RoundRect(f64),
}

fn pad_outline(center: P, offset: P, size: P, angle_deg: f64, shape: PadShape) -> Vec<P> {
    let (w, h) = size;
    let local = match shape {
        PadShape::Circle => rounded_rect(w, w, w / 2.0),
        PadShape::Rect => rounded_rect(w, h, 0.0),
        PadShape::Oval => rounded_rect(w, h, w.min(h) / 2.0),
        PadShape::RoundRect(ratio) => rounded_rect(w, h, ratio * w.min(h)),
    };
    local
        .into_iter()
        .map(|(x, y)| {
            let (rx, ry) = rotate(x + offset.0, y + offset.1, angle_deg);
            (center.0 + rx, center.1 + ry)
        })
        .collect()
}

fn arc_chords(start: P, mid: P, end: P) -> Vec<P> {
    // Circle through the three points; a straight "arc" is its chord.
    let (ax, ay) = start;
    let (bx, by) = mid;
    let (cx, cy) = end;
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-12 {
        return vec![start, end];
    }
    let ux = ((ax * ax + ay * ay) * (by - cy)
        + (bx * bx + by * by) * (cy - ay)
        + (cx * cx + cy * cy) * (ay - by))
        / d;
    let uy = ((ax * ax + ay * ay) * (cx - bx)
        + (bx * bx + by * by) * (ax - cx)
        + (cx * cx + cy * cy) * (bx - ax))
        / d;
    let r = dist((ux, uy), start);
    let a0 = (ay - uy).atan2(ax - ux);
    let am = (by - uy).atan2(bx - ux);
    let a1 = (cy - uy).atan2(cx - ux);
    let tau = std::f64::consts::TAU;
    let ccw = |from: f64, to: f64| (to - from).rem_euclid(tau);
    // Sweep from start to end through mid, in whichever direction holds mid.
    let sweep = if ccw(a0, am) <= ccw(a0, a1) {
        ccw(a0, a1)
    } else {
        -ccw(a1, a0)
    };
    (0..=ARC_CHORDS)
        .map(|k| {
            let t = a0 + sweep * k as f64 / ARC_CHORDS as f64;
            (ux + r * t.cos(), uy + r * t.sin())
        })
        .collect()
}

// ─── The board model both sources fill ───────────────────────────────────────

#[derive(Debug, Clone)]
struct Fill {
    layer: String,
    zone: String,
    region: Region,
}

#[derive(Debug, Clone)]
struct Pad {
    reference: String,
    number: String,
    net: Option<String>,
    center: P,
    /// Copper layers the pad has copper on.
    layers: Vec<String>,
    outline: Vec<P>,
    bbox: BBox,
    /// Radius of its drill, plated or not.
    hole_r: Option<f64>,
}

impl Pad {
    fn label(&self) -> String {
        format!("{}.{}", self.reference, self.number)
    }

    fn on(&self, layer: &str) -> bool {
        self.layers.iter().any(|l| l == layer)
    }
}

#[derive(Debug, Clone)]
struct Track {
    a: P,
    b: P,
    half_width: f64,
    layer: String,
    net: Option<String>,
}

#[derive(Debug, Clone)]
struct Via {
    at: P,
    r: f64,
    drill_r: f64,
    layers: Vec<String>,
    net: Option<String>,
}

#[derive(Debug, Clone)]
struct Keepout {
    layers: Vec<String>,
    ring: Vec<P>,
    bbox: BBox,
    vias: bool,
    tracks: bool,
}

#[derive(Debug, Clone, Default)]
struct Model {
    /// Copper layers in stack order, F.Cu first.
    copper: Vec<String>,
    /// Filled pieces of the requested net's zones.
    fills: Vec<Fill>,
    pads: Vec<Pad>,
    tracks: Vec<Track>,
    vias: Vec<Via>,
    keepouts: Vec<Keepout>,
    /// Every net the board's items name.
    nets: BTreeSet<String>,
    /// Zones of the requested net, and the unfilled ones among them.
    net_zones: Vec<String>,
    unfilled_zones: Vec<String>,
    /// Items dropped as unreadable, by kind.
    skipped: BTreeMap<&'static str, usize>,
    /// Pads whose outline is an approximation, by reason.
    approximated: BTreeMap<&'static str, usize>,
}

impl Model {
    fn skip(&mut self, what: &'static str) {
        *self.skipped.entry(what).or_default() += 1;
    }

    fn approximate(&mut self, what: &'static str) {
        *self.approximated.entry(what).or_default() += 1;
    }
}

/// Stack order of a copper layer name: F.Cu, In1.Cu … In30.Cu, B.Cu.
fn copper_rank(name: &str) -> u32 {
    match name {
        "F.Cu" => 0,
        "B.Cu" => 1000,
        other => other
            .strip_prefix("In")
            .and_then(|rest| rest.strip_suffix(".Cu"))
            .and_then(|n| n.parse().ok())
            .unwrap_or(999),
    }
}

/// The board's copper layers from `start` to `end` inclusive.
fn span(copper: &[String], start: &str, end: &str) -> Vec<String> {
    let (lo, hi) = {
        let (a, b) = (copper_rank(start), copper_rank(end));
        (a.min(b), a.max(b))
    };
    copper
        .iter()
        .filter(|l| (lo..=hi).contains(&copper_rank(l)))
        .cloned()
        .collect()
}

/// Expand a layer list as KiCad writes it (`*.Cu`, `F&B.Cu`, names) to the
/// board's copper layers it covers.
fn expand_copper(copper: &[String], names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        match *name {
            "*.Cu" => out.extend(copper.iter().cloned()),
            "F&B.Cu" => out.extend(
                copper
                    .iter()
                    .filter(|l| *l == "F.Cu" || *l == "B.Cu")
                    .cloned(),
            ),
            other if copper.iter().any(|l| l == other) => out.push(other.to_string()),
            _ => {}
        }
    }
    out.sort_by_key(|l| copper_rank(l));
    out.dedup();
    out
}

// ─── Reading the saved board ─────────────────────────────────────────────────

fn net_table(tree: &SexpNode) -> HashMap<String, String> {
    tree.find_all("net")
        .into_iter()
        .filter_map(|n| {
            Some((
                copperpour_sexp::net::net_id(n)?.to_string(),
                copperpour_sexp::net::net_name(n)?.to_string(),
            ))
        })
        .collect()
}

fn item_net(item: &SexpNode, table: &HashMap<String, String>) -> Option<String> {
    let node = item.find("net")?;
    if let Some(name) = copperpour_sexp::net::net_name(node) {
        return (!name.is_empty()).then(|| name.to_string());
    }
    let id = copperpour_sexp::net::net_id(node)?;
    match table.get(id) {
        _ if id == "0" => None,
        Some(name) if !name.is_empty() => Some(name.clone()),
        Some(_) => None,
        None => Some(id.to_string()),
    }
}

fn xy(node: &SexpNode) -> Option<P> {
    let (x, y) = (node.get_f64(1)?, node.get_f64(2)?);
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

fn str_children(node: &SexpNode) -> Vec<&str> {
    node.children()
        .map(|c| c.iter().skip(1).filter_map(SexpNode::as_str).collect())
        .unwrap_or_default()
}

/// The points of a `(pts …)` list, arcs flattened.
fn pts_ring(pts: &SexpNode) -> Option<Vec<P>> {
    let mut ring = Vec::new();
    for child in pts.children()?.iter().skip(1) {
        match child.head() {
            Some("xy") => ring.push(xy(child)?),
            Some("arc") => {
                let chords = arc_chords(
                    xy(child.find("start")?)?,
                    xy(child.find("mid")?)?,
                    xy(child.find("end")?)?,
                );
                ring.extend(chords);
            }
            _ => return None,
        }
    }
    (ring.len() >= 3).then_some(ring)
}

fn saved_model(content: &str, net: &str) -> anyhow::Result<Model> {
    let tree = parse_sexp(content)
        .map_err(|error| anyhow::anyhow!("board S-expression is malformed: {error}"))?;
    anyhow::ensure!(
        tree.head() == Some("kicad_pcb"),
        "saved file is not a kicad_pcb document"
    );
    let table = net_table(&tree);
    let mut model = Model::default();
    let stack = copperpour_sexp::layers::layers(&tree);
    model.copper = copperpour_sexp::layers::copper(&stack)
        .into_iter()
        .map(|l| l.name.clone())
        .collect();
    model.copper.sort_by_key(|l| copper_rank(l));
    model.nets = copperpour_sexp::net::collect_net_keys(&tree)
        .into_iter()
        .collect();

    for fp in copperpour_sexp::board::footprints(&tree) {
        read_saved_footprint(&mut model, fp, &table);
    }

    let tracks = copperpour_sexp::board::tracks(&tree);
    for _ in 0..tracks.skipped {
        model.skip("track");
    }
    for t in tracks.items {
        model.tracks.push(Track {
            a: (t.x1, t.y1),
            b: (t.x2, t.y2),
            half_width: t.width / 2.0,
            layer: t.layer,
            net: t.net,
        });
    }
    for arc in tree.find_all("arc") {
        let parsed = (|| {
            let chords = arc_chords(
                xy(arc.find("start")?)?,
                xy(arc.find("mid")?)?,
                xy(arc.find("end")?)?,
            );
            let width = arc
                .find_f64("width")
                .filter(|w| w.is_finite() && *w > 0.0)?;
            Some((chords, width, arc.find_str("layer")?.to_string()))
        })();
        let Some((chords, width, layer)) = parsed else {
            model.skip("arc");
            continue;
        };
        let net = item_net(arc, &table);
        for pair in chords.windows(2) {
            model.tracks.push(Track {
                a: pair[0],
                b: pair[1],
                half_width: width / 2.0,
                layer: layer.clone(),
                net: net.clone(),
            });
        }
    }

    let vias = copperpour_sexp::board::vias(&tree);
    for _ in 0..vias.skipped {
        model.skip("via");
    }
    for v in vias.items {
        let first = v.layers.first().cloned().unwrap_or_default();
        let last = v.layers.last().cloned().unwrap_or_default();
        model.vias.push(Via {
            at: (v.x, v.y),
            r: v.size / 2.0,
            drill_r: v.drill / 2.0,
            layers: span(&model.copper, &first, &last),
            net: v.net,
        });
    }

    for zone in tree.find_all("zone") {
        read_saved_zone(&mut model, zone, &table, net);
    }
    Ok(model)
}

fn read_saved_footprint(model: &mut Model, fp: &SexpNode, table: &HashMap<String, String>) {
    let root = fp.find("at").and_then(|at| {
        let (x, y) = (at.get_f64(1)?, at.get_f64(2)?);
        Some((x, y, at.get_f64(3).unwrap_or(0.0)))
    });
    let reference = copperpour_sexp::board::footprint_reference(fp).unwrap_or_default();
    for pad in fp.find_all("pad") {
        let parsed = (|| {
            let (fx, fy, frot) = root?;
            let number = pad.get(1)?.as_str()?.to_string();
            let kind = pad.get(2)?.as_str()?;
            let shape_name = pad.get(3)?.as_str()?;
            let at = pad.find("at")?;
            let (lx, ly) = (at.get_f64(1)?, at.get_f64(2)?);
            // A pad's own angle is written absolute, footprint turn included.
            let angle = at.get_f64(3).unwrap_or(0.0);
            let center = copperpour_sexp::geometry::transform_pad(lx, ly, fx, fy, frot);
            let size = pad.find("size")?;
            let (w, h) = (size.get_f64(1)?, size.get_f64(2)?);
            let drill = pad.find("drill");
            let hole_r = drill.and_then(|d| {
                let values: Vec<f64> = d
                    .children()?
                    .iter()
                    .skip(1)
                    .filter_map(|c| c.as_str().and_then(|s| s.parse::<f64>().ok()))
                    .collect();
                values
                    .into_iter()
                    .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
            });
            let offset = drill
                .and_then(|d| d.find("offset"))
                .and_then(xy)
                .unwrap_or((0.0, 0.0));
            let layer_node = pad.find("layers")?;
            let layers = if kind == "np_thru_hole" {
                Vec::new()
            } else {
                expand_copper(&model.copper, &str_children(layer_node))
            };
            Some((
                number,
                shape_name,
                center,
                angle,
                (w, h),
                hole_r,
                offset,
                layers,
            ))
        })();
        let Some((number, shape_name, center, angle, (w, h), hole_r, offset, layers)) = parsed
        else {
            model.skip("pad");
            continue;
        };
        let (shape, size) = match shape_name {
            "circle" => (PadShape::Circle, (w, w)),
            "rect" => (PadShape::Rect, (w, h)),
            "oval" => (PadShape::Oval, (w, h)),
            "roundrect" => (
                PadShape::RoundRect(pad.find_f64("roundrect_rratio").unwrap_or(0.25)),
                (w, h),
            ),
            "trapezoid" => {
                model.approximate("trapezoid pads drawn as their enclosing rectangle");
                let delta = pad.find("rect_delta").and_then(xy).unwrap_or((0.0, 0.0));
                (PadShape::Rect, (w + delta.1.abs(), h + delta.0.abs()))
            }
            "chamfered_rect" => {
                model.approximate("chamfered pads drawn as their rectangle");
                (PadShape::Rect, (w, h))
            }
            "custom" => {
                model.approximate("custom pads drawn as the rectangle enclosing their primitives");
                custom_pad_extent(pad, (w, h))
            }
            _ => {
                model.skip("pad");
                continue;
            }
        };
        let outline = pad_outline(center, offset, size, angle, shape);
        let bbox = BBox::of(outline.iter().copied()).expect("pad outline has points");
        model.pads.push(Pad {
            reference: reference.clone(),
            number,
            net: item_net(pad, table),
            center,
            layers,
            outline,
            bbox,
            hole_r: hole_r.map(|d| d / 2.0),
        });
    }
}

/// The size of the rectangle, centred on the pad, that holds a custom pad's
/// anchor and every primitive (stroke width included).
fn custom_pad_extent(pad: &SexpNode, anchor: P) -> (PadShape, P) {
    let mut half_w = anchor.0 / 2.0;
    let mut half_h = anchor.1 / 2.0;
    if let Some(primitives) = pad.find("primitives") {
        fn visit(node: &SexpNode, half: &mut (f64, f64), width: f64) {
            let width = node.find_f64("width").unwrap_or(width);
            if let Some(children) = node.children() {
                for child in children {
                    match child.head() {
                        Some("xy" | "start" | "end" | "mid") => {
                            if let Some((x, y)) = xy(child) {
                                half.0 = half.0.max(x.abs() + width / 2.0);
                                half.1 = half.1.max(y.abs() + width / 2.0);
                            }
                        }
                        Some(_) => visit(child, half, width),
                        None => {}
                    }
                }
            }
        }
        let mut half = (half_w, half_h);
        // A circle primitive gives its centre and a point on it: reach the
        // whole circle.
        for circle in primitives.find_all("gr_circle") {
            if let (Some(c), Some(e)) = (
                circle.find("center").and_then(xy),
                circle.find("end").and_then(xy),
            ) {
                let r = dist(c, e) + circle.find_f64("width").unwrap_or(0.0) / 2.0;
                half.0 = half.0.max(c.0.abs() + r);
                half.1 = half.1.max(c.1.abs() + r);
            }
        }
        visit(primitives, &mut half, 0.0);
        half_w = half.0;
        half_h = half.1;
    }
    (PadShape::Rect, (2.0 * half_w, 2.0 * half_h))
}

fn read_saved_zone(model: &mut Model, zone: &SexpNode, table: &HashMap<String, String>, net: &str) {
    let layer_names: Vec<&str> = match zone.find("layers") {
        Some(node) => str_children(node),
        None => zone.find_str("layer").into_iter().collect(),
    };
    let layers = expand_copper(&model.copper, &layer_names);
    if let Some(keepout) = zone.find("keepout") {
        let forbids = |what: &str| keepout.find_str(what) == Some("not_allowed");
        let ring = zone
            .find("polygon")
            .and_then(|p| p.find("pts"))
            .and_then(pts_ring);
        match ring {
            Some(ring) if forbids("vias") || forbids("tracks") => {
                let bbox = BBox::of(ring.iter().copied()).expect("ring has points");
                model.keepouts.push(Keepout {
                    layers,
                    ring,
                    bbox,
                    vias: forbids("vias"),
                    tracks: forbids("tracks"),
                });
            }
            Some(_) => {}
            None => model.skip("rule area"),
        }
        return;
    }
    if item_net(zone, table).as_deref() != Some(net) {
        return;
    }
    let label = zone
        .find_str("name")
        .filter(|n| !n.is_empty())
        .or_else(|| zone.find_str("uuid"))
        .unwrap_or("unnamed zone")
        .to_string();
    model.net_zones.push(label.clone());
    let filled_polygons = zone.find_all("filled_polygon");
    let fill_yes = zone
        .find("fill")
        .and_then(|f| f.get(1))
        .and_then(SexpNode::as_str)
        == Some("yes");
    if filled_polygons.is_empty() && !fill_yes {
        model.unfilled_zones.push(label);
        return;
    }
    for filled in filled_polygons {
        let parsed = (|| {
            let layer = filled.find_str("layer")?.to_string();
            let ring = pts_ring(filled.find("pts")?)?;
            Some((layer, Region::new(vec![ring])?))
        })();
        match parsed {
            Some((layer, region)) => model.fills.push(Fill {
                layer,
                zone: label.clone(),
                region,
            }),
            None => model.skip("filled polygon"),
        }
    }
}

// ─── Reading the live board ──────────────────────────────────────────────────

fn v2(v: Option<&kiapi::common::types::Vector2>) -> Option<P> {
    v.map(|v| (nm_to_mm(v.x_nm), nm_to_mm(v.y_nm)))
}

fn layer_label(layer: i32) -> Option<&'static str> {
    kiapi::board::types::BoardLayer::try_from(layer)
        .ok()
        .and_then(layer_name)
}

fn polyline_ring(line: &kiapi::common::types::PolyLine) -> Option<Vec<P>> {
    use kiapi::common::types::poly_line_node::Geometry;
    let mut ring = Vec::new();
    for node in &line.nodes {
        match node.geometry.as_ref()? {
            Geometry::Point(p) => ring.push(v2(Some(p))?),
            Geometry::Arc(arc) => ring.extend(arc_chords(
                v2(arc.start.as_ref())?,
                v2(arc.mid.as_ref())?,
                v2(arc.end.as_ref())?,
            )),
        }
    }
    (ring.len() >= 3).then_some(ring)
}

fn polygon_rings(polygon: &kiapi::common::types::PolygonWithHoles) -> Option<Vec<Vec<P>>> {
    let mut rings = vec![polyline_ring(polygon.outline.as_ref()?)?];
    for hole in &polygon.holes {
        rings.push(polyline_ring(hole)?);
    }
    Some(rings)
}

/// What one live pad contributes, before custom outlines are asked for.
struct LivePad {
    id: String,
    pad: Pad,
    custom_layer: Option<kiapi::board::types::BoardLayer>,
}

fn live_pad(model: &mut Model, reference: &str, pad: &kiapi::board::types::Pad) -> Option<LivePad> {
    use kiapi::board::types::{PadStackShape, PadType};
    let center = v2(pad.position.as_ref())?;
    let stack = pad.pad_stack.as_ref()?;
    let npth = pad.r#type == PadType::PtNpth as i32;
    let names: Vec<&str> = stack
        .layers
        .iter()
        .filter_map(|l| layer_label(*l))
        .collect();
    let layers = if npth {
        Vec::new()
    } else {
        expand_copper(&model.copper, &names)
    };
    let hole_r = stack
        .drill
        .as_ref()
        .and_then(|d| v2(d.diameter.as_ref()))
        .map(|(x, y)| x.max(y) / 2.0)
        .filter(|r| *r > 0.0);
    let copper = stack.copper_layers.first()?;
    let size = v2(copper.size.as_ref())?;
    let offset = v2(copper.offset.as_ref()).unwrap_or((0.0, 0.0));
    let angle = stack.angle.as_ref().map_or(0.0, |a| a.value_degrees);
    let mut custom_layer = None;
    let (shape, size) = match PadStackShape::try_from(copper.shape).ok()? {
        PadStackShape::PssCircle => (PadShape::Circle, (size.0, size.0)),
        PadStackShape::PssRectangle => (PadShape::Rect, size),
        PadStackShape::PssOval => (PadShape::Oval, size),
        PadStackShape::PssRoundrect => (PadShape::RoundRect(copper.corner_rounding_ratio), size),
        PadStackShape::PssTrapezoid => {
            model.approximate("trapezoid pads drawn as their enclosing rectangle");
            let delta = v2(copper.trapezoid_delta.as_ref()).unwrap_or((0.0, 0.0));
            (
                PadShape::Rect,
                (size.0 + delta.1.abs(), size.1 + delta.0.abs()),
            )
        }
        PadStackShape::PssChamferedrect => {
            model.approximate("chamfered pads drawn as their rectangle");
            (PadShape::Rect, size)
        }
        PadStackShape::PssCustom => {
            custom_layer = kiapi::board::types::BoardLayer::try_from(copper.layer).ok();
            (PadShape::Rect, size)
        }
        PadStackShape::PssUnknown => return None,
    };
    let outline = pad_outline(center, offset, size, angle, shape);
    let bbox = BBox::of(outline.iter().copied())?;
    Some(LivePad {
        id: pad
            .id
            .as_ref()
            .map(|id| id.value.clone())
            .unwrap_or_default(),
        pad: Pad {
            reference: reference.to_string(),
            number: pad.number.clone(),
            net: pad
                .net
                .as_ref()
                .map(|n| n.name.clone())
                .filter(|n| !n.is_empty()),
            center,
            layers,
            outline,
            bbox,
            hole_r,
        },
        custom_layer,
    })
}

fn live_model(
    client: &KiCadIpcClient,
    document: kiapi::common::types::DocumentSpecifier,
    net: &str,
) -> anyhow::Result<Model> {
    use kiapi::common::types::KiCadObjectType as Kind;
    let enabled = client.get_enabled_layers_in(document.clone())?;
    let mut model = Model {
        copper: enabled
            .layers
            .iter()
            .map(|l| l.name.clone())
            .filter(|n| copperpour_sexp::layers::is_copper_name(n))
            .collect(),
        ..Model::default()
    };
    model.copper.sort_by_key(|l| copper_rank(l));
    let items = client.get_items_of_types_in(
        document.clone(),
        &[
            Kind::KotPcbFootprint,
            Kind::KotPcbTrace,
            Kind::KotPcbArc,
            Kind::KotPcbVia,
            Kind::KotPcbZone,
        ],
    )?;
    let mut custom: Vec<(usize, String, kiapi::board::types::BoardLayer)> = Vec::new();
    for item in &items {
        live_item(&mut model, item, net, &mut custom)?;
    }
    // KiCad's own outline for each custom pad, on the layer its shape is for.
    let mut by_layer: BTreeMap<i32, Vec<(usize, String)>> = BTreeMap::new();
    for (index, id, layer) in custom {
        by_layer.entry(layer as i32).or_default().push((index, id));
    }
    for (layer, pads) in by_layer {
        let layer = kiapi::board::types::BoardLayer::try_from(layer)?;
        let ids: Vec<String> = pads.iter().map(|(_, id)| id.clone()).collect();
        let outlines = client.get_pad_shapes_as_polygons_in(document.clone(), &ids, layer)?;
        for ((index, _), outline) in pads.into_iter().zip(outlines) {
            if let Some(ring) = polygon_rings(&outline).and_then(|r| r.into_iter().next()) {
                let pad = &mut model.pads[index];
                pad.bbox = BBox::of(ring.iter().copied()).expect("ring has points");
                pad.outline = ring;
            } else {
                model.approximate("custom pads KiCad gave no outline for, drawn as their anchor");
            }
        }
    }
    let names: BTreeSet<String> = model
        .pads
        .iter()
        .filter_map(|p| p.net.clone())
        .chain(model.tracks.iter().filter_map(|t| t.net.clone()))
        .chain(model.vias.iter().filter_map(|v| v.net.clone()))
        .collect();
    model.nets.extend(names);
    Ok(model)
}

fn live_item(
    model: &mut Model,
    item: &prost_types::Any,
    net: &str,
    custom: &mut Vec<(usize, String, kiapi::board::types::BoardLayer)>,
) -> anyhow::Result<()> {
    use kiapi::board::types as board;
    let net_of =
        |n: &Option<board::Net>| n.as_ref().map(|n| n.name.clone()).filter(|n| !n.is_empty());
    if any_is(item, "kiapi.board.types.Track") {
        let t = board::Track::decode(item.value.as_slice())?;
        match (
            v2(t.start.as_ref()),
            v2(t.end.as_ref()),
            t.width.as_ref(),
            layer_label(t.layer),
        ) {
            (Some(a), Some(b), Some(w), Some(layer)) if w.value_nm > 0 => {
                model.tracks.push(Track {
                    a,
                    b,
                    half_width: nm_to_mm(w.value_nm) / 2.0,
                    layer: layer.to_string(),
                    net: net_of(&t.net),
                })
            }
            _ => model.skip("track"),
        }
    } else if any_is(item, "kiapi.board.types.Arc") {
        let t = board::Arc::decode(item.value.as_slice())?;
        match (
            v2(t.start.as_ref()),
            v2(t.mid.as_ref()),
            v2(t.end.as_ref()),
            t.width.as_ref(),
            layer_label(t.layer),
        ) {
            (Some(a), Some(m), Some(b), Some(w), Some(layer)) if w.value_nm > 0 => {
                for pair in arc_chords(a, m, b).windows(2) {
                    model.tracks.push(Track {
                        a: pair[0],
                        b: pair[1],
                        half_width: nm_to_mm(w.value_nm) / 2.0,
                        layer: layer.to_string(),
                        net: net_of(&t.net),
                    });
                }
            }
            _ => model.skip("arc"),
        }
    } else if any_is(item, "kiapi.board.types.Via") {
        let v = board::Via::decode(item.value.as_slice())?;
        let stack = v.pad_stack.as_ref();
        let size = stack
            .and_then(|s| s.copper_layers.first())
            .and_then(|c| v2(c.size.as_ref()))
            .map(|(x, _)| x);
        let drill = stack.and_then(|s| s.drill.as_ref());
        let drill_d = drill.and_then(|d| v2(d.diameter.as_ref())).map(|(x, _)| x);
        let ends =
            drill.and_then(|d| Some((layer_label(d.start_layer)?, layer_label(d.end_layer)?)));
        match (v2(v.position.as_ref()), size, drill_d) {
            (Some(at), Some(size), Some(drill_d)) if size > 0.0 && drill_d > 0.0 => {
                let layers = match ends {
                    Some((a, b)) => span(&model.copper, a, b),
                    None => model.copper.clone(),
                };
                model.vias.push(Via {
                    at,
                    r: size / 2.0,
                    drill_r: drill_d / 2.0,
                    layers,
                    net: net_of(&v.net),
                });
            }
            _ => model.skip("via"),
        }
    } else if any_is(item, "kiapi.board.types.Zone") {
        let z = board::Zone::decode(item.value.as_slice())?;
        live_zone(model, &z, net);
    } else if any_is(item, "kiapi.board.types.FootprintInstance") {
        let fp = board::FootprintInstance::decode(item.value.as_slice())?;
        let reference = fp
            .reference_field
            .as_ref()
            .and_then(|field| field.text.as_ref())
            .and_then(|text| text.text.as_ref())
            .map(|text| text.text.clone())
            .unwrap_or_default();
        for child in fp.definition.iter().flat_map(|d| d.items.iter()) {
            if !any_is(child, "kiapi.board.types.Pad") {
                continue;
            }
            let pad = board::Pad::decode(child.value.as_slice())?;
            match live_pad(model, &reference, &pad) {
                Some(live) => {
                    if let Some(layer) = live.custom_layer {
                        custom.push((model.pads.len(), live.id, layer));
                    }
                    model.pads.push(live.pad);
                }
                None => model.skip("pad"),
            }
        }
    }
    Ok(())
}

fn live_zone(model: &mut Model, z: &kiapi::board::types::Zone, net: &str) {
    use kiapi::board::types::{zone::Settings, ZoneType};
    let names: Vec<&str> = z.layers.iter().filter_map(|l| layer_label(*l)).collect();
    let layers = expand_copper(&model.copper, &names);
    match (ZoneType::try_from(z.r#type).ok(), z.settings.as_ref()) {
        (Some(ZoneType::ZtRuleArea), Some(Settings::RuleAreaSettings(rules))) => {
            if !(rules.keepout_vias || rules.keepout_tracks) {
                return;
            }
            let ring = z
                .outline
                .as_ref()
                .and_then(|o| o.polygons.first())
                .and_then(polygon_rings)
                .and_then(|r| r.into_iter().next());
            match ring {
                Some(ring) => {
                    let bbox = BBox::of(ring.iter().copied()).expect("ring has points");
                    model.keepouts.push(Keepout {
                        layers,
                        ring,
                        bbox,
                        vias: rules.keepout_vias,
                        tracks: rules.keepout_tracks,
                    });
                }
                None => model.skip("rule area"),
            }
        }
        (Some(ZoneType::ZtCopper), Some(Settings::CopperSettings(settings))) => {
            let zone_net = settings.net.as_ref().map(|n| n.name.as_str()).unwrap_or("");
            if !zone_net.is_empty() {
                model.nets.insert(zone_net.to_string());
            }
            if zone_net != net {
                return;
            }
            let label = if z.name.is_empty() {
                z.id.as_ref()
                    .map(|id| id.value.clone())
                    .unwrap_or_else(|| "unnamed zone".into())
            } else {
                z.name.clone()
            };
            model.net_zones.push(label.clone());
            if !z.filled && z.filled_polygons.is_empty() {
                model.unfilled_zones.push(label);
                return;
            }
            for filled in &z.filled_polygons {
                let Some(layer) = layer_label(filled.layer) else {
                    model.skip("filled polygon");
                    continue;
                };
                for polygon in filled.shapes.iter().flat_map(|s| s.polygons.iter()) {
                    match polygon_rings(polygon).and_then(Region::new) {
                        Some(region) => model.fills.push(Fill {
                            layer: layer.to_string(),
                            zone: label.clone(),
                            region,
                        }),
                        None => model.skip("filled polygon"),
                    }
                }
            }
        }
        _ => {}
    }
}

// ─── Design rules ────────────────────────────────────────────────────────────

/// KiCad's own Default net class and board minimums, which apply to a board
/// with no project file.
const DEFAULT_CLEARANCE: f64 = 0.2;
const DEFAULT_TRACK_WIDTH: f64 = 0.2;
const DEFAULT_VIA_DIAMETER: f64 = 0.6;
const DEFAULT_VIA_DRILL: f64 = 0.3;
const DEFAULT_MIN_CLEARANCE: f64 = 0.0;
const DEFAULT_HOLE_CLEARANCE: f64 = 0.25;
const DEFAULT_HOLE_TO_HOLE: f64 = 0.25;

#[derive(Debug, Clone)]
struct NetClass {
    name: String,
    priority: i64,
    clearance: Option<f64>,
    track_width: Option<f64>,
    via_diameter: Option<f64>,
    via_drill: Option<f64>,
}

#[derive(Debug, Clone)]
struct Rules {
    source: &'static str,
    project: PathBuf,
    classes: Vec<NetClass>,
    patterns: Vec<(String, String)>,
    assignments: HashMap<String, Vec<String>>,
    min_clearance: f64,
    hole_clearance: f64,
    hole_to_hole: f64,
}

/// What a net resolves to: each setting from its highest-priority class that
/// sets it, then the Default class, then KiCad's built-in Default.
#[derive(Debug, Clone)]
struct Resolved {
    class: String,
    clearance: f64,
    track_width: f64,
    via_diameter: f64,
    via_drill: f64,
}

impl Rules {
    fn load(board_path: &Path) -> Result<Self, CallToolResult> {
        let project = board_path.with_extension("kicad_pro");
        let mut rules = Rules {
            source: board_source::FROM_PROJECT_FILE,
            project: project.clone(),
            classes: Vec::new(),
            patterns: Vec::new(),
            assignments: HashMap::new(),
            min_clearance: DEFAULT_MIN_CLEARANCE,
            hole_clearance: DEFAULT_HOLE_CLEARANCE,
            hole_to_hole: DEFAULT_HOLE_TO_HOLE,
        };
        let text = match std::fs::read_to_string(&project) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                rules.source = "kicad_defaults";
                return Ok(rules);
            }
            Err(error) => {
                return Err(CallToolResult::error_kind(
                    ToolErrorKind::MalformedFile {
                        path: project.display().to_string(),
                        reason: format!("unreadable: {error}"),
                    },
                    format!(
                        "Could not read the project file {} for the design rules: {error}",
                        project.display()
                    ),
                ))
            }
        };
        let settings: Value = serde_json::from_str(&text).map_err(|error| {
            CallToolResult::error_kind(
                ToolErrorKind::MalformedFile {
                    path: project.display().to_string(),
                    reason: format!("malformed_json: {error}"),
                },
                format!(
                    "The project file {} is not valid JSON ({error}), so its design rules are \
                     unknown and no default was substituted.",
                    project.display()
                ),
            )
        })?;
        let number = |v: &Value| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
        let board_rules = &settings["board"]["design_settings"]["rules"];
        if let Some(v) = number(&board_rules["min_clearance"]) {
            rules.min_clearance = v;
        }
        if let Some(v) = number(&board_rules["min_hole_clearance"]) {
            rules.hole_clearance = v;
        }
        if let Some(v) = number(&board_rules["min_hole_to_hole"]) {
            rules.hole_to_hole = v;
        }
        let net_settings = &settings["net_settings"];
        for class in net_settings["classes"].as_array().into_iter().flatten() {
            let Some(name) = class["name"].as_str() else {
                continue;
            };
            rules.classes.push(NetClass {
                name: name.to_string(),
                priority: class["priority"].as_i64().unwrap_or(i64::from(i32::MAX)),
                clearance: number(&class["clearance"]),
                track_width: number(&class["track_width"]).filter(|v| *v > 0.0),
                via_diameter: number(&class["via_diameter"]).filter(|v| *v > 0.0),
                via_drill: number(&class["via_drill"]).filter(|v| *v > 0.0),
            });
        }
        for pattern in net_settings["netclass_patterns"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let (Some(p), Some(c)) = (pattern["pattern"].as_str(), pattern["netclass"].as_str())
            {
                rules.patterns.push((p.to_string(), c.to_string()));
            }
        }
        if let Some(map) = net_settings["netclass_assignments"].as_object() {
            for (net, classes) in map {
                let names: Vec<String> = match classes {
                    Value::String(s) => vec![s.clone()],
                    Value::Array(a) => a
                        .iter()
                        .filter_map(|c| c.as_str().map(String::from))
                        .collect(),
                    _ => Vec::new(),
                };
                rules.assignments.insert(net.clone(), names);
            }
        }
        Ok(rules)
    }

    fn resolve(&self, net: Option<&str>) -> Resolved {
        let mut matched: Vec<&NetClass> = Vec::new();
        if let Some(net) = net {
            let mut names: Vec<&str> = self
                .patterns
                .iter()
                .filter(|(p, _)| super::pcb_routing::wildcard_matches(p, net))
                .map(|(_, c)| c.as_str())
                .collect();
            if let Some(assigned) = self.assignments.get(net) {
                names.extend(assigned.iter().map(String::as_str));
            }
            matched = self
                .classes
                .iter()
                .filter(|c| c.name != "Default" && names.contains(&c.name.as_str()))
                .collect();
            matched.sort_by_key(|c| c.priority);
        }
        let default = self.classes.iter().find(|c| c.name == "Default");
        let pick = |get: fn(&NetClass) -> Option<f64>, fallback: f64| {
            matched
                .iter()
                .find_map(|c| get(c))
                .or_else(|| default.and_then(get))
                .unwrap_or(fallback)
        };
        Resolved {
            class: matched
                .first()
                .map_or_else(|| "Default".to_string(), |c| c.name.clone()),
            clearance: pick(|c| c.clearance, DEFAULT_CLEARANCE),
            track_width: pick(|c| c.track_width, DEFAULT_TRACK_WIDTH),
            via_diameter: pick(|c| c.via_diameter, DEFAULT_VIA_DIAMETER),
            via_drill: pick(|c| c.via_drill, DEFAULT_VIA_DRILL),
        }
    }
}

// ─── Connectivity ────────────────────────────────────────────────────────────

struct UnionFind(Vec<usize>);

impl UnionFind {
    fn new(n: usize) -> Self {
        UnionFind((0..n).collect())
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.0[x] != x {
            self.0[x] = self.0[self.0[x]];
            x = self.0[x];
        }
        x
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        if a != b {
            self.0[a] = b;
        }
    }
}

/// One connected group of the net's copper that holds fill.
#[derive(Debug, Clone, Default)]
struct Group {
    fills: Vec<usize>,
    pads: Vec<usize>,
    vias: Vec<usize>,
    tracks: Vec<usize>,
    area: f64,
}

/// The net's copper split into connected groups. Node ids: fills first, then
/// the net's pads, vias and tracks, each by index into the model.
fn groups(model: &Model, net: &str) -> Vec<Group> {
    let pads: Vec<usize> = (0..model.pads.len())
        .filter(|&i| model.pads[i].net.as_deref() == Some(net) && !model.pads[i].layers.is_empty())
        .collect();
    let vias: Vec<usize> = (0..model.vias.len())
        .filter(|&i| model.vias[i].net.as_deref() == Some(net))
        .collect();
    let tracks: Vec<usize> = (0..model.tracks.len())
        .filter(|&i| model.tracks[i].net.as_deref() == Some(net))
        .collect();
    let (nf, np, nv) = (model.fills.len(), pads.len(), vias.len());
    let pad_node = |k: usize| nf + k;
    let via_node = |k: usize| nf + np + k;
    let track_node = |k: usize| nf + np + nv + k;
    let mut uf = UnionFind::new(nf + np + nv + tracks.len());

    for (i, fill) in model.fills.iter().enumerate() {
        for (j, other) in model.fills.iter().enumerate().skip(i + 1) {
            if fill.layer == other.layer && fill.region.touches_region(&other.region) {
                uf.join(i, j);
            }
        }
        for (k, &p) in pads.iter().enumerate() {
            let pad = &model.pads[p];
            if pad.on(&fill.layer) && fill.region.touches_ring(&pad.outline, &pad.bbox) {
                uf.join(i, pad_node(k));
            }
        }
        for (k, &v) in vias.iter().enumerate() {
            let via = &model.vias[v];
            if via.layers.contains(&fill.layer) && fill.region.touches_disc(via.at, via.r) {
                uf.join(i, via_node(k));
            }
        }
        for (k, &t) in tracks.iter().enumerate() {
            let track = &model.tracks[t];
            if track.layer == fill.layer
                && fill
                    .region
                    .touches_stroke(track.a, track.b, track.half_width)
            {
                uf.join(i, track_node(k));
            }
        }
    }
    for (k, &p) in pads.iter().enumerate() {
        let pad = &model.pads[p];
        for (m, &q) in pads.iter().enumerate().skip(k + 1) {
            let other = &model.pads[q];
            if pad.bbox.overlaps(&other.bbox)
                && pad.layers.iter().any(|l| other.on(l))
                && (pad
                    .outline
                    .iter()
                    .any(|v| ring_contains(&other.outline, *v))
                    || other
                        .outline
                        .iter()
                        .any(|v| ring_contains(&pad.outline, *v))
                    || ring_edges(&pad.outline).any(|(a, b)| {
                        ring_edges(&other.outline).any(|(c, d)| segs_cross(a, b, c, d))
                    }))
            {
                uf.join(pad_node(k), pad_node(m));
            }
        }
        for (m, &v) in vias.iter().enumerate() {
            let via = &model.vias[v];
            if pad.layers.iter().any(|l| via.layers.contains(l))
                && ring_point_dist(&pad.outline, via.at) <= via.r + TOUCH_MM
            {
                uf.join(pad_node(k), via_node(m));
            }
        }
        for (m, &t) in tracks.iter().enumerate() {
            let track = &model.tracks[t];
            if pad.on(&track.layer)
                && ring_seg_dist(&pad.outline, track.a, track.b) <= track.half_width + TOUCH_MM
            {
                uf.join(pad_node(k), track_node(m));
            }
        }
    }
    for (k, &v) in vias.iter().enumerate() {
        let via = &model.vias[v];
        for (m, &w) in vias.iter().enumerate().skip(k + 1) {
            let other = &model.vias[w];
            if via.layers.iter().any(|l| other.layers.contains(l))
                && dist(via.at, other.at) <= via.r + other.r + TOUCH_MM
            {
                uf.join(via_node(k), via_node(m));
            }
        }
        for (m, &t) in tracks.iter().enumerate() {
            let track = &model.tracks[t];
            if via.layers.contains(&track.layer)
                && seg_point_dist(via.at, track.a, track.b) <= via.r + track.half_width + TOUCH_MM
            {
                uf.join(via_node(k), track_node(m));
            }
        }
    }
    for (k, &t) in tracks.iter().enumerate() {
        let track = &model.tracks[t];
        for (m, &u) in tracks.iter().enumerate().skip(k + 1) {
            let other = &model.tracks[u];
            if track.layer == other.layer
                && seg_seg_dist(track.a, track.b, other.a, other.b)
                    <= track.half_width + other.half_width + TOUCH_MM
            {
                uf.join(track_node(k), track_node(m));
            }
        }
    }

    let mut by_root: BTreeMap<usize, Group> = BTreeMap::new();
    for i in 0..nf {
        let g = by_root.entry(uf.find(i)).or_default();
        g.fills.push(i);
        g.area += model.fills[i].region.area;
    }
    for (k, &p) in pads.iter().enumerate() {
        let root = uf.find(pad_node(k));
        if let Some(g) = by_root.get_mut(&root) {
            g.pads.push(p);
        }
    }
    for (k, &v) in vias.iter().enumerate() {
        let root = uf.find(via_node(k));
        if let Some(g) = by_root.get_mut(&root) {
            g.vias.push(v);
        }
    }
    for (k, &t) in tracks.iter().enumerate() {
        let root = uf.find(track_node(k));
        if let Some(g) = by_root.get_mut(&root) {
            g.tracks.push(t);
        }
    }
    let mut out: Vec<Group> = by_root.into_values().collect();
    out.sort_by(|a, b| b.area.total_cmp(&a.area));
    out
}

// ─── Proposals ───────────────────────────────────────────────────────────────

struct Planner<'a> {
    model: &'a Model,
    net: &'a str,
    rules: &'a Rules,
    clearance_by_net: HashMap<Option<String>, f64>,
    via_r: f64,
    drill_r: f64,
    track_width: f64,
    /// Main-group fills, by layer.
    main: Vec<&'a Fill>,
    /// Vias already proposed, which later proposals keep clear of.
    planned: Vec<Via>,
}

#[derive(Debug, Clone)]
enum Proposal {
    Via { at: P, piece: usize },
    TrackAndVia { pad: usize, at: P, layer: String },
    Unresolved(String),
}

impl<'a> Planner<'a> {
    /// Required gap between the new copper and copper of `other`.
    fn clearance(&self, other: &Option<String>) -> f64 {
        self.clearance_by_net
            .get(other)
            .copied()
            .unwrap_or(DEFAULT_CLEARANCE)
    }

    /// Whether a via at `p` keeps every clearance to the board's other copper,
    /// holes and via keep-outs. Fill is checked by the caller.
    fn via_site_clear(&self, p: P, near: &Near) -> bool {
        let (rv, rd) = (self.via_r, self.drill_r);
        let net = Some(self.net.to_string());
        for k in &near.keepouts {
            let k = &self.model.keepouts[*k];
            if k.vias && ring_point_dist(&k.ring, p) < rv {
                return false;
            }
        }
        for &i in &near.pads {
            let pad = &self.model.pads[i];
            if !pad.layers.is_empty() {
                let gap = rv + self.clearance(&pad.net);
                if ring_point_dist(&pad.outline, p) < gap {
                    return false;
                }
            }
            if let Some(hole_r) = pad.hole_r {
                let d = dist(p, pad.center);
                if d < rd + hole_r + self.rules.hole_to_hole {
                    return false;
                }
                if pad.net != net && d < rv + hole_r + self.rules.hole_clearance {
                    return false;
                }
            }
        }
        for via in near
            .vias
            .iter()
            .map(|i| &self.model.vias[*i])
            .chain(self.planned.iter())
        {
            let d = dist(p, via.at);
            if d < rv + via.r + self.clearance(&via.net)
                || d < rd + via.drill_r + self.rules.hole_to_hole
            {
                return false;
            }
        }
        for &i in &near.tracks {
            let t = &self.model.tracks[i];
            if t.net == net {
                continue;
            }
            let d = seg_point_dist(p, t.a, t.b) - t.half_width;
            if d < rv + self.clearance(&t.net) || d < rd + self.rules.hole_clearance {
                return false;
            }
        }
        true
    }

    /// Whether a via at `p` sits wholly inside main fill on a layer other
    /// than `except`.
    fn in_main_elsewhere(&self, p: P, except: &str) -> bool {
        self.main
            .iter()
            .any(|f| f.layer != except && f.region.holds_disc(p, self.via_r))
    }

    /// Whether a track `a`–`b` on `layer` keeps clear of other nets' copper,
    /// holes and track keep-outs on that layer. `from_pad` is the pad it
    /// starts on.
    fn track_clear(&self, a: P, b: P, layer: &str, from_pad: usize, near: &Near) -> bool {
        let hw = self.track_width / 2.0;
        let net = Some(self.net.to_string());
        for k in &near.keepouts {
            let k = &self.model.keepouts[*k];
            if k.tracks && k.layers.iter().any(|l| l == layer) && ring_seg_dist(&k.ring, a, b) < hw
            {
                return false;
            }
        }
        for &i in &near.pads {
            let pad = &self.model.pads[i];
            if i == from_pad {
                continue;
            }
            if pad.on(layer)
                && pad.net != net
                && ring_seg_dist(&pad.outline, a, b) < hw + self.clearance(&pad.net)
            {
                return false;
            }
            if let Some(hole_r) = pad.hole_r {
                if pad.net != net
                    && seg_point_dist(pad.center, a, b) < hw + hole_r + self.rules.hole_clearance
                {
                    return false;
                }
            }
        }
        for &i in &near.vias {
            let via = &self.model.vias[i];
            if via.net != net
                && via.layers.iter().any(|l| l == layer)
                && seg_point_dist(via.at, a, b) < hw + via.r + self.clearance(&via.net)
            {
                return false;
            }
        }
        for &i in &near.tracks {
            let t = &self.model.tracks[i];
            if t.net != net
                && t.layer == layer
                && seg_seg_dist(a, b, t.a, t.b) < hw + t.half_width + self.clearance(&t.net)
            {
                return false;
            }
        }
        true
    }

    /// Items whose copper can matter within `area`.
    fn near(&self, area: BBox) -> Near {
        let max_clearance = self
            .clearance_by_net
            .values()
            .copied()
            .fold(DEFAULT_CLEARANCE, f64::max)
            .max(self.rules.hole_clearance)
            .max(self.rules.hole_to_hole);
        let q = area.inflate(self.via_r + self.track_width + max_clearance + 0.1);
        let m = self.model;
        Near {
            pads: (0..m.pads.len())
                .filter(|&i| {
                    m.pads[i]
                        .bbox
                        .inflate(m.pads[i].hole_r.unwrap_or(0.0))
                        .overlaps(&q)
                })
                .collect(),
            vias: (0..m.vias.len())
                .filter(|&i| {
                    BBox::of([m.vias[i].at])
                        .expect("point")
                        .inflate(m.vias[i].r)
                        .overlaps(&q)
                })
                .collect(),
            tracks: (0..m.tracks.len())
                .filter(|&i| {
                    let t = &m.tracks[i];
                    BBox::of([t.a, t.b])
                        .expect("points")
                        .inflate(t.half_width)
                        .overlaps(&q)
                })
                .collect(),
            keepouts: (0..m.keepouts.len())
                .filter(|&i| m.keepouts[i].bbox.overlaps(&q))
                .collect(),
        }
    }

    fn propose(&mut self, group: &Group) -> Proposal {
        let mut pieces = group.fills.clone();
        pieces.sort_by(|a, b| {
            self.model.fills[*b]
                .region
                .area
                .total_cmp(&self.model.fills[*a].region.area)
        });
        for &piece in &pieces {
            let fill = &self.model.fills[piece];
            if let Some(at) = self.via_in_piece(fill) {
                self.plan_via(at);
                return Proposal::Via { at, piece };
            }
        }
        let mut island_pads: Vec<usize> = group
            .pads
            .iter()
            .copied()
            .filter(|&p| {
                let pad = &self.model.pads[p];
                pad.layers.len() == 1
                    && group
                        .fills
                        .iter()
                        .any(|f| pad.on(&self.model.fills[*f].layer))
            })
            .collect();
        island_pads.sort_by_key(|&p| self.model.pads[p].label());
        for &p in &island_pads {
            if let Some((at, layer)) = self.via_near_pad(p) {
                self.plan_via(at);
                return Proposal::TrackAndVia { pad: p, at, layer };
            }
        }
        let size = format!(
            "{} mm via ({} mm drill)",
            round3(self.via_r * 2.0),
            round3(self.drill_r * 2.0)
        );
        Proposal::Unresolved(if island_pads.is_empty() {
            format!(
                "No point in the island holds a {size} that is also inside main {} fill on another \
                 layer and clear of other copper, holes and via keep-outs; the island has no \
                 single-layer {} pad to run a track from.",
                self.net, self.net
            )
        } else {
            format!(
                "No point in the island holds a {size} that is also inside main {} fill on another \
                 layer and clear of other copper, holes and via keep-outs, and no via site within \
                 {TRACK_REACH_MM} mm of its pads ({}) is both inside main fill on another layer and \
                 reachable by a straight track clear of other nets and holes.",
                self.net,
                island_pads
                    .iter()
                    .map(|p| self.model.pads[*p].label())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
    }

    fn plan_via(&mut self, at: P) {
        self.planned.push(Via {
            at,
            r: self.via_r,
            drill_r: self.drill_r,
            layers: self.model.copper.clone(),
            net: Some(self.net.to_string()),
        });
    }

    /// The valid via site inside `fill` nearest its centre.
    fn via_in_piece(&self, fill: &Fill) -> Option<P> {
        let b = fill.region.bbox;
        let (w, h) = (b.max_x - b.min_x, b.max_y - b.min_y);
        if w < 2.0 * self.via_r || h < 2.0 * self.via_r {
            return None;
        }
        let step = (w * h / TARGET_CANDIDATES)
            .sqrt()
            .clamp(MIN_STEP_MM, MAX_STEP_MM);
        let near = self.near(b);
        let center = b.center();
        let mut best: Option<(f64, P)> = None;
        let (nx, ny) = (
            ((w - 2.0 * self.via_r) / step).floor() as usize,
            ((h - 2.0 * self.via_r) / step).floor() as usize,
        );
        for j in 0..=ny {
            for i in 0..=nx {
                let p = (
                    round3(b.min_x + self.via_r + i as f64 * step),
                    round3(b.min_y + self.via_r + j as f64 * step),
                );
                let d = dist(p, center);
                if best.is_some_and(|(bd, _)| bd <= d) {
                    continue;
                }
                if fill.region.holds_disc(p, self.via_r)
                    && self.in_main_elsewhere(p, &fill.layer)
                    && self.via_site_clear(p, &near)
                {
                    best = Some((d, p));
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// The nearest via site within reach of pad `p` with a clear straight
    /// track to it on the pad's layer.
    fn via_near_pad(&self, p: usize) -> Option<(P, String)> {
        let pad = &self.model.pads[p];
        let layer = pad.layers.first()?.clone();
        let c = pad.center;
        let near = self.near(BBox::of([c]).expect("point").inflate(TRACK_REACH_MM));
        let steps = (TRACK_REACH_MM / PAD_SEARCH_STEP_MM).round() as i64;
        let mut candidates: Vec<(f64, P)> = Vec::new();
        for j in -steps..=steps {
            for i in -steps..=steps {
                let p = (
                    round3(c.0 + i as f64 * PAD_SEARCH_STEP_MM),
                    round3(c.1 + j as f64 * PAD_SEARCH_STEP_MM),
                );
                let d = dist(p, c);
                if d <= TRACK_REACH_MM {
                    candidates.push((d, p));
                }
            }
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        candidates
            .into_iter()
            .map(|(_, q)| q)
            .find(|&q| {
                self.in_main_elsewhere(q, &layer)
                    && self.via_site_clear(q, &near)
                    && self.track_clear(c, q, &layer, p, &near)
            })
            .map(|q| (q, layer))
    }
}

struct Near {
    pads: Vec<usize>,
    vias: Vec<usize>,
    tracks: Vec<usize>,
    keepouts: Vec<usize>,
}

/// Why a group holds no connection to the main group, as far as the model
/// can tell.
fn isolation(model: &Model, group: &Group, net: &str) -> Value {
    if group.pads.is_empty() && group.vias.is_empty() && group.tracks.is_empty() {
        return json!({
            "kind": "no_connections",
            "detail": format!(
                "The fill touches no {net} pad, via or track: copper KiCad kept as a zone piece \
                 (island removal off, or the piece is above the zone's minimum island area)."
            ),
        });
    }
    if !group.vias.is_empty() {
        return json!({
            "kind": "vias_reach_no_main_copper",
            "detail": format!(
                "Its {net} vias join it only to other cut-off copper: on their other layers they \
                 land on no main {net} fill."
            ),
        });
    }
    let layers: BTreeSet<&str> = group
        .fills
        .iter()
        .map(|f| model.fills[*f].layer.as_str())
        .collect();
    json!({
        "kind": "no_layer_change",
        "detail": format!(
            "It holds {net} pads or tracks on {} only, with no via or through-hole pad to main \
             {net} fill on another layer; other copper or the zone outline separates it from main \
             fill on its own layer.",
            layers.into_iter().collect::<Vec<_>>().join(", ")
        ),
    })
}

// ─── The handler ─────────────────────────────────────────────────────────────

fn canonical_board(args: &Value) -> Result<PathBuf, CallToolResult> {
    let path = get_path(args, "board").map_err(|error| invalid_arg("board", &error.to_string()))?;
    path.canonicalize().map_err(|error| {
        let message = format!("Could not resolve board path '{}': {error}", path.display());
        let kind = if error.kind() == std::io::ErrorKind::NotFound {
            ToolErrorKind::file_not_found(&path)
        } else {
            ToolErrorKind::HandlerError {
                reason: message.clone(),
            }
        };
        CallToolResult::error_kind(kind, message)
    })
}

fn optional_size(args: &Value, key: &str) -> Result<Option<f64>, CallToolResult> {
    match &args[key] {
        Value::Null => Ok(None),
        value => match value.as_f64() {
            Some(n) if n.is_finite() && n > 0.0 && n <= 25.0 => Ok(Some(n)),
            _ => Err(invalid_arg(
                key,
                "must be a number of millimetres greater than 0 and at most 25",
            )),
        },
    }
}

async fn handle_plan_zone_stitching(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = match canonical_board(args) {
        Ok(path) => path,
        Err(refusal) => return Ok(refusal),
    };
    let net = match &args["net"] {
        Value::Null => "GND".to_string(),
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => return Ok(invalid_arg("net", "must be a non-empty net name")),
    };
    let via_diameter = match optional_size(args, "via_diameter_mm") {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal),
    };
    let via_drill = match optional_size(args, "via_drill_mm") {
        Ok(v) => v,
        Err(refusal) => return Ok(refusal),
    };
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let rules = match Rules::load(&board_path) {
        Ok(rules) => rules,
        Err(refusal) => return Ok(refusal),
    };

    let observed = board_source::read_board(ctx, &board_path, source, "zone fill read", {
        let net = net.clone();
        move |client, document| live_model(client, document, &net)
    })
    .await?;
    let (model, board_from, evidence) = match observed {
        BoardRead::Live(model) => (model, board_source::FROM_IPC, board_source::live_evidence()),
        BoardRead::Saved(why) => {
            let content = read_consistent(&board_path)?;
            let model = match saved_model(&content, &net) {
                Ok(model) => model,
                Err(error) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::MalformedFile {
                            path: board_path.display().to_string(),
                            reason: error.to_string(),
                        },
                        format!(
                            "Could not read the saved board {}: {error}",
                            board_path.display()
                        ),
                    ))
                }
            };
            (model, board_source::FROM_SAVED_BOARD, why.evidence())
        }
        BoardRead::Refused(refusal) => return Ok(refusal),
    };

    if !model.nets.contains(&net) {
        let mut known: Vec<&String> = model.nets.iter().collect();
        known.truncate(40);
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "net".to_string(),
                reason: format!("the board has no net '{net}'"),
            },
            format!(
                "The board has no net '{net}' (net names are case-sensitive). Nets on the board \
                 include: {}.",
                known
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }

    let resolved = rules.resolve(Some(&net));
    let via_diameter_mm = via_diameter.unwrap_or(resolved.via_diameter);
    let via_drill_mm = via_drill.unwrap_or(resolved.via_drill);
    if via_drill_mm >= via_diameter_mm {
        return Ok(invalid_arg(
            if via_drill.is_some() { "via_drill_mm" } else { "via_diameter_mm" },
            &format!(
                "the via drill ({via_drill_mm} mm) must be smaller than its diameter ({via_diameter_mm} mm)"
            ),
        ));
    }

    let body = plan(
        &model,
        &net,
        &rules,
        &resolved,
        via_diameter_mm,
        via_drill_mm,
        PlanInput {
            board_path: &board_path,
            size_from_argument: (via_diameter.is_some(), via_drill.is_some()),
            board_from,
            evidence,
        },
    );
    Ok(CallToolResult::json(&body))
}

struct PlanInput<'a> {
    board_path: &'a Path,
    size_from_argument: (bool, bool),
    board_from: &'static str,
    evidence: Value,
}

fn plan(
    model: &Model,
    net: &str,
    rules: &Rules,
    resolved: &Resolved,
    via_diameter_mm: f64,
    via_drill_mm: f64,
    input: PlanInput<'_>,
) -> Value {
    let rules_json = json!({
        "source": rules.source,
        "project_file": rules.project.display().to_string(),
        "net_class": resolved.class,
        "clearance_mm": resolved.clearance.max(rules.min_clearance),
        "track_width_mm": resolved.track_width,
        "via_diameter_mm": via_diameter_mm,
        "via_drill_mm": via_drill_mm,
        "via_size_source": if input.size_from_argument.0 || input.size_from_argument.1 { "argument" } else { "net_class" },
        "hole_clearance_mm": rules.hole_clearance,
        "hole_to_hole_mm": rules.hole_to_hole,
        "min_clearance_mm": rules.min_clearance,
    });
    let mut not_checked = vec![
        "other nets' zone fills (refill_zones pours them again around new copper)".to_string(),
        "custom rules in the .kicad_dru".to_string(),
        "rule areas inside footprints".to_string(),
    ];
    for (what, count) in &model.approximated {
        not_checked.push(format!("{count} {what}"));
    }
    let skipped: BTreeMap<&str, usize> = model.skipped.clone();

    let groups = groups(model, net);
    let status = if model.net_zones.is_empty() {
        "no_zones"
    } else if model.fills.is_empty() && !model.unfilled_zones.is_empty() {
        "zones_unfilled"
    } else if model.fills.is_empty() {
        "no_fill"
    } else if groups.len() <= 1 {
        "connected"
    } else {
        "islands_found"
    };

    let mut clearance_by_net: HashMap<Option<String>, f64> = HashMap::new();
    let own = resolved.clearance;
    clearance_by_net.insert(None, own.max(rules.min_clearance));
    for other in &model.nets {
        let c = rules.resolve(Some(other)).clearance;
        clearance_by_net.insert(Some(other.clone()), own.max(c).max(rules.min_clearance));
    }
    let main_fills: Vec<&Fill> = groups
        .first()
        .map(|g| g.fills.iter().map(|f| &model.fills[*f]).collect())
        .unwrap_or_default();
    let mut planner = Planner {
        model,
        net,
        rules,
        clearance_by_net,
        via_r: via_diameter_mm / 2.0,
        drill_r: via_drill_mm / 2.0,
        track_width: resolved.track_width,
        main: main_fills,
        planned: Vec::new(),
    };

    let mut islands = Vec::new();
    let mut plan_vias = Vec::new();
    let mut plan_tracks = Vec::new();
    let mut unresolved = 0usize;
    for (index, group) in groups.iter().enumerate().skip(1) {
        let mut fills = group.fills.clone();
        fills.sort_by(|a, b| {
            model.fills[*b]
                .region
                .area
                .total_cmp(&model.fills[*a].region.area)
        });
        let bbox = fills
            .iter()
            .map(|f| model.fills[*f].region.bbox)
            .reduce(BBox::union)
            .expect("an island holds fill");
        let layers: BTreeSet<&str> = fills
            .iter()
            .map(|f| model.fills[*f].layer.as_str())
            .collect();
        let mut layers: Vec<&str> = layers.into_iter().collect();
        layers.sort_by_key(|l| copper_rank(l));
        let proposal = planner.propose(group);
        let via_json = |at: P| {
            json!({
                "position": { "x": at.0, "y": at.1 },
                "size": via_diameter_mm,
                "drill": via_drill_mm,
                "net": net,
            })
        };
        let proposal_json = match &proposal {
            Proposal::Via { at, piece } => {
                plan_vias.push(via_json(*at));
                json!({
                    "kind": "via",
                    "via": via_json(*at),
                    "detail": format!(
                        "Via inside the island's {} piece and inside main {net} fill on another layer.",
                        model.fills[*piece].layer
                    ),
                })
            }
            Proposal::TrackAndVia { pad, at, layer } => {
                let c = model.pads[*pad].center;
                let track = json!({
                    "start": { "x": round3(c.0), "y": round3(c.1) },
                    "end": { "x": at.0, "y": at.1 },
                    "width": resolved.track_width,
                    "layer": layer,
                    "net": net,
                });
                plan_vias.push(via_json(*at));
                plan_tracks.push(track.clone());
                json!({
                    "kind": "track_and_via",
                    "via": via_json(*at),
                    "track": track,
                    "detail": format!(
                        "No via fits inside the island; a via in main {net} fill on another layer, \
                         {} mm from pad {}, with a straight {layer} track to it.",
                        round3(dist(c, *at)),
                        model.pads[*pad].label()
                    ),
                })
            }
            Proposal::Unresolved(reason) => {
                unresolved += 1;
                json!({ "kind": "unresolved", "reason": reason })
            }
        };
        islands.push(json!({
            "index": index,
            "layers": layers,
            "area_mm2": round3(group.area),
            "bbox": bbox.json(),
            "pieces": fills.iter().map(|f| {
                let fill = &model.fills[*f];
                json!({
                    "layer": fill.layer,
                    "zone": fill.zone,
                    "area_mm2": round3(fill.region.area),
                    "bbox": fill.region.bbox.json(),
                })
            }).collect::<Vec<_>>(),
            "pads": group.pads.iter().map(|p| model.pads[*p].label()).collect::<Vec<_>>(),
            "vias": group.vias.iter().map(|v| {
                let via = &model.vias[*v];
                json!({ "x": round3(via.at.0), "y": round3(via.at.1) })
            }).collect::<Vec<_>>(),
            "isolation": isolation(model, group, net),
            "proposal": proposal_json,
        }));
    }

    let main_json = groups.first().map(|g| {
        let layers: BTreeSet<&str> = g
            .fills
            .iter()
            .map(|f| model.fills[*f].layer.as_str())
            .collect();
        let mut layers: Vec<&str> = layers.into_iter().collect();
        layers.sort_by_key(|l| copper_rank(l));
        json!({
            "rule": "largest total fill area",
            "layers": layers,
            "area_mm2": round3(g.area),
            "piece_count": g.fills.len(),
            "pad_count": g.pads.len(),
            "via_count": g.vias.len(),
        })
    });

    let note = match status {
        "no_zones" => format!(
            "The board has no zone on net '{net}', so there is no pour to stitch. Add one with \
             add_copper_pour or add_zone first."
        ),
        "zones_unfilled" => format!(
            "No zone of net '{net}' is filled ({}), so there are no pour pieces to check. Run \
             refill_zones, save if reading the saved file, and call again.",
            model.unfilled_zones.join(", ")
        ),
        "no_fill" => format!(
            "The zones of net '{net}' are filled but hold no copper, so there are no pour pieces \
             to check."
        ),
        "connected" => format!(
            "Every filled piece of net '{net}' is one connected group; no stitching needed."
        ),
        _ if unresolved == 0 => format!(
            "{} island(s) of net '{net}' found, each with a proposal. This is a proposal: \
             dry-run plan with apply_copper, apply it, then refill_zones and run_drc verify it.",
            islands.len()
        ),
        _ => format!(
            "{} island(s) of net '{net}' found, {unresolved} without a proposal (see each \
             island's reason). The plan covers the rest; apply_copper, refill_zones and run_drc \
             verify it.",
            islands.len()
        ),
    };

    let note = if model.unfilled_zones.is_empty() || status == "zones_unfilled" {
        note
    } else {
        format!(
            "{note} Not filled, so not checked: {}; run refill_zones for a complete answer.",
            model.unfilled_zones.join(", ")
        )
    };

    let mut body = json!({
        "board": input.board_path.display().to_string(),
        "net": net,
        "status": status,
        "note": note,
        "zone_count": model.net_zones.len(),
        "unfilled_zones": model.unfilled_zones,
        "fill_piece_count": model.fills.len(),
        "group_count": groups.len(),
        "main_group": main_json,
        "island_count": islands.len(),
        "unresolved_count": unresolved,
        "islands": islands,
        "plan": { "tracks": plan_tracks, "vias": plan_vias },
        "rules": rules_json,
        "not_checked": not_checked,
        "skipped_items": skipped,
    });
    board_source::provenance(
        &mut body,
        json!({
            "board": input.board_from,
            "rules": rules.source,
            "islands": board_source::FROM_DERIVED,
            "plan": board_source::FROM_DERIVED,
        }),
        input.evidence,
    );
    body
}

#[cfg(test)]
#[path = "pcb_zone_stitching_tests.rs"]
mod tests;
