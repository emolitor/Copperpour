//! `report_key_matrix`: measure a keyboard's switch matrix as it is routed.
//!
//! The method follows two survey passes over open-source keyboard boards.
//! Nets are classified by the footprints they touch, never by their names: a
//! net on four or more switches and on more switches than diodes is a
//! switch-side backbone, a net on four or more diodes is a diode-side
//! backbone, and a net on exactly one switch and one diode is a per-key link.
//! A net on one diode and two or three switches is also a per-key link: the
//! extra switches are alternate footprints of a multi-layout board.
//! One diode package may serve several keys (BAV70 in SOT-23), so nothing here
//! assumes one diode per switch.
//!
//! Whole-net layer shares say little about which layer carries rows or
//! columns, because controller feeds and diode banks dilute them. The local
//! link measure answers that: for neighbouring keys on one backbone, follow
//! the copper between their terminals and count where its length lies.
//!
//! The tool reads the saved `.kicad_pcb` only. Copper zones are not followed.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{
    provenance, saved_snapshot_evidence, FROM_DERIVED, FROM_SAVED_BOARD,
};
use crate::tools::{get_path, invalid_arg, response_limit, BoardAccess, ToolContext, ToolDef};
use copperpour_sexp::board::{self as sexp_board};
use copperpour_sexp::geometry::rotate_about;
use copperpour_sexp::net;
use copperpour_sexp::parser::{parse_sexp, SexpNode};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::path::Path;

const DEFAULT_SWITCH_PREFIXES: [&str; 3] = ["MX", "SW", "K"];
const DEFAULT_DIODE_PREFIXES: [&str; 1] = ["D"];
const DEFAULT_KEY_PITCH_MM: f64 = 19.05;
/// Half the side of the square around a stem that an MX switch body covers.
const CENTRE_SQUARE_HALF_MM: f64 = 7.0;
/// Neighbouring stems lie between these multiples of the key pitch: one
/// pitch, allowing for row stagger and wider keys beside 1u keys.
const NEIGHBOUR_MIN_PITCHES: f64 = 0.75;
const NEIGHBOUR_MAX_PITCHES: f64 = 1.5;
/// A local link longer than this multiple of its stems' distance is not
/// counted as a link between neighbours.
const MAX_LINK_STRETCH: f64 = 3.0;
/// The number of closest track-to-hole gaps listed.
const CLOSEST_HOLE_GAPS: usize = 5;
/// Positions this close are one point (mm).
const EPS_MM: f64 = 0.001;

// ─── Tool definition ─────────────────────────────────────────────────────────

pub(crate) fn tool() -> ToolDef {
    tool!(
        "report_key_matrix",
        "Measure a keyboard's switch matrix as routed in the saved .kicad_pcb (unsaved \
         KiCad editor changes are excluded; provenance is reported). Switches and diodes are \
         found by reference prefix, or by footprint library id when patterns are given. Nets \
         are classified by the footprints they touch, not their names: a net on 4 or more \
         switches and more switches than diodes is a switch-side backbone, one on 4 or more \
         diodes a diode-side backbone, and one on exactly one diode and one switch a per-key \
         link (two or three switches there are alternate footprints of one key); a dual-diode \
         package serving two keys is counted once. Reports per backbone \
         the copper length per layer, switches served, copper per switch, detour ratio (copper \
         length over the diagonal of the net's own bounding box) and vias. For neighbouring \
         keys (stems 0.75 to 1.5 key pitches apart) on one backbone it follows the tracks and \
         vias between their terminals and reports each backbone class's local-link length per \
         layer, with how many candidate links were recovered of those attempted. Also reports \
         matrix vias per key and each via's distance to the nearest switch stem (inside the \
         7 mm centre square, out to half a pitch, or outside the key cell), the closest \
         matrix copper to plated and unplated switch holes, and the routing convention these \
         numbers support. Copper zones are not followed.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file" },
                "switch_prefixes": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Reference prefixes of key switches; a reference matches when a digit follows the prefix (default [\"MX\", \"SW\", \"K\"]). Ignored when switch_footprints is given."
                },
                "diode_prefixes": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Reference prefixes of matrix diodes (default [\"D\"]). Ignored when diode_footprints is given."
                },
                "switch_footprints": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Footprint library id patterns that identify switches instead of reference prefixes; '*' matches any run of characters and '?' one, e.g. \"Button_Switch_Keyboard:SW_Cherry_MX_*\"."
                },
                "diode_footprints": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Footprint library id patterns that identify diodes instead of reference prefixes, e.g. \"Package_TO_SOT_SMD:SOT-23\"."
                },
                "key_pitch_mm": {
                    "type": "number",
                    "exclusiveMinimum": 0,
                    "maximum": 100,
                    "default": 19.05,
                    "description": "Key pitch in mm (default 19.05). Sets which stems are neighbours and the key cell for via distances."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 50,
                    "description": "Maximum matrix vias listed individually (default 50); counts and buckets always cover every via."
                }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_report_key_matrix(args, ctx).await }
    )
    .with_board_access(BoardAccess::SavedSnapshot)
}

// ─── Options ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum PartRule {
    Prefixes(Vec<String>),
    Footprints(Vec<String>),
}

impl PartRule {
    fn matches(&self, reference: &str, lib_id: &str) -> bool {
        match self {
            Self::Prefixes(prefixes) => prefixes.iter().any(|prefix| {
                reference
                    .strip_prefix(prefix.as_str())
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(|c| c.is_ascii_digit())
            }),
            Self::Footprints(patterns) => patterns.iter().any(|p| glob_matches(p, lib_id)),
        }
    }

    fn describe(&self) -> Value {
        match self {
            Self::Prefixes(values) => json!({ "by": "reference_prefix", "values": values }),
            Self::Footprints(values) => json!({ "by": "footprint_pattern", "values": values }),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MatrixOptions {
    switches: PartRule,
    diodes: PartRule,
    key_pitch_mm: f64,
}

impl Default for MatrixOptions {
    fn default() -> Self {
        Self {
            switches: PartRule::Prefixes(DEFAULT_SWITCH_PREFIXES.map(str::to_string).to_vec()),
            diodes: PartRule::Prefixes(DEFAULT_DIODE_PREFIXES.map(str::to_string).to_vec()),
            key_pitch_mm: DEFAULT_KEY_PITCH_MM,
        }
    }
}

fn string_list(args: &Value, key: &str) -> Result<Option<Vec<String>>, CallToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => {
            let mut out = Vec::with_capacity(values.len());
            for value in values {
                match value.as_str() {
                    Some(s) if !s.is_empty() => out.push(s.to_string()),
                    _ => return Err(invalid_arg(key, "every entry must be a non-empty string")),
                }
            }
            if out.is_empty() {
                return Err(invalid_arg(key, "must name at least one entry"));
            }
            Ok(Some(out))
        }
        Some(_) => Err(invalid_arg(key, "expected an array of strings")),
    }
}

fn part_rule(
    args: &Value,
    prefixes_key: &str,
    footprints_key: &str,
    defaults: &[&str],
) -> Result<PartRule, CallToolResult> {
    let prefixes = string_list(args, prefixes_key)?;
    let footprints = string_list(args, footprints_key)?;
    Ok(match (footprints, prefixes) {
        (Some(patterns), _) => PartRule::Footprints(patterns),
        (None, Some(prefixes)) => PartRule::Prefixes(prefixes),
        (None, None) => PartRule::Prefixes(defaults.iter().map(|s| s.to_string()).collect()),
    })
}

impl MatrixOptions {
    fn from_args(args: &Value) -> Result<Self, CallToolResult> {
        let switches = part_rule(
            args,
            "switch_prefixes",
            "switch_footprints",
            &DEFAULT_SWITCH_PREFIXES,
        )?;
        let diodes = part_rule(
            args,
            "diode_prefixes",
            "diode_footprints",
            &DEFAULT_DIODE_PREFIXES,
        )?;
        let key_pitch_mm = match args.get("key_pitch_mm") {
            None | Some(Value::Null) => DEFAULT_KEY_PITCH_MM,
            Some(value) => match value.as_f64() {
                Some(pitch) if pitch > 0.0 && pitch <= 100.0 => pitch,
                _ => {
                    return Err(invalid_arg(
                        "key_pitch_mm",
                        "must be a number greater than 0 and at most 100",
                    ))
                }
            },
        };
        Ok(Self {
            switches,
            diodes,
            key_pitch_mm,
        })
    }
}

/// `*` matches any run of characters (including none), `?` exactly one.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ─── Handler ─────────────────────────────────────────────────────────────────

async fn handle_report_key_matrix(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let options = match MatrixOptions::from_args(args) {
        Ok(options) => options,
        Err(refusal) => return Ok(refusal),
    };
    let limit = match response_limit(args, 50) {
        Ok(limit) => limit,
        Err(refusal) => return Ok(refusal),
    };
    let content = match tokio::fs::read_to_string(&board_path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::file_not_found(&board_path),
                format!("Board file not found: {}", board_path.display()),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    let mut body = match measure_board_source(&content, &options, limit) {
        Ok(body) => body,
        Err(reason) => return Ok(malformed(&board_path, reason)),
    };
    provenance(
        &mut body,
        json!({ "board": FROM_SAVED_BOARD, "convention": FROM_DERIVED }),
        saved_snapshot_evidence(ctx, &board_path),
    );
    Ok(CallToolResult::json(&body))
}

fn malformed(board_path: &Path, reason: String) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::MalformedFile {
            path: board_path.display().to_string(),
            reason: reason.clone(),
        },
        format!(
            "Cannot measure the key matrix of {}: {reason}",
            board_path.display()
        ),
    )
}

/// Parse a `.kicad_pcb` source and measure its matrix. The error is the
/// reason the source is not a readable board.
pub(crate) fn measure_board_source(
    content: &str,
    options: &MatrixOptions,
    limit: usize,
) -> Result<Value, String> {
    let tree = parse_sexp(content).map_err(|e| format!("not a readable S-expression: {e}"))?;
    if tree.head() != Some("kicad_pcb") {
        return Err("the file is not a kicad_pcb document".to_string());
    }
    let board = Board::read(&tree, options);
    Ok(Analysis::run(&board, options).to_json(&board, options, limit))
}

// ─── Board model ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Switch,
    Diode,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StemSource {
    CentreHole,
    FootprintOrigin,
}

#[derive(Debug, Clone)]
struct Footprint {
    reference: String,
    lib_id: String,
    rotation: f64,
    kind: PartKind,
    stem: (f64, f64),
    stem_source: StemSource,
    pads: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PadShape {
    Circle,
    Oval,
    Rect,
}

#[derive(Debug, Clone)]
struct Pad {
    footprint: usize,
    /// The pad number; empty for unnumbered pads (paste, thermal vias).
    number: String,
    /// The schematic pin name and electrical type pcbnew copies onto the pad
    /// (`pinfunction`, `pintype`), when the file carries them.
    pin_function: Option<String>,
    pin_type: Option<String>,
    net: Option<String>,
    at: (f64, f64),
    rotation: f64,
    size: (f64, f64),
    shape: PadShape,
    all_copper: bool,
    layers: Vec<String>,
    /// Drill size (x, y) in mm; x == y for a round hole.
    drill: Option<(f64, f64)>,
    plated: bool,
}

impl Pad {
    fn on_layer(&self, layer: &str) -> bool {
        self.all_copper
            || self
                .layers
                .iter()
                .any(|l| l == layer || (l == "F&B.Cu" && (layer == "F.Cu" || layer == "B.Cu")))
    }

    fn contains(&self, p: (f64, f64), slack: f64) -> bool {
        let (lx, ly) = rotate_about(p.0 - self.at.0, p.1 - self.at.1, 0.0, 0.0, -self.rotation);
        let (hw, hh) = (self.size.0 / 2.0 + slack, self.size.1 / 2.0 + slack);
        match self.shape {
            PadShape::Circle => lx.hypot(ly) <= hw.max(hh),
            PadShape::Rect => lx.abs() <= hw && ly.abs() <= hh,
            PadShape::Oval => {
                let (a, b) = stadium_axis((0.0, 0.0), self.size, 0.0);
                point_segment_distance((lx, ly), a, b) <= hw.min(hh)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Track {
    a: (f64, f64),
    b: (f64, f64),
    /// Arc midpoint when the track is an arc.
    mid: Option<(f64, f64)>,
    width: f64,
    layer: String,
    net: Option<String>,
    length: f64,
}

impl Track {
    /// Straight pieces covering the track: the segment itself, or chords of
    /// an arc.
    fn pieces(&self) -> Vec<((f64, f64), (f64, f64))> {
        match self.mid {
            None => vec![(self.a, self.b)],
            Some(mid) => {
                let points = arc_polyline(self.a, mid, self.b, 16);
                points.windows(2).map(|w| (w[0], w[1])).collect()
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Via {
    at: (f64, f64),
    size: f64,
    layers: Vec<String>,
    net: Option<String>,
}

#[derive(Debug, Default)]
struct Coverage {
    footprints: usize,
    footprints_skipped: usize,
    pads_skipped: usize,
    segments: usize,
    segments_skipped: usize,
    arcs: usize,
    arcs_skipped: usize,
    vias: usize,
    vias_skipped: usize,
    copper_layers: Vec<String>,
}

struct Board {
    footprints: Vec<Footprint>,
    pads: Vec<Pad>,
    tracks: Vec<Track>,
    vias: Vec<Via>,
    coverage: Coverage,
}

fn top_level_net_table(tree: &SexpNode) -> HashMap<String, String> {
    tree.find_all("net")
        .into_iter()
        .filter_map(|n| Some((net::net_id(n)?.to_string(), net::net_name(n)?.to_string())))
        .collect()
}

/// The item's net name in either file format; `None` is unconnected.
fn resolve_net(item: &SexpNode, table: &HashMap<String, String>) -> Option<String> {
    let node = item.find("net")?;
    if let Some(name) = net::net_name(node) {
        return (!name.is_empty()).then(|| name.to_string());
    }
    let id = net::net_id(node)?;
    if id == "0" {
        return None;
    }
    match table.get(id) {
        Some(name) if !name.is_empty() => Some(name.clone()),
        Some(_) => None,
        None => Some(id.to_string()),
    }
}

fn pair(node: &SexpNode, tag: &str) -> Option<(f64, f64)> {
    let n = node.find(tag)?;
    let (x, y) = (n.get_f64(1)?, n.get_f64(2)?);
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

fn copper_layer_order(tree: &SexpNode) -> Vec<String> {
    let mut layers: Vec<(i64, String)> = tree
        .find("layers")
        .and_then(SexpNode::children)
        .unwrap_or(&[])
        .iter()
        .filter_map(|l| {
            let name = l.get(1)?.as_str()?;
            if !name.ends_with(".Cu") {
                return None;
            }
            Some((l.get(0)?.as_str()?.parse().ok()?, name.to_string()))
        })
        .collect();
    // KiCad 10 numbers F.Cu 0, B.Cu 2 and inner layers 4, 6, …; F.Cu first,
    // inner layers in order, B.Cu last is the physical order in both formats.
    layers.sort_by_key(|(id, name)| match name.as_str() {
        "F.Cu" => (0, 0),
        "B.Cu" => (2, 0),
        _ => (1, *id),
    });
    let names: Vec<String> = layers.into_iter().map(|(_, n)| n).collect();
    if names.is_empty() {
        vec!["F.Cu".to_string(), "B.Cu".to_string()]
    } else {
        names
    }
}

impl Board {
    fn read(tree: &SexpNode, options: &MatrixOptions) -> Self {
        let table = top_level_net_table(tree);
        let mut coverage = Coverage {
            copper_layers: copper_layer_order(tree),
            ..Coverage::default()
        };
        let mut footprints = Vec::new();
        let mut pads = Vec::new();
        for fp in sexp_board::footprints(tree) {
            let root = fp.find("at").and_then(|at| {
                let (x, y) = (at.get_f64(1)?, at.get_f64(2)?);
                let rot = at.get_f64(3).unwrap_or(0.0);
                (x.is_finite() && y.is_finite() && rot.is_finite()).then_some((x, y, rot))
            });
            let reference = sexp_board::footprint_reference(fp);
            let (Some((fx, fy, rot)), Some(reference)) = (root, reference) else {
                coverage.footprints_skipped += 1;
                continue;
            };
            coverage.footprints += 1;
            let lib_id = fp.get(1).and_then(SexpNode::as_str).unwrap_or("");
            let kind = if options.switches.matches(&reference, lib_id) {
                PartKind::Switch
            } else if options.diodes.matches(&reference, lib_id) {
                PartKind::Diode
            } else {
                PartKind::Other
            };
            let index = footprints.len();
            let mut own = Vec::new();
            for pad in fp.find_all("pad") {
                match read_pad(pad, index, (fx, fy, rot), &table) {
                    Some(p) => {
                        own.push(pads.len());
                        pads.push(p);
                    }
                    None => coverage.pads_skipped += 1,
                }
            }
            // The stem is the footprint's largest unplated hole (the switch's
            // centre post); without one, the footprint origin.
            let centre = own
                .iter()
                .map(|&i| &pads[i])
                .filter(|p| !p.plated && p.drill.is_some())
                .max_by(|a, b| {
                    let da = a.drill.map_or(0.0, |d| d.0.max(d.1));
                    let db = b.drill.map_or(0.0, |d| d.0.max(d.1));
                    da.partial_cmp(&db).unwrap_or(Ordering::Equal)
                })
                .map(|p| p.at);
            let (stem, stem_source) = match centre {
                Some(at) if kind == PartKind::Switch => (at, StemSource::CentreHole),
                _ => ((fx, fy), StemSource::FootprintOrigin),
            };
            footprints.push(Footprint {
                reference,
                lib_id: lib_id.to_string(),
                rotation: rot,
                kind,
                stem,
                stem_source,
                pads: own,
            });
        }

        let segment_scan = sexp_board::tracks(tree);
        coverage.segments = segment_scan.items.len();
        coverage.segments_skipped = segment_scan.skipped;
        let mut tracks: Vec<Track> = segment_scan
            .items
            .into_iter()
            .map(|t| Track {
                a: (t.x1, t.y1),
                b: (t.x2, t.y2),
                mid: None,
                width: t.width,
                length: (t.x2 - t.x1).hypot(t.y2 - t.y1),
                layer: t.layer,
                net: t.net,
            })
            .collect();
        for arc in tree.find_all("arc") {
            let parsed = (|| {
                let a = pair(arc, "start")?;
                let mid = pair(arc, "mid")?;
                let b = pair(arc, "end")?;
                let width = arc
                    .find_f64("width")
                    .filter(|w| w.is_finite() && *w > 0.0)?;
                let layer = arc.find_str("layer")?.to_string();
                Some(Track {
                    a,
                    b,
                    mid: Some(mid),
                    width,
                    length: arc_length(a, mid, b),
                    layer,
                    net: resolve_net(arc, &table),
                })
            })();
            match parsed {
                Some(track) => {
                    coverage.arcs += 1;
                    tracks.push(track);
                }
                None => coverage.arcs_skipped += 1,
            }
        }

        let via_scan = sexp_board::vias(tree);
        coverage.vias = via_scan.items.len();
        coverage.vias_skipped = via_scan.skipped;
        let vias = via_scan
            .items
            .into_iter()
            .map(|v| Via {
                at: (v.x, v.y),
                size: v.size,
                layers: v.layers,
                net: v.net,
            })
            .collect();

        Board {
            footprints,
            pads,
            tracks,
            vias,
            coverage,
        }
    }

    /// Every copper layer a via joins, from its two end layers.
    fn via_span(&self, via: &Via) -> Vec<String> {
        let order = &self.coverage.copper_layers;
        let positions: Vec<usize> = via
            .layers
            .iter()
            .filter_map(|l| order.iter().position(|o| o == l))
            .collect();
        match (positions.iter().min(), positions.iter().max()) {
            (Some(&lo), Some(&hi)) => order[lo..=hi].to_vec(),
            _ => via.layers.clone(),
        }
    }
}

fn read_pad(
    pad: &SexpNode,
    footprint: usize,
    (fx, fy, frot): (f64, f64, f64),
    table: &HashMap<String, String>,
) -> Option<Pad> {
    let pad_type = pad.get(2)?.as_str()?;
    let shape = match pad.get(3)?.as_str()? {
        "circle" => PadShape::Circle,
        "oval" => PadShape::Oval,
        _ => PadShape::Rect,
    };
    let at_node = pad.find("at")?;
    let (lx, ly) = (at_node.get_f64(1)?, at_node.get_f64(2)?);
    if !(lx.is_finite() && ly.is_finite()) {
        return None;
    }
    // The file stores a pad's absolute orientation; absent means 0.
    let rotation = at_node.get_f64(3).unwrap_or(0.0);
    let at = rotate_about(lx, ly, fx, fy, frot);
    let size = pair(pad, "size")?;
    let layer_names: Vec<String> = pad
        .find("layers")
        .and_then(SexpNode::children)
        .unwrap_or(&[])
        .iter()
        .skip(1)
        .filter_map(SexpNode::as_str)
        .map(str::to_string)
        .collect();
    let drill = pad.find("drill").and_then(|d| {
        let values: Vec<f64> = d
            .children()?
            .iter()
            .skip(1)
            .filter_map(|c| c.as_str()?.parse::<f64>().ok())
            .collect();
        match values.as_slice() {
            [] => None,
            [x] => Some((*x, *x)),
            [x, y, ..] => Some((*x, *y)),
        }
    });
    let text = |tag: &str| {
        pad.find_str(tag)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Some(Pad {
        footprint,
        number: pad
            .get(1)
            .and_then(SexpNode::as_str)
            .unwrap_or("")
            .to_string(),
        pin_function: text("pinfunction"),
        pin_type: text("pintype"),
        net: resolve_net(pad, table),
        at,
        rotation,
        size,
        shape,
        all_copper: layer_names.iter().any(|l| l == "*.Cu"),
        layers: layer_names,
        drill: drill.filter(|d| d.0 > 0.0),
        plated: pad_type == "thru_hole",
    })
}

// ─── Geometry ────────────────────────────────────────────────────────────────

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Parameter of the projection of `p` onto `a`–`b`, clamped to 0..1.
fn projection(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return 0.0;
    }
    (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
}

fn point_segment_distance(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let t = projection(p, a, b);
    dist(p, (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)))
}

fn segments_intersect(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    let cross = |o: (f64, f64), p: (f64, f64), q: (f64, f64)| {
        (p.0 - o.0) * (q.1 - o.1) - (p.1 - o.1) * (q.0 - o.0)
    };
    let (d1, d2) = (cross(c, d, a), cross(c, d, b));
    let (d3, d4) = (cross(a, b, c), cross(a, b, d));
    ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
}

fn segment_segment_distance(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    if segments_intersect(a, b, c, d) {
        return 0.0;
    }
    point_segment_distance(a, c, d)
        .min(point_segment_distance(b, c, d))
        .min(point_segment_distance(c, a, b))
        .min(point_segment_distance(d, a, b))
}

/// The centre line of a stadium (oval hole or pad) of `size` at `at`
/// rotated by `rotation`; a point for a circle.
fn stadium_axis(at: (f64, f64), size: (f64, f64), rotation: f64) -> ((f64, f64), (f64, f64)) {
    let (w, h) = size;
    let half = (w - h).abs() / 2.0;
    let (dx, dy) = if w >= h { (half, 0.0) } else { (0.0, half) };
    (
        rotate_about(-dx, -dy, at.0, at.1, rotation),
        rotate_about(dx, dy, at.0, at.1, rotation),
    )
}

fn circle_through(a: (f64, f64), m: (f64, f64), b: (f64, f64)) -> Option<((f64, f64), f64)> {
    let d = 2.0 * (a.0 * (m.1 - b.1) + m.0 * (b.1 - a.1) + b.0 * (a.1 - m.1));
    if d.abs() < 1e-12 {
        return None;
    }
    let sq = |p: (f64, f64)| p.0 * p.0 + p.1 * p.1;
    let ux = (sq(a) * (m.1 - b.1) + sq(m) * (b.1 - a.1) + sq(b) * (a.1 - m.1)) / d;
    let uy = (sq(a) * (b.0 - m.0) + sq(m) * (a.0 - b.0) + sq(b) * (m.0 - a.0)) / d;
    Some(((ux, uy), dist((ux, uy), a)))
}

/// Swept angle (radians, signed) from `a` through `m` to `b` about `c`.
fn arc_sweep(c: (f64, f64), a: (f64, f64), m: (f64, f64), b: (f64, f64)) -> f64 {
    let ang = |p: (f64, f64)| (p.1 - c.1).atan2(p.0 - c.0);
    let tau = std::f64::consts::TAU;
    let (aa, am, ab) = (ang(a), ang(m), ang(b));
    let ccw = |from: f64, to: f64| (to - from).rem_euclid(tau);
    if ccw(aa, am) <= ccw(aa, ab) {
        ccw(aa, ab)
    } else {
        -ccw(ab, aa)
    }
}

fn arc_length(a: (f64, f64), m: (f64, f64), b: (f64, f64)) -> f64 {
    match circle_through(a, m, b) {
        Some((c, r)) => r * arc_sweep(c, a, m, b).abs(),
        None => dist(a, b),
    }
}

fn arc_polyline(a: (f64, f64), m: (f64, f64), b: (f64, f64), pieces: usize) -> Vec<(f64, f64)> {
    let Some((c, r)) = circle_through(a, m, b) else {
        return vec![a, b];
    };
    let start = (a.1 - c.1).atan2(a.0 - c.0);
    let sweep = arc_sweep(c, a, m, b);
    let mut points: Vec<(f64, f64)> = (0..=pieces)
        .map(|i| {
            let t = start + sweep * i as f64 / pieces as f64;
            (c.0 + r * t.cos(), c.1 + r * t.sin())
        })
        .collect();
    points[0] = a;
    points[pieces] = b;
    points
}

fn round_to(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

fn mm(value: f64) -> Value {
    json!(round_to(value, 4))
}

fn share(value: f64) -> Value {
    json!(round_to(value, 4))
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

fn layer_map(lengths: &BTreeMap<String, f64>) -> Value {
    Value::Object(
        lengths
            .iter()
            .map(|(layer, len)| (layer.clone(), mm(*len)))
            .collect::<Map<_, _>>(),
    )
}

fn share_map(lengths: &BTreeMap<String, f64>) -> Value {
    let total: f64 = lengths.values().sum();
    if total <= 0.0 {
        return json!({});
    }
    Value::Object(
        lengths
            .iter()
            .map(|(layer, len)| (layer.clone(), share(len / total)))
            .collect::<Map<_, _>>(),
    )
}

fn dominant(lengths: &BTreeMap<String, f64>) -> Option<(String, f64)> {
    let total: f64 = lengths.values().sum();
    if total <= 0.0 {
        return None;
    }
    lengths
        .iter()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(Ordering::Equal))
        .map(|(layer, len)| (layer.clone(), len / total))
}

// ─── Classification ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NetClass {
    SwitchSide,
    DiodeSide,
    KeyLink,
}

impl NetClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::SwitchSide => "switch_side",
            Self::DiodeSide => "diode_side",
            Self::KeyLink => "key_link",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct NetParts {
    switches: BTreeSet<usize>,
    diodes: BTreeSet<usize>,
}

#[derive(Debug, Clone)]
struct Backbone {
    net: String,
    class: NetClass,
    /// Switch footprint index → this net's terminal pads for that switch.
    terminals: BTreeMap<usize, Vec<usize>>,
    diodes: BTreeSet<usize>,
}

// ─── Copper graph and local links ────────────────────────────────────────────

struct UnionFind(Vec<usize>);

impl UnionFind {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, x: usize) -> usize {
        let mut root = x;
        while self.0[root] != root {
            root = self.0[root];
        }
        let mut cur = x;
        while self.0[cur] != root {
            let next = self.0[cur];
            self.0[cur] = root;
            cur = next;
        }
        root
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.0[ra] = rb;
        }
    }
}

struct Edge {
    to: usize,
    length: f64,
    layer: usize,
}

/// One net's copper as a graph: nodes are joined points (track ends, vias,
/// pads), edges are track pieces between them.
struct NetGraph {
    adjacency: Vec<Vec<Edge>>,
    node_of_pad: HashMap<usize, usize>,
    via_count_at: Vec<usize>,
    layers: Vec<String>,
    /// A board position of each node: the first joined point that formed it.
    positions: Vec<(f64, f64)>,
}

#[derive(Debug, Clone)]
struct PathResult {
    length: f64,
    by_layer: BTreeMap<String, f64>,
    vias: usize,
}

impl NetGraph {
    fn build(board: &Board, net: &str) -> Self {
        let tracks: Vec<&Track> = board
            .tracks
            .iter()
            .filter(|t| t.net.as_deref() == Some(net))
            .collect();
        let vias: Vec<&Via> = board
            .vias
            .iter()
            .filter(|v| v.net.as_deref() == Some(net))
            .collect();
        let pads: Vec<usize> = (0..board.pads.len())
            .filter(|&i| board.pads[i].net.as_deref() == Some(net))
            .collect();
        let spans: Vec<Vec<String>> = vias.iter().map(|v| board.via_span(v)).collect();

        // Points: 2 per track, then vias, then pads.
        let via_base = tracks.len() * 2;
        let pad_base = via_base + vias.len();
        let mut uf = UnionFind::new(pad_base + pads.len());
        let end = |t: usize, which: usize| t * 2 + which;
        let end_pos = |t: &Track, which: usize| if which == 0 { t.a } else { t.b };
        let mut point_at: Vec<(f64, f64)> = Vec::with_capacity(pad_base + pads.len());
        for track in &tracks {
            point_at.push(track.a);
            point_at.push(track.b);
        }
        point_at.extend(vias.iter().map(|v| v.at));
        point_at.extend(pads.iter().map(|&p| board.pads[p].at));

        for (i, ti) in tracks.iter().enumerate() {
            for wi in 0..2 {
                let p = end_pos(ti, wi);
                for (j, tj) in tracks.iter().enumerate().skip(i) {
                    if tj.layer != ti.layer {
                        continue;
                    }
                    for wj in 0..2 {
                        if (i, wi) == (j, wj) {
                            continue;
                        }
                        let slack = ti.width.max(tj.width) / 2.0;
                        if dist(p, end_pos(tj, wj)) <= slack.max(EPS_MM) {
                            uf.union(end(i, wi), end(j, wj));
                        }
                    }
                }
                for (k, via) in vias.iter().enumerate() {
                    if spans[k].contains(&ti.layer) && dist(p, via.at) <= via.size / 2.0 + EPS_MM {
                        uf.union(end(i, wi), via_base + k);
                    }
                }
                for (k, &pad) in pads.iter().enumerate() {
                    let pad = &board.pads[pad];
                    if pad.on_layer(&ti.layer) && pad.contains(p, EPS_MM) {
                        uf.union(end(i, wi), pad_base + k);
                    }
                }
            }
        }
        for (k, via) in vias.iter().enumerate() {
            for (m, &pad) in pads.iter().enumerate() {
                let pad = &board.pads[pad];
                if spans[k].iter().any(|l| pad.on_layer(l)) && pad.contains(via.at, EPS_MM) {
                    uf.union(via_base + k, pad_base + m);
                }
            }
            for (m, other) in vias.iter().enumerate().skip(k + 1) {
                if dist(via.at, other.at) <= (via.size.max(other.size)) / 2.0 {
                    uf.union(via_base + k, via_base + m);
                }
            }
        }

        // Interior attachments: a track end or via landing on another
        // straight track's interior splits it there.
        let mut attachments: Vec<Vec<(f64, usize)>> = vec![Vec::new(); tracks.len()];
        for (i, ti) in tracks.iter().enumerate() {
            if ti.mid.is_some() || ti.length <= 0.0 {
                continue;
            }
            let mut add = |p: (f64, f64), point: usize, slack: f64| {
                let t = projection(p, ti.a, ti.b);
                let interior = t * ti.length > EPS_MM && (1.0 - t) * ti.length > EPS_MM;
                if interior && point_segment_distance(p, ti.a, ti.b) <= slack {
                    attachments[i].push((t, point));
                }
            };
            for (j, tj) in tracks.iter().enumerate() {
                if j == i || tj.layer != ti.layer {
                    continue;
                }
                for wj in 0..2 {
                    add(end_pos(tj, wj), end(j, wj), (ti.width / 2.0).max(EPS_MM));
                }
            }
            for (k, via) in vias.iter().enumerate() {
                if spans[k].contains(&ti.layer) {
                    add(via.at, via_base + k, via.size / 2.0);
                }
            }
        }

        let mut roots: HashMap<usize, usize> = HashMap::new();
        let mut positions: Vec<(f64, f64)> = Vec::new();
        let mut node_of = |uf: &mut UnionFind, point: usize| {
            let root = uf.find(point);
            let next = roots.len();
            let node = *roots.entry(root).or_insert(next);
            if node == positions.len() {
                positions.push(point_at[point]);
            }
            node
        };
        let mut layers: Vec<String> = Vec::new();
        let mut layer_index = |name: &str| match layers.iter().position(|l| l == name) {
            Some(i) => i,
            None => {
                layers.push(name.to_string());
                layers.len() - 1
            }
        };
        let mut edges: Vec<(usize, usize, f64, usize)> = Vec::new();
        for (i, track) in tracks.iter().enumerate() {
            let layer = layer_index(&track.layer);
            let mut stops = vec![(0.0, end(i, 0))];
            stops.extend(attachments[i].iter().copied());
            stops.push((1.0, end(i, 1)));
            stops.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
            for w in stops.windows(2) {
                let (from, to) = (node_of(&mut uf, w[0].1), node_of(&mut uf, w[1].1));
                let length = (w[1].0 - w[0].0) * track.length;
                if from != to {
                    edges.push((from, to, length, layer));
                }
            }
        }
        let mut node_of_pad = HashMap::new();
        for (k, &pad) in pads.iter().enumerate() {
            node_of_pad.insert(pad, node_of(&mut uf, pad_base + k));
        }
        let via_nodes: Vec<usize> = (0..vias.len())
            .map(|k| node_of(&mut uf, via_base + k))
            .collect();
        let node_count = roots.len();
        let mut adjacency: Vec<Vec<Edge>> = (0..node_count).map(|_| Vec::new()).collect();
        for (from, to, length, layer) in edges {
            adjacency[from].push(Edge { to, length, layer });
            adjacency[to].push(Edge {
                to: from,
                length,
                layer,
            });
        }
        let mut via_count_at = vec![0usize; node_count];
        for node in via_nodes {
            via_count_at[node] += 1;
        }
        NetGraph {
            adjacency,
            node_of_pad,
            via_count_at,
            layers,
            positions,
        }
    }

    /// Shortest copper path from any of `from` pads to any of `to` pads that
    /// does not pass through a `blocked` node.
    fn shortest(
        &self,
        from: &[usize],
        to: &[usize],
        blocked: &BTreeSet<usize>,
    ) -> Option<PathResult> {
        #[derive(PartialEq)]
        struct Item(f64, usize);
        impl Eq for Item {}
        impl Ord for Item {
            fn cmp(&self, other: &Self) -> Ordering {
                other.0.partial_cmp(&self.0).unwrap_or(Ordering::Equal)
            }
        }
        impl PartialOrd for Item {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        let sources: BTreeSet<usize> = from
            .iter()
            .filter_map(|p| self.node_of_pad.get(p).copied())
            .collect();
        let targets: BTreeSet<usize> = to
            .iter()
            .filter_map(|p| self.node_of_pad.get(p).copied())
            .collect();
        if sources.is_empty() || targets.is_empty() {
            return None;
        }
        let n = self.adjacency.len();
        let mut best = vec![f64::INFINITY; n];
        let mut previous: Vec<Option<(usize, f64, usize)>> = vec![None; n];
        let mut heap = BinaryHeap::new();
        for &s in &sources {
            best[s] = 0.0;
            heap.push(Item(0.0, s));
        }
        let mut reached = None;
        while let Some(Item(cost, node)) = heap.pop() {
            if cost > best[node] {
                continue;
            }
            if targets.contains(&node) {
                reached = Some(node);
                break;
            }
            if blocked.contains(&node) && !sources.contains(&node) {
                continue;
            }
            for edge in &self.adjacency[node] {
                let next = cost + edge.length;
                if next < best[edge.to] {
                    best[edge.to] = next;
                    previous[edge.to] = Some((node, edge.length, edge.layer));
                    heap.push(Item(next, edge.to));
                }
            }
        }
        let target = reached?;
        let mut by_layer = BTreeMap::new();
        let mut vias = self.via_count_at[target];
        let mut node = target;
        while let Some((prev, length, layer)) = previous[node] {
            *by_layer.entry(self.layers[layer].clone()).or_insert(0.0) += length;
            node = prev;
            vias += self.via_count_at[node];
        }
        Some(PathResult {
            length: best[target],
            by_layer,
            vias,
        })
    }
}

#[derive(Debug, Default)]
struct LocalLinks {
    attempted: usize,
    recovered: usize,
    no_copper_path: usize,
    through_other_key: usize,
    path_too_long: usize,
    shared_terminal: usize,
    copper_mm: f64,
    by_layer: BTreeMap<String, f64>,
    vias: usize,
    horizontal: usize,
    vertical: usize,
}

impl LocalLinks {
    fn axis(&self) -> Option<&'static str> {
        if self.recovered == 0 {
            return None;
        }
        let vertical = self.vertical as f64 / self.recovered as f64;
        Some(if vertical >= 0.75 {
            "vertical"
        } else if vertical <= 0.25 {
            "horizontal"
        } else {
            "mixed"
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "attempted": self.attempted,
            "recovered": self.recovered,
            "not_recovered": {
                "no_copper_path": self.no_copper_path,
                "through_other_key": self.through_other_key,
                "path_too_long": self.path_too_long,
            },
            "skipped_shared_terminal": self.shared_terminal,
            "copper_mm": mm(self.copper_mm),
            "copper_by_layer_mm": layer_map(&self.by_layer),
            "layer_share": share_map(&self.by_layer),
            "vias_traversed": self.vias,
            "recovered_orientation": {
                "horizontal": self.horizontal,
                "vertical": self.vertical,
            },
            "axis": self.axis(),
        })
    }
}

// ─── Analysis ────────────────────────────────────────────────────────────────

struct BackboneStats {
    copper_by_layer: BTreeMap<String, f64>,
    copper_mm: f64,
    switches_served: usize,
    /// Distinct key positions among the switches served: alternate
    /// footprints on one per-key link count once.
    key_positions: usize,
    diagonal_mm: Option<f64>,
    via_count: usize,
}

impl BackboneStats {
    fn per_switch(&self) -> Option<f64> {
        (self.switches_served > 0).then(|| self.copper_mm / self.switches_served as f64)
    }
    fn per_key_position(&self) -> Option<f64> {
        (self.key_positions > 0).then(|| self.copper_mm / self.key_positions as f64)
    }
    fn detour(&self) -> Option<f64> {
        self.diagonal_mm
            .filter(|d| *d > EPS_MM)
            .map(|d| self.copper_mm / d)
    }
}

struct MatrixVia {
    via: usize,
    class: NetClass,
    nearest_switch: Option<(usize, f64, f64)>,
}

struct HoleGap {
    gap_mm: f64,
    plated: bool,
    net: String,
    layer: String,
    reference: String,
    hole_diameter_mm: f64,
    at: (f64, f64),
}

struct Analysis {
    switch_count: usize,
    diode_count: usize,
    matrix_switches: BTreeSet<usize>,
    backbones: Vec<(Backbone, BackboneStats)>,
    key_links: Vec<(String, Vec<usize>, usize)>,
    multi_key_diodes: usize,
    unclassified_switch_nets: usize,
    local: BTreeMap<NetClass, LocalLinks>,
    vias: Vec<MatrixVia>,
    holes: HoleClearance,
}

fn net_copper(board: &Board, net: &str) -> (BTreeMap<String, f64>, f64, Option<f64>, usize) {
    let mut by_layer = BTreeMap::new();
    let mut total = 0.0;
    let mut bbox: Option<(f64, f64, f64, f64)> = None;
    for track in board
        .tracks
        .iter()
        .filter(|t| t.net.as_deref() == Some(net))
    {
        *by_layer.entry(track.layer.clone()).or_insert(0.0) += track.length;
        total += track.length;
        for (a, b) in track.pieces() {
            for p in [a, b] {
                bbox = Some(match bbox {
                    None => (p.0, p.1, p.0, p.1),
                    Some((x0, y0, x1, y1)) => (x0.min(p.0), y0.min(p.1), x1.max(p.0), y1.max(p.1)),
                });
            }
        }
    }
    let vias = board
        .vias
        .iter()
        .filter(|v| v.net.as_deref() == Some(net))
        .count();
    let diagonal = bbox.map(|(x0, y0, x1, y1)| (x1 - x0).hypot(y1 - y0));
    (by_layer, total, diagonal, vias)
}

/// The switches and diodes each net touches.
fn net_parts(board: &Board) -> BTreeMap<String, NetParts> {
    let mut nets: BTreeMap<String, NetParts> = BTreeMap::new();
    for pad in &board.pads {
        let Some(net) = &pad.net else { continue };
        let parts = nets.entry(net.clone()).or_default();
        match board.footprints[pad.footprint].kind {
            PartKind::Switch => {
                parts.switches.insert(pad.footprint);
            }
            PartKind::Diode => {
                parts.diodes.insert(pad.footprint);
            }
            PartKind::Other => {}
        }
    }
    nets
}

/// Classify nets by the footprints they touch, never by name.
fn classify(nets: &BTreeMap<String, NetParts>) -> BTreeMap<&str, NetClass> {
    let mut classes: BTreeMap<&str, NetClass> = BTreeMap::new();
    for (net, parts) in nets {
        let (s, d) = (parts.switches.len(), parts.diodes.len());
        let class = if s >= 4 && s > d {
            Some(NetClass::SwitchSide)
        } else if d >= 4 {
            Some(NetClass::DiodeSide)
        } else if d == 1 && (1..=3).contains(&s) {
            // One key position; two or three switches are alternate
            // footprints of a multi-layout board.
            Some(NetClass::KeyLink)
        } else {
            None
        };
        if let Some(class) = class {
            classes.insert(net.as_str(), class);
        }
    }
    classes
}

impl Analysis {
    fn run(board: &Board, options: &MatrixOptions) -> Self {
        let switch_count = board
            .footprints
            .iter()
            .filter(|f| f.kind == PartKind::Switch)
            .count();
        let diode_count = board
            .footprints
            .iter()
            .filter(|f| f.kind == PartKind::Diode)
            .count();

        let nets = net_parts(board);
        let classes = classify(&nets);
        let unclassified_switch_nets = nets
            .iter()
            .filter(|(net, parts)| {
                !parts.switches.is_empty() && !classes.contains_key(net.as_str())
            })
            .count();

        // Key links: (net, switches, diode). A diode on several links is a
        // package serving several keys.
        let key_links: Vec<(String, Vec<usize>, usize)> = classes
            .iter()
            .filter(|(_, c)| **c == NetClass::KeyLink)
            .filter_map(|(net, _)| {
                let parts = &nets[*net];
                Some((
                    net.to_string(),
                    parts.switches.iter().copied().collect(),
                    *parts.diodes.iter().next()?,
                ))
            })
            .collect();
        let mut switches_of_diode: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        let mut links_of_diode: BTreeMap<usize, usize> = BTreeMap::new();
        for (_, switches, diode) in &key_links {
            switches_of_diode
                .entry(*diode)
                .or_default()
                .extend(switches);
            *links_of_diode.entry(*diode).or_insert(0) += 1;
        }
        let multi_key_diodes = links_of_diode.values().filter(|&&n| n > 1).count();
        let position_of: HashMap<usize, usize> = key_links
            .iter()
            .enumerate()
            .flat_map(|(i, (_, switches, _))| switches.iter().map(move |&s| (s, i)))
            .collect();

        let pads_of = |fp: usize, net: &str| -> Vec<usize> {
            board.footprints[fp]
                .pads
                .iter()
                .copied()
                .filter(|&p| board.pads[p].net.as_deref() == Some(net))
                .collect()
        };

        let mut backbones = Vec::new();
        for (net, class) in &classes {
            let parts = &nets[*net];
            let mut terminals: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
            match class {
                NetClass::SwitchSide => {
                    for &s in &parts.switches {
                        terminals.insert(s, pads_of(s, net));
                    }
                }
                NetClass::DiodeSide => {
                    for &d in &parts.diodes {
                        for &s in switches_of_diode.get(&d).into_iter().flatten() {
                            terminals.entry(s).or_default().extend(pads_of(d, net));
                        }
                    }
                }
                NetClass::KeyLink => continue,
            }
            let (copper_by_layer, copper_mm, diagonal_mm, via_count) = net_copper(board, net);
            let stats = BackboneStats {
                copper_by_layer,
                copper_mm,
                switches_served: terminals.len(),
                key_positions: terminals
                    .keys()
                    .map(|s| position_of.get(s).copied().unwrap_or(key_links.len() + s))
                    .collect::<BTreeSet<_>>()
                    .len(),
                diagonal_mm,
                via_count,
            };
            backbones.push((
                Backbone {
                    net: net.to_string(),
                    class: *class,
                    terminals,
                    diodes: parts.diodes.clone(),
                },
                stats,
            ));
        }

        let mut matrix_switches: BTreeSet<usize> = BTreeSet::new();
        for (backbone, _) in &backbones {
            if backbone.class == NetClass::SwitchSide {
                matrix_switches.extend(backbone.terminals.keys());
            }
        }
        matrix_switches.extend(key_links.iter().flat_map(|(_, s, _)| s.iter().copied()));

        let local = local_links(board, options, &backbones);
        let vias = matrix_vias(board, &classes, &matrix_switches);
        let holes = hole_clearance(board, &classes, &matrix_switches);

        Analysis {
            switch_count,
            diode_count,
            matrix_switches,
            backbones,
            key_links,
            multi_key_diodes,
            unclassified_switch_nets,
            local,
            vias,
            holes,
        }
    }
}

fn local_links(
    board: &Board,
    options: &MatrixOptions,
    backbones: &[(Backbone, BackboneStats)],
) -> BTreeMap<NetClass, LocalLinks> {
    let pitch = options.key_pitch_mm;
    let mut out: BTreeMap<NetClass, LocalLinks> = BTreeMap::new();
    out.insert(NetClass::SwitchSide, LocalLinks::default());
    out.insert(NetClass::DiodeSide, LocalLinks::default());
    for (backbone, _) in backbones {
        let links = out
            .get_mut(&backbone.class)
            .expect("backbone classes are seeded");
        let switches: Vec<usize> = backbone.terminals.keys().copied().collect();
        let mut graph: Option<NetGraph> = None;
        // Every matrix terminal on this net: switch pads and diode pads.
        let all_terminals: BTreeSet<usize> = board
            .pads
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.net.as_deref() == Some(backbone.net.as_str())
                    && matches!(
                        board.footprints[p.footprint].kind,
                        PartKind::Switch | PartKind::Diode
                    )
            })
            .map(|(i, _)| i)
            .collect();
        for (i, &s1) in switches.iter().enumerate() {
            for &s2 in &switches[i + 1..] {
                let (a, b) = (board.footprints[s1].stem, board.footprints[s2].stem);
                let d = dist(a, b);
                if d < NEIGHBOUR_MIN_PITCHES * pitch || d > NEIGHBOUR_MAX_PITCHES * pitch {
                    continue;
                }
                let (from, to) = (&backbone.terminals[&s1], &backbone.terminals[&s2]);
                if from.iter().any(|p| to.contains(p)) {
                    links.shared_terminal += 1;
                    continue;
                }
                links.attempted += 1;
                let graph = graph.get_or_insert_with(|| NetGraph::build(board, &backbone.net));
                let blocked: BTreeSet<usize> = all_terminals
                    .iter()
                    .filter(|p| !from.contains(p) && !to.contains(p))
                    .filter_map(|p| graph.node_of_pad.get(p).copied())
                    .collect();
                match graph.shortest(from, to, &blocked) {
                    Some(path) if path.length <= MAX_LINK_STRETCH * d => {
                        links.recovered += 1;
                        links.copper_mm += path.length;
                        links.vias += path.vias;
                        for (layer, len) in path.by_layer {
                            *links.by_layer.entry(layer).or_insert(0.0) += len;
                        }
                        if (b.1 - a.1).abs() > (b.0 - a.0).abs() {
                            links.vertical += 1;
                        } else {
                            links.horizontal += 1;
                        }
                    }
                    Some(_) => links.path_too_long += 1,
                    None => {
                        if graph.shortest(from, to, &BTreeSet::new()).is_some() {
                            links.through_other_key += 1;
                        } else {
                            links.no_copper_path += 1;
                        }
                    }
                }
            }
        }
    }
    out
}

fn matrix_vias(
    board: &Board,
    classes: &BTreeMap<&str, NetClass>,
    matrix_switches: &BTreeSet<usize>,
) -> Vec<MatrixVia> {
    board
        .vias
        .iter()
        .enumerate()
        .filter_map(|(i, via)| {
            let class = *classes.get(via.net.as_deref()?)?;
            let nearest_switch = matrix_switches
                .iter()
                .map(|&s| (s, dist(via.at, board.footprints[s].stem)))
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
                .map(|(s, _)| {
                    let fp = &board.footprints[s];
                    // The offset in the switch's own frame.
                    let (lx, ly) = rotate_about(
                        via.at.0 - fp.stem.0,
                        via.at.1 - fp.stem.1,
                        0.0,
                        0.0,
                        -fp.rotation,
                    );
                    (s, lx, ly)
                });
            Some(MatrixVia {
                via: i,
                class,
                nearest_switch,
            })
        })
        .collect()
}

/// The closest gaps from matrix copper to matrix switch holes: the smallest
/// to a plated hole of another net, the smallest to an unplated hole, and the
/// few closest overall.
#[derive(Default)]
struct HoleClearance {
    plated: Option<HoleGap>,
    unplated: Option<HoleGap>,
    closest: Vec<HoleGap>,
}

fn hole_clearance(
    board: &Board,
    classes: &BTreeMap<&str, NetClass>,
    matrix_switches: &BTreeSet<usize>,
) -> HoleClearance {
    let holes: Vec<&Pad> = matrix_switches
        .iter()
        .flat_map(|&s| board.footprints[s].pads.iter().map(|&p| &board.pads[p]))
        .filter(|p| p.drill.is_some())
        .collect();
    // (gap, track, hole) triples, materialized only for the few reported.
    let mut best_plated: Option<(f64, usize, usize)> = None;
    let mut best_unplated: Option<(f64, usize, usize)> = None;
    let mut closest: Vec<(f64, usize, usize)> = Vec::new();
    for (t, track) in board.tracks.iter().enumerate() {
        let Some(net) = track.net.as_deref() else {
            continue;
        };
        if !classes.contains_key(net) {
            continue;
        }
        let pieces = track.pieces();
        for (h, hole) in holes.iter().enumerate() {
            if hole.plated && hole.net.as_deref() == Some(net) {
                continue;
            }
            let drill = hole.drill.expect("holes have drills");
            let (h0, h1) = stadium_axis(hole.at, drill, hole.rotation);
            let radius = drill.0.min(drill.1) / 2.0;
            let gap = pieces
                .iter()
                .map(|(a, b)| segment_segment_distance(*a, *b, h0, h1))
                .fold(f64::INFINITY, f64::min)
                - radius
                - track.width / 2.0;
            let best = if hole.plated {
                &mut best_plated
            } else {
                &mut best_unplated
            };
            if best.is_none_or(|(g, _, _)| gap < g) {
                *best = Some((gap, t, h));
            }
            if closest.len() < CLOSEST_HOLE_GAPS || gap < closest[closest.len() - 1].0 {
                let at = closest.partition_point(|(g, _, _)| *g <= gap);
                closest.insert(at, (gap, t, h));
                closest.truncate(CLOSEST_HOLE_GAPS);
            }
        }
    }
    let gap = |(gap_mm, t, h): (f64, usize, usize)| {
        let (track, hole) = (&board.tracks[t], holes[h]);
        let drill = hole.drill.expect("holes have drills");
        HoleGap {
            gap_mm,
            plated: hole.plated,
            net: track.net.clone().unwrap_or_default(),
            layer: track.layer.clone(),
            reference: board.footprints[hole.footprint].reference.clone(),
            hole_diameter_mm: drill.0.max(drill.1),
            at: hole.at,
        }
    };
    HoleClearance {
        plated: best_plated.map(gap),
        unplated: best_unplated.map(gap),
        closest: closest.into_iter().map(gap).collect(),
    }
}

// ─── Report ──────────────────────────────────────────────────────────────────

fn hole_gap_json(gap: &HoleGap) -> Value {
    json!({
        "gap_mm": mm(gap.gap_mm),
        "hole": if gap.plated { "plated" } else { "unplated" },
        "net": gap.net,
        "layer": gap.layer,
        "reference": gap.reference,
        "hole_diameter_mm": mm(gap.hole_diameter_mm),
        "hole_at": { "x": mm(gap.at.0), "y": mm(gap.at.1) },
    })
}

fn range_json(values: &mut [f64]) -> Value {
    let Some(med) = median(values) else {
        return Value::Null;
    };
    json!({
        "min": share(values[0]),
        "median": share(med),
        "max": share(values[values.len() - 1]),
    })
}

impl Analysis {
    fn class_totals(&self, class: NetClass) -> Value {
        let rows: Vec<&BackboneStats> = self
            .backbones
            .iter()
            .filter(|(b, _)| b.class == class)
            .map(|(_, s)| s)
            .collect();
        let mut by_layer = BTreeMap::new();
        for stats in &rows {
            for (layer, len) in &stats.copper_by_layer {
                *by_layer.entry(layer.clone()).or_insert(0.0) += len;
            }
        }
        let copper: f64 = rows.iter().map(|s| s.copper_mm).sum();
        let served: usize = rows.iter().map(|s| s.switches_served).sum();
        let positions: usize = rows.iter().map(|s| s.key_positions).sum();
        let mut per_switch: Vec<f64> = rows.iter().filter_map(|s| s.per_switch()).collect();
        let mut detour: Vec<f64> = rows.iter().filter_map(|s| s.detour()).collect();
        json!({
            "count": rows.len(),
            "copper_mm": mm(copper),
            "copper_by_layer_mm": layer_map(&by_layer),
            "whole_net_layer_share": share_map(&by_layer),
            "switches_served": served,
            "copper_per_switch_mm": (served > 0).then(|| mm(copper / served as f64)),
            "key_positions_served": positions,
            "copper_per_key_position_mm": (positions > 0).then(|| mm(copper / positions as f64)),
            "copper_per_switch_mm_by_net": range_json(&mut per_switch),
            "detour_ratio_by_net": range_json(&mut detour),
            "via_count": rows.iter().map(|s| s.via_count).sum::<usize>(),
        })
    }

    fn convention(&self) -> Value {
        let switch = &self.local[&NetClass::SwitchSide];
        let diode = &self.local[&NetClass::DiodeSide];
        let side = |links: &LocalLinks| {
            dominant(&links.by_layer).map(|(layer, s)| {
                json!({
                    "dominant_layer": layer,
                    "share": share(s),
                    "axis": links.axis(),
                    "recovered": links.recovered,
                    "attempted": links.attempted,
                })
            })
        };
        let (Some((sl, ss)), Some((dl, ds))) =
            (dominant(&switch.by_layer), dominant(&diode.by_layer))
        else {
            let reason = if self.backbones.is_empty() {
                "no switch-side or diode-side backbone was found"
            } else {
                "no local link between neighbouring keys was recovered for both backbone classes"
            };
            return json!({
                "one_direction_per_layer": Value::Null,
                "switch_side_local": side(switch),
                "diode_side_local": side(diode),
                "summary": Value::Null,
                "reason": reason,
            });
        };
        let one_per_layer = sl != dl && ss >= 0.8 && ds >= 0.8;
        let axis_word = |links: &LocalLinks| match links.axis() {
            Some("vertical") => "vertical links",
            Some("horizontal") => "horizontal links",
            _ => "links in both directions",
        };
        let whole = |class: NetClass, layer: &str| {
            let mut by_layer = BTreeMap::new();
            for (b, s) in &self.backbones {
                if b.class == class {
                    for (l, len) in &s.copper_by_layer {
                        *by_layer.entry(l.clone()).or_insert(0.0) += len;
                    }
                }
            }
            let total: f64 = by_layer.values().sum();
            if total > 0.0 {
                by_layer.get(layer).copied().unwrap_or(0.0) / total * 100.0
            } else {
                0.0
            }
        };
        let summary = format!(
            "Between neighbouring keys, switch-side backbones ({}) run {:.0}% on {} and \
             diode-side backbones ({}) run {:.0}% on {}, from {} of {} and {} of {} candidate \
             links recovered. {} Over whole nets, switch-side copper is {:.0}% on {} and \
             diode-side copper {:.0}% on {}.",
            axis_word(switch),
            ss * 100.0,
            sl,
            axis_word(diode),
            ds * 100.0,
            dl,
            switch.recovered,
            switch.attempted,
            diode.recovered,
            diode.attempted,
            if one_per_layer {
                "The switch field follows one direction per layer."
            } else if sl == dl {
                "Both classes favour the same layer, so the switch field does not keep one direction per layer."
            } else {
                "At least one class is split below 80% on its main layer, so the switch field does not clearly keep one direction per layer."
            },
            whole(NetClass::SwitchSide, &sl),
            sl,
            whole(NetClass::DiodeSide, &dl),
            dl,
        );
        json!({
            "one_direction_per_layer": one_per_layer,
            "switch_side_local": side(switch),
            "diode_side_local": side(diode),
            "summary": summary,
        })
    }

    fn to_json(&self, board: &Board, options: &MatrixOptions, limit: usize) -> Value {
        let status = if self.switch_count == 0 {
            "no_switches_matched"
        } else if self.backbones.is_empty() {
            "no_backbones_found"
        } else {
            "measured"
        };
        let pitch = options.key_pitch_mm;
        let cell_half = pitch / 2.0;

        let backbones: Vec<Value> = self
            .backbones
            .iter()
            .map(|(b, s)| {
                json!({
                    "net": b.net,
                    "class": b.class.as_str(),
                    "switches_served": s.switches_served,
                    "key_positions_served": s.key_positions,
                    "diodes": b.diodes.len(),
                    "copper_mm": mm(s.copper_mm),
                    "copper_by_layer_mm": layer_map(&s.copper_by_layer),
                    "copper_per_switch_mm": s.per_switch().map(mm),
                    "copper_per_key_position_mm": s.per_key_position().map(mm),
                    "bbox_diagonal_mm": s.diagonal_mm.map(mm),
                    "detour_ratio": s.detour().map(share),
                    "via_count": s.via_count,
                })
            })
            .collect();

        let mut key_by_layer = BTreeMap::new();
        let mut key_lengths = Vec::new();
        let mut key_vias = 0;
        for (net, _, _) in &self.key_links {
            let (by_layer, total, _, vias) = net_copper(board, net);
            for (layer, len) in by_layer {
                *key_by_layer.entry(layer).or_insert(0.0) += len;
            }
            key_lengths.push(total);
            key_vias += vias;
        }
        let key_copper: f64 = key_lengths.iter().sum();

        let mut buckets = [0usize; 3];
        let mut by_class: BTreeMap<&str, usize> = BTreeMap::new();
        let mut items = Vec::new();
        for v in &self.vias {
            *by_class.entry(v.class.as_str()).or_insert(0) += 1;
            let via = &board.vias[v.via];
            let (nearest, bucket) = match v.nearest_switch {
                Some((s, lx, ly)) => {
                    let chebyshev = lx.abs().max(ly.abs());
                    let bucket = if chebyshev <= CENTRE_SQUARE_HALF_MM {
                        0
                    } else if chebyshev <= cell_half {
                        1
                    } else {
                        2
                    };
                    buckets[bucket] += 1;
                    (
                        json!({
                            "reference": board.footprints[s].reference,
                            "distance_mm": mm(lx.hypot(ly)),
                            "offset_mm": { "x": mm(lx), "y": mm(ly) },
                        }),
                        json!(
                            [
                                "inside_centre_square",
                                "centre_to_cell_edge",
                                "outside_key_cell"
                            ][bucket]
                        ),
                    )
                }
                None => (Value::Null, Value::Null),
            };
            if items.len() < limit {
                items.push(json!({
                    "net": via.net,
                    "class": v.class.as_str(),
                    "at": { "x": mm(via.at.0), "y": mm(via.at.1) },
                    "nearest_switch": nearest,
                    "bucket": bucket,
                }));
            }
        }
        let matrix_switches = self.matrix_switches.len();
        let via_count = self.vias.len();
        let stems_from_hole = self
            .matrix_switches
            .iter()
            .filter(|&&s| board.footprints[s].stem_source == StemSource::CentreHole)
            .count();

        let plated = self.holes.plated.as_ref().map(hole_gap_json);
        let unplated = self.holes.unplated.as_ref().map(hole_gap_json);
        let closest: Vec<Value> = self.holes.closest.iter().map(hole_gap_json).collect();

        let c = &board.coverage;
        json!({
            "status": status,
            "key_pitch_mm": pitch,
            "classification": {
                "switch_rule": options.switches.describe(),
                "diode_rule": options.diodes.describe(),
                "switch_footprints": self.switch_count,
                "diode_footprints": self.diode_count,
                "matrix_switches": matrix_switches,
                "switch_side_backbones": self.backbones.iter().filter(|(b, _)| b.class == NetClass::SwitchSide).count(),
                "diode_side_backbones": self.backbones.iter().filter(|(b, _)| b.class == NetClass::DiodeSide).count(),
                "key_links": self.key_links.len(),
                "key_links_with_alternate_switches": self.key_links.iter().filter(|(_, s, _)| s.len() > 1).count(),
                "diodes_serving_several_keys": self.multi_key_diodes,
                "unclassified_switch_nets": self.unclassified_switch_nets,
                "stems": {
                    "centre_hole": stems_from_hole,
                    "footprint_origin": matrix_switches - stems_from_hole,
                },
            },
            "backbones": backbones,
            "backbone_totals": {
                "switch_side": self.class_totals(NetClass::SwitchSide),
                "diode_side": self.class_totals(NetClass::DiodeSide),
            },
            "key_link_copper": {
                "count": self.key_links.len(),
                "copper_mm": mm(key_copper),
                "copper_by_layer_mm": layer_map(&key_by_layer),
                "median_copper_mm": median(&mut key_lengths).map(mm),
                "via_count": key_vias,
            },
            "local_links": {
                "neighbour_window_mm": {
                    "min": mm(NEIGHBOUR_MIN_PITCHES * pitch),
                    "max": mm(NEIGHBOUR_MAX_PITCHES * pitch),
                },
                "max_stretch": MAX_LINK_STRETCH,
                "switch_side": self.local[&NetClass::SwitchSide].to_json(),
                "diode_side": self.local[&NetClass::DiodeSide].to_json(),
            },
            "vias": {
                "matrix_via_count": via_count,
                "per_matrix_switch": (matrix_switches > 0).then(|| share(via_count as f64 / matrix_switches as f64)),
                "per_key_link": (!self.key_links.is_empty()).then(|| share(via_count as f64 / self.key_links.len() as f64)),
                "by_class": by_class,
                "bucket_bounds_mm": {
                    "centre_square_half": CENTRE_SQUARE_HALF_MM,
                    "key_cell_half": mm(cell_half),
                },
                "distance_buckets": {
                    "inside_centre_square": buckets[0],
                    "centre_to_cell_edge": buckets[1],
                    "outside_key_cell": buckets[2],
                },
                "items": items,
                "shown": items.len(),
                "truncated": items.len() < via_count,
            },
            "switch_hole_clearance": {
                "plated": plated,
                "unplated": unplated,
                "closest": closest,
            },
            "convention": self.convention(),
            "coverage": {
                "footprints": c.footprints,
                "footprints_skipped": c.footprints_skipped,
                "pads_skipped": c.pads_skipped,
                "segments": c.segments,
                "segments_skipped": c.segments_skipped,
                "arcs": c.arcs,
                "arcs_skipped": c.arcs_skipped,
                "vias": c.vias,
                "vias_skipped": c.vias_skipped,
                "zones_followed": false,
            },
        })
    }
}

#[path = "matrix_pin_assignment.rs"]
pub(crate) mod pin_assignment;

#[cfg(test)]
#[path = "key_matrix_tests.rs"]
mod tests;
