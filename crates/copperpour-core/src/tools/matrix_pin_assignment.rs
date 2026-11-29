//! `suggest_matrix_pin_assignment`: which controller pin each matrix net
//! should use so that nets arriving from different directions do not cross.
//!
//! The matrix nets are `report_key_matrix`'s backbones: nets classified by
//! the switches and diodes they touch, never by name. Each net's arrival is
//! an angle around the controller's package: where its copper, walked out
//! from the controller pad, first crosses a circle around the package, or,
//! without such copper, the direction of its other pads.
//!
//! The crossing measure models each net as a path in the ring between the
//! pads and that circle, turning the short way from its pad's angle to its
//! arrival angle as it moves outward. Two such paths cross each time their
//! angular difference passes a multiple of a full turn. The proposal keeps
//! the arrival order and the pad order the same around the package (a
//! cyclic, order-preserving matching), choosing the pads that make the
//! least total turn.
//!
//! Which pads may carry a matrix net is decided from the pin's name and
//! electrical type (the schematic symbol's, or the copy pcbnew keeps on the
//! pad) and from what the pad is connected to on the board, by the rule in
//! [`pin_exclusion`]. Nothing here names a part.
//!
//! The tool reads saved files only and writes nothing.

use super::{classify, net_parts, Board, MatrixOptions, NetClass, NetGraph, PartKind};
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{
    provenance, saved_snapshot_evidence, with_saved_schematic_evidence, FROM_DERIVED,
    FROM_SAVED_BOARD, FROM_SAVED_SCHEMATIC,
};
use crate::tools::{get_path, invalid_arg, response_limit, BoardAccess, ToolContext, ToolDef};
use copperpour_sexp::parser::{parse_sexp, SexpNode};
use copperpour_sexp::schematic as sch;
use regex::Regex;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::f64::consts::{PI, TAU};
use std::path::Path;
use std::sync::LazyLock;

/// Arrival is measured this far outside the package's farthest pad edge
/// unless the caller gives `arrival_radius_mm`.
const DEFAULT_RADIUS_MARGIN_MM: f64 = 3.0;
/// Angles closer than this are equal (radians).
const ANGLE_EPS: f64 = 1e-9;

/// Electrical types a matrix line may use: a row is driven and a column read,
/// and the proposal may move a row onto a column's pin, so a pin must do both.
const SIGNAL_TYPES: [&str; 2] = ["bidirectional", "tri_state"];

/// A pin-name part that names a port GPIO: `GPIO12`, `GP3`, `IO21`,
/// `GPIO26_ADC0`, `PA7`, `PB12_…`, `P0.13`, `P1_02`.
static GPIO_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:GPIO|GP|IO)\d+(?:_.*)?|P[A-Z]\d{1,2}(?:_.*)?|P\d{1,2}[._]\d{1,2})$")
        .expect("valid GPIO-name pattern")
});

/// A pin-name part that names a function a keyboard keeps for itself: USB,
/// debug, clock, external memory, reset and boot strapping.
static DEDICATED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:USB|D[+-]$|SWD|SWCLK|SWO|JTAG|JT[A-Z]|TCK|TMS|TDI|TDO|XIN|XOUT|XTAL|OSC|QSPI|RUN|RESET|NRST|RST|BOOT|VBUS)",
    )
    .expect("valid dedicated-function pattern")
});

// ─── Tool definition ─────────────────────────────────────────────────────────

pub(crate) fn tool() -> ToolDef {
    tool!(
        "suggest_matrix_pin_assignment",
        "Suggest which controller pin each keyboard-matrix net should use so that nets \
         arriving at the controller from different directions do not cross. Reads the saved \
         .kicad_pcb (unsaved KiCad editor changes are excluded; provenance is reported) and, \
         when given, the saved schematic sheet that places the controller; writes nothing. \
         Matrix nets are found as report_key_matrix finds backbones: by the switches and \
         diodes they touch, not by name. A controller pad may carry a matrix net when its \
         pin is bidirectional or tri-state, its name has a GPIO port part (GPIO12, GP3, \
         IO21, PA7, P0.13) and no part naming USB, debug, clock, QSPI, reset or boot, and on \
         the board it has no net, an unconnected-* net or a matrix net. Pin names and types \
         come from the schematic symbol, else from the pads' pinfunction/pintype. Each \
         net's arrival is the angle where its copper, walked out from the controller pad, \
         first crosses a circle around the package (arrival_radius_mm), or the direction of \
         its other pads' centroid (or nearest pad) when it has no such copper. Reports the \
         allowed pads in order around the package, the current and proposed assignments, \
         and a crossing count for each: nets modelled as paths turning the short way from \
         pad to arrival angle, counted where two paths meet. The proposal keeps arrival \
         order and pad order the same and makes the least total turn. Layers, obstacles \
         and the routing beyond the circle are not modelled.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file" },
                "mcu": { "type": "string", "minLength": 1, "description": "Reference of the controller footprint, e.g. \"U1\"" },
                "schematic": { "type": "string", "description": "Path to the saved .kicad_sch sheet that places the controller symbol. Its library pin names and electrical types (a selected alternate's type) decide which pins are allowed. Without it the board pads' pinfunction/pintype are used." },
                "arrival": {
                    "type": "string",
                    "enum": ["copper", "centroid", "nearest_pad"],
                    "default": "copper",
                    "description": "How a net's arrival direction is found. 'copper' (default): where its copper from the controller pad first crosses the arrival circle, else its other pads' centroid. 'centroid' or 'nearest_pad': from the package centre towards the centroid of, or the nearest of, the net's pads off the controller, ignoring copper."
                },
                "arrival_radius_mm": {
                    "type": "number",
                    "exclusiveMinimum": 0,
                    "maximum": 200,
                    "description": "Radius of the arrival circle around the package centre, in mm. Default: the farthest pad edge plus 3 mm."
                },
                "exclude_pins": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "description": "Controller pad numbers to hold back from the proposal, e.g. pins kept for an LED."
                },
                "switch_prefixes": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Reference prefixes of key switches (default [\"MX\", \"SW\", \"K\"]). Ignored when switch_footprints is given."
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
                    "description": "Footprint library id patterns ('*', '?') that identify switches instead of reference prefixes."
                },
                "diode_footprints": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Footprint library id patterns ('*', '?') that identify diodes instead of reference prefixes."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 50,
                    "description": "Maximum crossing pairs listed per assignment (default 50); counts cover every pair."
                }
            },
            "required": ["board", "mcu"]
        }),
        |args, ctx| async move { handle_suggest_matrix_pin_assignment(args, ctx).await }
    )
    .with_board_access(BoardAccess::SavedSnapshot)
}

// ─── Options ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    Copper,
    Centroid,
    NearestPad,
}

impl Arrival {
    fn as_str(self) -> &'static str {
        match self {
            Self::Copper => "copper",
            Self::Centroid => "centroid",
            Self::NearestPad => "nearest_pad",
        }
    }
}

#[derive(Debug, Clone)]
struct Options {
    matrix: MatrixOptions,
    mcu: String,
    arrival: Arrival,
    radius_mm: Option<f64>,
    exclude_pins: BTreeSet<String>,
}

impl Options {
    fn from_args(args: &Value) -> Result<Self, CallToolResult> {
        let matrix = MatrixOptions::from_args(args)?;
        let mcu = match args.get("mcu") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            _ => return Err(invalid_arg("mcu", "expected the controller's reference")),
        };
        let arrival = match args.get("arrival") {
            None | Some(Value::Null) => Arrival::Copper,
            Some(Value::String(s)) if s == "copper" => Arrival::Copper,
            Some(Value::String(s)) if s == "centroid" => Arrival::Centroid,
            Some(Value::String(s)) if s == "nearest_pad" => Arrival::NearestPad,
            Some(_) => {
                return Err(invalid_arg(
                    "arrival",
                    "expected 'copper', 'centroid' or 'nearest_pad'",
                ))
            }
        };
        let radius_mm = match args.get("arrival_radius_mm") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_f64() {
                Some(r) if r > 0.0 && r <= 200.0 => Some(r),
                _ => {
                    return Err(invalid_arg(
                        "arrival_radius_mm",
                        "must be a number greater than 0 and at most 200",
                    ))
                }
            },
        };
        let exclude_pins = match args.get("exclude_pins") {
            None | Some(Value::Null) => BTreeSet::new(),
            Some(Value::Array(values)) => {
                let mut out = BTreeSet::new();
                for value in values {
                    match value.as_str() {
                        Some(s) if !s.is_empty() => {
                            out.insert(s.to_string());
                        }
                        _ => {
                            return Err(invalid_arg(
                                "exclude_pins",
                                "every entry must be a non-empty pad number",
                            ))
                        }
                    }
                }
                out
            }
            Some(_) => return Err(invalid_arg("exclude_pins", "expected an array of strings")),
        };
        Ok(Self {
            matrix,
            mcu,
            arrival,
            radius_mm,
            exclude_pins,
        })
    }
}

// ─── Handler ─────────────────────────────────────────────────────────────────

async fn read_text(path: &Path) -> anyhow::Result<Result<String, CallToolResult>> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => Ok(Ok(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Err(CallToolResult::error_kind(
                ToolErrorKind::file_not_found(path),
                format!("File not found: {}", path.display()),
            )))
        }
        Err(error) => Err(error.into()),
    }
}

fn malformed(path: &Path, reason: String) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::MalformedFile {
            path: path.display().to_string(),
            reason: reason.clone(),
        },
        format!(
            "Cannot suggest a matrix pin assignment from {}: {reason}",
            path.display()
        ),
    )
}

async fn handle_suggest_matrix_pin_assignment(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let options = match Options::from_args(args) {
        Ok(options) => options,
        Err(refusal) => return Ok(refusal),
    };
    let limit = match response_limit(args, 50) {
        Ok(limit) => limit,
        Err(refusal) => return Ok(refusal),
    };
    let schematic_path = match args.get("schematic") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(std::path::PathBuf::from(s)),
        Some(_) => return Ok(invalid_arg("schematic", "expected a path string")),
    };
    let board_text = match read_text(&board_path).await? {
        Ok(text) => text,
        Err(refusal) => return Ok(refusal),
    };
    let schematic_text = match &schematic_path {
        None => None,
        Some(path) => match read_text(path).await? {
            Ok(text) => Some(text),
            Err(refusal) => return Ok(refusal),
        },
    };
    let board_tree = match parse_kicad(&board_text, "kicad_pcb") {
        Ok(tree) => tree,
        Err(reason) => return Ok(malformed(&board_path, reason)),
    };
    let pin_table = match (&schematic_path, &schematic_text) {
        (Some(path), Some(text)) => {
            let tree = match parse_kicad(text, "kicad_sch") {
                Ok(tree) => tree,
                Err(reason) => return Ok(malformed(path, reason)),
            };
            match schematic_pins(&tree, &options.mcu) {
                SchematicPins::Found(pins) => Some(pins),
                SchematicPins::NotPlaced => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::InvalidArgument {
                            field: "schematic".to_string(),
                            reason: format!("the sheet places no symbol {}", options.mcu),
                        },
                        crate::tools::reference_hint::component_not_found(path, &options.mcu),
                    ))
                }
                SchematicPins::NoLibrarySymbol(lib) => {
                    return Ok(malformed(
                        path,
                        format!(
                            "{} uses library symbol {lib}, which the sheet's lib_symbols does \
                             not embed",
                            options.mcu
                        ),
                    ))
                }
            }
        }
        _ => None,
    };
    let board = Board::read(&board_tree, &options.matrix);
    let mut body = match suggest(&board, &options, pin_table.as_ref(), limit) {
        Ok(body) => body,
        Err(Refusal { field, reason }) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument {
                    field: field.to_string(),
                    reason: reason.clone(),
                },
                format!("Cannot suggest a matrix pin assignment: {reason}"),
            ))
        }
    };
    let mut sources = json!({ "board": FROM_SAVED_BOARD, "assignment": FROM_DERIVED });
    sources["pins"] = json!(if pin_table.is_some() {
        FROM_SAVED_SCHEMATIC
    } else {
        FROM_SAVED_BOARD
    });
    provenance(
        &mut body,
        sources,
        with_saved_schematic_evidence(
            saved_snapshot_evidence(ctx, &board_path),
            schematic_path.as_deref(),
        ),
    );
    Ok(CallToolResult::json(&body))
}

fn parse_kicad(text: &str, head: &str) -> Result<SexpNode, String> {
    let tree = parse_sexp(text).map_err(|e| format!("not a readable S-expression: {e}"))?;
    if tree.head() != Some(head) {
        return Err(format!("the file is not a {head} document"));
    }
    Ok(tree)
}

// ─── Pin names and types ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct PinInfo {
    name: String,
    electrical_type: String,
}

enum SchematicPins {
    Found(BTreeMap<String, PinInfo>),
    NotPlaced,
    NoLibrarySymbol(String),
}

/// Pin number → name and electrical type of every unit placed with the saved
/// `Reference` `reference`. The type is that of the pin's selected alternate,
/// as KiCad's `SCH_PIN::GetType` reads it; the name is the library pin's.
fn schematic_pins(tree: &SexpNode, reference: &str) -> SchematicPins {
    let lib_syms: Vec<&SexpNode> = tree
        .find("lib_symbols")
        .map(|l| l.find_all("symbol"))
        .unwrap_or_default();
    let mut pins = BTreeMap::new();
    let mut placed = false;
    for node in tree.find_all("symbol") {
        let Some(instance) = sch::symbol_instance(node) else {
            continue;
        };
        if instance.reference != reference {
            continue;
        }
        placed = true;
        let Some(lib) = sch::find_lib_symbol(&lib_syms, &instance) else {
            return SchematicPins::NoLibrarySymbol(instance.lib_symbol_name().to_string());
        };
        let body_style = sch::symbol_body_style(node);
        for pin_node in sch::lib_pin_nodes_for_body_style(lib, instance.unit, body_style) {
            let Some(pin) = sch::parse_lib_pin(pin_node) else {
                continue;
            };
            let info = PinInfo {
                name: pin.name.clone(),
                electrical_type: sch::placed_pin_electrical_type(node, pin_node, &pin).to_string(),
            };
            pins.entry(pin.number.clone()).or_insert(info);
        }
    }
    if placed {
        SchematicPins::Found(pins)
    } else {
        SchematicPins::NotPlaced
    }
}

/// Why a controller pin may not carry a matrix net. `None` from
/// [`pin_exclusion`] means it may.
#[derive(Debug, Clone, PartialEq)]
enum Exclusion {
    NoPinData,
    NotSignalType(String),
    NotGpioName,
    DedicatedFunction(String),
    InUse(String),
    ExcludedByCaller,
}

impl Exclusion {
    fn reason(&self) -> &'static str {
        match self {
            Self::NoPinData => "no_pin_data",
            Self::NotSignalType(_) => "not_bidirectional",
            Self::NotGpioName => "not_a_gpio_name",
            Self::DedicatedFunction(_) => "dedicated_function",
            Self::InUse(_) => "in_use",
            Self::ExcludedByCaller => "excluded_by_caller",
        }
    }
}

/// The name split into parts on `/` (alternate names) with KiCad's overbar
/// markup `~{…}` removed.
fn name_parts(name: &str) -> Vec<String> {
    name.split('/')
        .map(|part| {
            part.trim()
                .trim_start_matches("~{")
                .trim_end_matches('}')
                .to_string()
        })
        .filter(|part| !part.is_empty())
        .collect()
}

/// The documented allowed-pin rule. A pad may carry a matrix net when:
/// 1. the caller did not hold it back;
/// 2. its pin is `bidirectional` or `tri_state`;
/// 3. a `/`-separated part of its name is a GPIO port name ([`GPIO_NAME`]);
/// 4. no part, nor any `_`-separated piece of one, names a dedicated function
///    ([`DEDICATED_NAME`]);
/// 5. on the board it has no net, an `unconnected-…` net (KiCad's name for a
///    pin left unconnected) or a matrix net.
fn pin_exclusion(
    number: &str,
    info: Option<&PinInfo>,
    net: Option<&str>,
    matrix_nets: &BTreeSet<&str>,
    exclude: &BTreeSet<String>,
) -> Option<Exclusion> {
    if exclude.contains(number) {
        return Some(Exclusion::ExcludedByCaller);
    }
    let Some(info) = info else {
        return Some(Exclusion::NoPinData);
    };
    if !SIGNAL_TYPES.contains(&info.electrical_type.as_str()) {
        return Some(Exclusion::NotSignalType(info.electrical_type.clone()));
    }
    let parts = name_parts(&info.name);
    if !parts.iter().any(|p| GPIO_NAME.is_match(p)) {
        return Some(Exclusion::NotGpioName);
    }
    if let Some(dedicated) = parts
        .iter()
        .flat_map(|p| p.split('_'))
        .find(|piece| DEDICATED_NAME.is_match(piece))
    {
        return Some(Exclusion::DedicatedFunction(dedicated.to_string()));
    }
    match net {
        None => None,
        Some(net) if net.starts_with("unconnected-") || matrix_nets.contains(net) => None,
        Some(net) => Some(Exclusion::InUse(net.to_string())),
    }
}

// ─── Geometry ────────────────────────────────────────────────────────────────

/// Counter-clockwise angle of `p` around `c` as seen in KiCad's front view
/// (board y grows downward), in [0, 2π).
fn angle(c: (f64, f64), p: (f64, f64)) -> f64 {
    let a = (-(p.1 - c.1)).atan2(p.0 - c.0);
    if a < 0.0 {
        a + TAU
    } else {
        a
    }
}

/// `a` wrapped into (−π, π].
fn wrap(a: f64) -> f64 {
    let mut x = a.rem_euclid(TAU);
    if x > PI {
        x -= TAU;
    }
    x
}

fn degrees(a: f64) -> Value {
    json!((a.to_degrees() * 10.0).round() / 10.0)
}

fn mm(v: f64) -> Value {
    json!((v * 1000.0).round() / 1000.0)
}

/// Times two nets' paths meet. Net i runs from pad angle `ti` to `ti + di`,
/// net j from `tj` to `tj + dj`, both turning linearly as they move out: they
/// meet whenever `(ti − tj) + s (di − dj)`, for s in (0, 1), is a whole number
/// of turns.
fn pair_crossings(ti: f64, di: f64, tj: f64, dj: f64) -> usize {
    let d0 = ti - tj;
    let d1 = d0 + di - dj;
    let (lo, hi) = (d0.min(d1), d0.max(d1));
    let first = ((lo + ANGLE_EPS) / TAU).floor() as i64 + 1;
    let last = ((hi - ANGLE_EPS) / TAU).ceil() as i64 - 1;
    (last - first + 1).max(0) as usize
}

/// Net arrival angles, and the angular separation below which two arrivals
/// count as one place (no order between them).
struct Arrivals {
    angles: Vec<f64>,
    tie: f64,
}

/// What [`measure`] finds for an assignment.
struct Measure {
    crossings: usize,
    pairs: Vec<(usize, usize)>,
    turn: f64,
}

/// Crossings, crossing pairs and total turn of an assignment given as
/// (net index, pad angle) pairs. Two nets arriving closer than the tie
/// separation are measured as arriving at the same angle.
fn measure(assigned: &[(usize, f64)], arrivals: &Arrivals) -> Measure {
    let angles = &arrivals.angles;
    let turn = |n: usize, theta: f64| wrap(angles[n] - theta);
    let mut crossings = 0;
    let mut pairs = Vec::new();
    for (i, &(ni, ti)) in assigned.iter().enumerate() {
        for &(nj, tj) in &assigned[i + 1..] {
            let tied = wrap(angles[ni] - angles[nj]).abs() < arrivals.tie;
            let dj = if tied {
                wrap(angles[ni] - tj)
            } else {
                turn(nj, tj)
            };
            let c = pair_crossings(ti, turn(ni, ti), tj, dj);
            if c > 0 {
                crossings += c;
                pairs.push((ni, nj));
            }
        }
    }
    let total = assigned.iter().map(|&(n, t)| turn(n, t).abs()).sum();
    Measure {
        crossings,
        pairs,
        turn: total,
    }
}

/// The assignment with the fewest crossings, then the least cost: total turn
/// plus `move_cost` (an angle) for each net moved off its current pad.
/// Candidates are the current assignment (when every net has an allowed pad)
/// and, for each starting pad, the cheapest order-preserving cyclic matching
/// of nets (by arrival) to pads (by angle). `current[n]` is net n's pad as an
/// index into `pad_angles`. Returns per net its pad index.
fn propose(
    arrivals: &Arrivals,
    pad_angles: &[f64],
    current: &[Option<usize>],
    move_cost: f64,
) -> Option<Vec<usize>> {
    let angles = &arrivals.angles;
    let m = angles.len();
    let p = pad_angles.len();
    if m == 0 || m > p {
        return None;
    }
    let score = |pad_of: &[usize]| {
        let assigned: Vec<(usize, f64)> = (0..m).map(|n| (n, pad_angles[pad_of[n]])).collect();
        let measured = measure(&assigned, arrivals);
        let moved = (0..m).filter(|&n| current[n] != Some(pad_of[n])).count();
        (measured.crossings, measured.turn + moved as f64 * move_cost)
    };
    let better = |a: (usize, f64), b: (usize, f64)| a.0 < b.0 || (a.0 == b.0 && a.1 < b.1 - 1e-9);
    let mut best: Option<((usize, f64), Vec<usize>)> = None;
    if current.iter().all(Option::is_some) {
        let pad_of: Vec<usize> = current.iter().map(|c| c.unwrap_or(0)).collect();
        let distinct: BTreeSet<usize> = pad_of.iter().copied().collect();
        if distinct.len() == m {
            best = Some((score(&pad_of), pad_of));
        }
    }
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&a, &b| {
        angles[a]
            .partial_cmp(&angles[b])
            .unwrap_or(Ordering::Equal)
            .then(a.cmp(&b))
    });
    for start in 0..p {
        let cost = |k: usize, j: usize| {
            let pad = (start + j) % p;
            let moved = if current[order[k]] == Some(pad) {
                0.0
            } else {
                move_cost
            };
            moved + wrap(angles[order[k]] - pad_angles[pad]).abs()
        };
        // dp[k][j]: least cost with order[k] on offset j; from[k][j]: offset of order[k-1].
        let mut dp = vec![vec![f64::INFINITY; p]; m];
        let mut from = vec![vec![usize::MAX; p]; m];
        dp[0][0] = cost(0, 0);
        for k in 1..m {
            let (mut run, mut arg) = (f64::INFINITY, usize::MAX);
            for j in k..p {
                if dp[k - 1][j - 1] < run {
                    run = dp[k - 1][j - 1];
                    arg = j - 1;
                }
                if run.is_finite() {
                    dp[k][j] = run + cost(k, j);
                    from[k][j] = arg;
                }
            }
        }
        let (mut j, mut total) = (usize::MAX, f64::INFINITY);
        for (offset, &value) in dp[m - 1].iter().enumerate() {
            if value < total - ANGLE_EPS {
                total = value;
                j = offset;
            }
        }
        if j == usize::MAX {
            continue;
        }
        let mut pad_of = vec![0usize; m];
        for k in (0..m).rev() {
            pad_of[order[k]] = (start + j) % p;
            j = from[k][j];
        }
        let candidate = score(&pad_of);
        if best.as_ref().is_none_or(|(b, _)| better(candidate, *b)) {
            best = Some((candidate, pad_of));
        }
    }
    best.map(|(_, pad_of)| pad_of)
}

/// Where `net`'s copper, walked from the controller pads `sources`, first
/// crosses the circle of `radius` around `centre`: the point and the copper
/// length to it.
fn copper_exit(
    board: &Board,
    net: &str,
    sources: &[usize],
    centre: (f64, f64),
    radius: f64,
) -> Option<((f64, f64), f64)> {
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
    let graph = NetGraph::build(board, net);
    let inside = |node: usize| super::dist(graph.positions[node], centre) < radius;
    let mut best_cost = vec![f64::INFINITY; graph.adjacency.len()];
    let mut heap = BinaryHeap::new();
    for pad in sources {
        if let Some(&node) = graph.node_of_pad.get(pad) {
            if inside(node) {
                best_cost[node] = 0.0;
                heap.push(Item(0.0, node));
            }
        }
    }
    let mut exit: Option<((f64, f64), f64)> = None;
    while let Some(Item(cost, node)) = heap.pop() {
        if cost > best_cost[node] {
            continue;
        }
        if exit.is_some_and(|(_, c)| cost >= c) {
            break;
        }
        for edge in &graph.adjacency[node] {
            let next = cost + edge.length;
            if inside(edge.to) {
                if next < best_cost[edge.to] {
                    best_cost[edge.to] = next;
                    heap.push(Item(next, edge.to));
                }
                continue;
            }
            let (a, b) = (graph.positions[node], graph.positions[edge.to]);
            let Some(s) = circle_exit(a, b, centre, radius) else {
                continue;
            };
            let point = (a.0 + s * (b.0 - a.0), a.1 + s * (b.1 - a.1));
            let at = cost + s * edge.length;
            if exit.is_none_or(|(_, c)| at < c) {
                exit = Some((point, at));
            }
        }
    }
    exit
}

/// The fraction along a → b (a inside, b outside the circle) where the
/// segment crosses it.
fn circle_exit(a: (f64, f64), b: (f64, f64), c: (f64, f64), r: f64) -> Option<f64> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (fx, fy) = (a.0 - c.0, a.1 - c.1);
    let qa = dx * dx + dy * dy;
    if qa <= 0.0 {
        return None;
    }
    let qb = 2.0 * (fx * dx + fy * dy);
    let qc = fx * fx + fy * fy - r * r;
    let disc = qb * qb - 4.0 * qa * qc;
    if disc < 0.0 {
        return None;
    }
    let s = (-qb + disc.sqrt()) / (2.0 * qa);
    (0.0..=1.0).contains(&s).then_some(s)
}

// ─── Suggestion ──────────────────────────────────────────────────────────────

struct Refusal {
    field: &'static str,
    reason: String,
}

/// One controller pin: its pads grouped by number.
struct McuPin {
    number: String,
    pads: Vec<usize>,
    at: (f64, f64),
    net: Option<String>,
    info: Option<PinInfo>,
}

/// The package's pad pitch: the median distance from each pin to its nearest
/// neighbour.
fn pad_pitch(pins: &BTreeMap<(u64, String), McuPin>) -> f64 {
    let at: Vec<(f64, f64)> = pins.values().map(|p| p.at).collect();
    let mut nearest: Vec<f64> = at
        .iter()
        .enumerate()
        .filter_map(|(i, a)| {
            at.iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, b)| super::dist(*a, *b))
                .filter(|d| *d > 1e-6)
                .min_by(|x, y| x.partial_cmp(y).unwrap_or(Ordering::Equal))
        })
        .collect();
    nearest.sort_by(|x, y| x.partial_cmp(y).unwrap_or(Ordering::Equal));
    nearest.get(nearest.len() / 2).copied().unwrap_or(0.0)
}

fn pad_number_key(number: &str) -> (u64, String) {
    (number.parse().unwrap_or(u64::MAX), number.to_string())
}

fn suggest(
    board: &Board,
    options: &Options,
    schematic: Option<&BTreeMap<String, PinInfo>>,
    limit: usize,
) -> Result<Value, Refusal> {
    let matches: Vec<usize> = (0..board.footprints.len())
        .filter(|&i| board.footprints[i].reference == options.mcu)
        .collect();
    let mcu = match matches.as_slice() {
        [one] => *one,
        [] => {
            return Err(Refusal {
                field: "mcu",
                reason: format!("the board has no footprint {}", options.mcu),
            })
        }
        _ => {
            return Err(Refusal {
                field: "mcu",
                reason: format!(
                    "the board has {} footprints with reference {}",
                    matches.len(),
                    options.mcu
                ),
            })
        }
    };
    if board.footprints[mcu].kind != PartKind::Other {
        return Err(Refusal {
            field: "mcu",
            reason: format!(
                "{} is matched as a switch or diode, not a controller",
                options.mcu
            ),
        });
    }

    // Pins: numbered pads grouped by number.
    let mut pins: BTreeMap<(u64, String), McuPin> = BTreeMap::new();
    for &pad_index in &board.footprints[mcu].pads {
        let pad = &board.pads[pad_index];
        if pad.number.is_empty() {
            continue;
        }
        let pin = pins
            .entry(pad_number_key(&pad.number))
            .or_insert_with(|| McuPin {
                number: pad.number.clone(),
                pads: Vec::new(),
                at: pad.at,
                net: pad.net.clone(),
                info: None,
            });
        pin.pads.push(pad_index);
        if pin.net.is_none() {
            pin.net = pad.net.clone();
        }
        if pin.info.is_none() {
            pin.info = match schematic {
                Some(table) => table.get(&pad.number).cloned(),
                None => pad.pin_function.as_ref().map(|name| PinInfo {
                    name: name.clone(),
                    electrical_type: pad.pin_type.clone().unwrap_or_default(),
                }),
            };
        }
    }
    if pins.is_empty() {
        return Err(Refusal {
            field: "mcu",
            reason: format!("{} has no numbered pads", options.mcu),
        });
    }
    if schematic.is_none() && pins.values().all(|p| p.info.is_none()) {
        return Err(Refusal {
            field: "schematic",
            reason: format!(
                "the board's {} pads carry no pin names (pinfunction); pass the schematic \
                 sheet that places {}",
                options.mcu, options.mcu
            ),
        });
    }

    let numbered: Vec<usize> = pins.values().flat_map(|p| p.pads.clone()).collect();
    let (mut x0, mut y0, mut x1, mut y1) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for &i in &numbered {
        let at = board.pads[i].at;
        x0 = x0.min(at.0);
        y0 = y0.min(at.1);
        x1 = x1.max(at.0);
        y1 = y1.max(at.1);
    }
    let centre = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let pad_extent = numbered
        .iter()
        .map(|&i| {
            let pad = &board.pads[i];
            super::dist(pad.at, centre) + pad.size.0.max(pad.size.1) / 2.0
        })
        .fold(0.0, f64::max);
    let radius = options
        .radius_mm
        .unwrap_or(pad_extent + DEFAULT_RADIUS_MARGIN_MM);

    // Matrix nets: the backbones.
    let parts = net_parts(board);
    let classes = classify(&parts);
    let switch_count = board
        .footprints
        .iter()
        .filter(|f| f.kind == PartKind::Switch)
        .count();
    let matrix: Vec<(&str, NetClass)> = classes
        .iter()
        .filter(|(_, c)| matches!(c, NetClass::SwitchSide | NetClass::DiodeSide))
        .map(|(n, c)| (*n, *c))
        .collect();
    let matrix_set: BTreeSet<&str> = matrix.iter().map(|(n, _)| *n).collect();

    let mut limits = vec![
        "Arrival is one angle per net; layers, vias, obstacles, clearances and the routing \
         beyond the arrival circle are not modelled."
            .to_string(),
        "A crossing here is a place where two nets' short-way paths between their pad and \
         arrival angle meet in the ring around the package; on a two-layer board each costs a \
         layer change near the controller, not necessarily a via."
            .to_string(),
        "Arrival from copper reflects the routing that exists, which was drawn for the current \
         pins; use arrival 'centroid' or 'nearest_pad' for an estimate that ignores it."
            .to_string(),
        "Arrival from pads is a straight-line direction: nets that run side by side towards the \
         controller (columns arriving from one side) get nearly equal angles, and their order \
         is a weak estimate of the order routing will give them."
            .to_string(),
        "Copper zones are not followed when walking a net's copper.".to_string(),
        "The allowed-pin rule reads names and electrical types only: input-only or \
         output-only pins, strapping pins and pins a firmware or peripheral needs are not \
         known unless they are named so, connected to another net or passed in exclude_pins."
            .to_string(),
        "Rows and columns are treated alike; drive strength, pull-ups and ADC use are not \
         considered."
            .to_string(),
    ];
    if schematic.is_some() {
        limits.push(
            "Pin names come from the schematic and nets from the board; a board not updated \
             from the schematic can disagree. The symbol is found by its saved Reference on \
             the given sheet only, and a selected alternate's name is not read."
                .to_string(),
        );
    }

    let mut base = json!({
        "mcu": {
            "reference": options.mcu,
            "footprint": board.footprints[mcu].lib_id,
            "centre": [mm(centre.0), mm(centre.1)],
            "pin_count": pins.len(),
            "pin_source": if schematic.is_some() { "schematic" } else { "board_pads" },
        },
        "classification": {
            "switch_footprints": switch_count,
            "matrix_nets": matrix.len(),
            "switch_side": matrix.iter().filter(|(_, c)| *c == NetClass::SwitchSide).count(),
            "diode_side": matrix.iter().filter(|(_, c)| *c == NetClass::DiodeSide).count(),
            "switches": options.matrix.switches.describe(),
            "diodes": options.matrix.diodes.describe(),
        },
        "arrival": {
            "method": options.arrival.as_str(),
            "radius_mm": mm(radius),
            "angle_convention": "degrees counter-clockwise from +x (east) around the package centre, as seen in KiCad's front view",
        },
        "writes": false,
    });

    // Allowed pins.
    let mut allowed: Vec<&McuPin> = Vec::new();
    let mut excluded = Vec::new();
    for pin in pins.values() {
        match pin_exclusion(
            &pin.number,
            pin.info.as_ref(),
            pin.net.as_deref(),
            &matrix_set,
            &options.exclude_pins,
        ) {
            None => allowed.push(pin),
            Some(exclusion) => {
                let mut entry = json!({
                    "pin": pin.number,
                    "name": pin.info.as_ref().map(|i| i.name.clone()),
                    "electrical_type": pin.info.as_ref().map(|i| i.electrical_type.clone()),
                    "net": pin.net,
                    "reason": exclusion.reason(),
                });
                if let Exclusion::DedicatedFunction(part) = &exclusion {
                    entry["function"] = json!(part);
                }
                excluded.push(entry);
            }
        }
    }
    let unknown_exclusions: Vec<&String> = options
        .exclude_pins
        .iter()
        .filter(|n| !pins.values().any(|p| &p.number == *n))
        .collect();
    if let Some(unknown) = unknown_exclusions.first() {
        return Err(Refusal {
            field: "exclude_pins",
            reason: format!("{} has no pad {unknown}", options.mcu),
        });
    }
    allowed.sort_by(|a, b| {
        angle(centre, a.at)
            .partial_cmp(&angle(centre, b.at))
            .unwrap_or(Ordering::Equal)
    });
    let pad_angles: Vec<f64> = allowed.iter().map(|p| angle(centre, p.at)).collect();
    base["allowed_pins"] = json!(allowed
        .iter()
        .zip(&pad_angles)
        .map(|(p, a)| json!({
            "pin": p.number,
            "name": p.info.as_ref().map(|i| i.name.clone()),
            "angle_deg": degrees(*a),
            "net": p.net,
        }))
        .collect::<Vec<_>>());
    base["pad_order"] = json!(allowed.iter().map(|p| p.number.clone()).collect::<Vec<_>>());
    base["excluded_pins"] = json!(excluded);

    if switch_count == 0 || matrix.is_empty() {
        base["status"] = json!(if switch_count == 0 {
            "no_switches_matched"
        } else {
            "no_backbones_found"
        });
        base["limits"] = json!(limits);
        return Ok(base);
    }

    // Arrival per matrix net.
    let mcu_pad_set: BTreeSet<usize> = numbered.iter().copied().collect();
    let mut arrivals = Vec::with_capacity(matrix.len());
    let mut net_rows = Vec::with_capacity(matrix.len());
    let mut copper_count = 0usize;
    for (net, class) in &matrix {
        let off_mcu: Vec<(f64, f64)> = board
            .pads
            .iter()
            .enumerate()
            .filter(|(i, p)| p.net.as_deref() == Some(*net) && !mcu_pad_set.contains(i))
            .map(|(_, p)| p.at)
            .collect();
        let sources: Vec<usize> = numbered
            .iter()
            .copied()
            .filter(|&i| board.pads[i].net.as_deref() == Some(*net))
            .collect();
        let exit = match options.arrival {
            Arrival::Copper if !sources.is_empty() => {
                copper_exit(board, net, &sources, centre, radius)
            }
            _ => None,
        };
        let (point, source) = match (exit, options.arrival) {
            (Some((point, _)), _) => {
                copper_count += 1;
                (point, "copper")
            }
            (None, Arrival::NearestPad) => (
                off_mcu
                    .iter()
                    .copied()
                    .min_by(|a, b| {
                        super::dist(*a, centre)
                            .partial_cmp(&super::dist(*b, centre))
                            .unwrap_or(Ordering::Equal)
                    })
                    .unwrap_or(centre),
                "nearest_pad",
            ),
            (None, _) => {
                let n = off_mcu.len().max(1) as f64;
                (
                    (
                        off_mcu.iter().map(|p| p.0).sum::<f64>() / n,
                        off_mcu.iter().map(|p| p.1).sum::<f64>() / n,
                    ),
                    "centroid",
                )
            }
        };
        let current: Vec<&McuPin> = pins
            .values()
            .filter(|p| p.net.as_deref() == Some(*net))
            .collect();
        arrivals.push(angle(centre, point));
        net_rows.push((net.to_string(), *class, point, source, current));
    }

    // Current assignment: nets on an allowed pin (the first in pad order when
    // a net is on several).
    let mut current_assigned = Vec::new();
    let mut current_pad = Vec::with_capacity(net_rows.len());
    let mut not_on_allowed = Vec::new();
    for (n, row) in net_rows.iter().enumerate() {
        let on_allowed = allowed
            .iter()
            .position(|p| row.4.iter().any(|c| c.number == p.number));
        current_pad.push(on_allowed);
        match on_allowed {
            Some(index) => current_assigned.push((n, pad_angles[index])),
            None => not_on_allowed.push(n),
        }
    }
    // Arrivals closer than half a pad pitch along the arrival circle are one
    // place: their order is not a finding.
    let tie_mm = pad_pitch(&pins) / 2.0;
    let arrivals = Arrivals {
        angles: arrivals,
        tie: tie_mm / radius,
    };
    base["arrival"]["tie_mm"] = mm(tie_mm);
    let current = measure(&current_assigned, &arrivals);

    let pair_json = |pairs: &[(usize, usize)]| -> Value {
        json!(pairs
            .iter()
            .take(limit)
            .map(|(a, b)| json!([net_rows[*a].0, net_rows[*b].0]))
            .collect::<Vec<_>>())
    };

    base["current"] = json!({
        "assigned_nets": current_assigned.len(),
        "nets_not_on_an_allowed_pin": not_on_allowed.iter().map(|&n| net_rows[n].0.clone()).collect::<Vec<_>>(),
        "crossings": current.crossings,
        "crossing_pairs": pair_json(&current.pairs),
        "total_turn_deg": degrees(current.turn),
    });
    base["arrival"]["from_copper"] = json!(copper_count);
    base["arrival"]["from_pads"] = json!(matrix.len() - copper_count);

    // Moving a net costs as much turn as one pad step around the package.
    let pad_ring = pins
        .values()
        .map(|p| super::dist(p.at, centre))
        .fold(0.0, f64::max);
    let move_cost = if pad_ring > 0.0 {
        pad_pitch(&pins) / pad_ring
    } else {
        0.0
    };
    base["move_cost_deg"] = degrees(move_cost);
    let proposal = propose(&arrivals, &pad_angles, &current_pad, move_cost);
    let Some(pad_of) = proposal else {
        base["status"] = json!("not_enough_pins");
        base["needed_pins"] = json!(matrix.len());
        base["nets"] = nets_json(&net_rows, &arrivals.angles, None, &allowed);
        base["limits"] = json!(limits);
        return Ok(base);
    };
    let proposed: Vec<(usize, f64)> = (0..matrix.len())
        .map(|n| (n, pad_angles[pad_of[n]]))
        .collect();
    let measured = measure(&proposed, &arrivals);
    let changed = (0..net_rows.len())
        .filter(|&n| current_pad[n] != Some(pad_of[n]))
        .count();
    base["proposed"] = json!({
        "assigned_nets": proposed.len(),
        "crossings": measured.crossings,
        "crossing_pairs": pair_json(&measured.pairs),
        "total_turn_deg": degrees(measured.turn),
        "nets_changed": changed,
    });
    base["nets"] = nets_json(&net_rows, &arrivals.angles, Some(&pad_of), &allowed);
    base["status"] = json!(if changed == 0 {
        "current_matches_proposal"
    } else {
        "suggested"
    });
    base["limits"] = json!(limits);
    Ok(base)
}

type NetRow<'a> = (String, NetClass, (f64, f64), &'static str, Vec<&'a McuPin>);

fn nets_json(
    rows: &[NetRow<'_>],
    arrivals: &[f64],
    pad_of: Option<&[usize]>,
    allowed: &[&McuPin],
) -> Value {
    let pin_json = |pin: &McuPin| {
        json!({
            "pin": pin.number,
            "name": pin.info.as_ref().map(|i| i.name.clone()),
        })
    };
    json!(rows
        .iter()
        .enumerate()
        .map(|(n, (net, class, point, source, current))| {
            let mut row = json!({
                "net": net,
                "class": class.as_str(),
                "arrival_deg": degrees(arrivals[n]),
                "arrival_from": source,
                "arrival_point": [mm(point.0), mm(point.1)],
                "current": current.iter().map(|p| pin_json(p)).collect::<Vec<_>>(),
            });
            if let Some(pad_of) = pad_of {
                row["proposed"] = pin_json(allowed[pad_of[n]]);
            }
            row
        })
        .collect::<Vec<_>>())
}

#[cfg(test)]
#[path = "matrix_pin_assignment_tests.rs"]
mod tests;
