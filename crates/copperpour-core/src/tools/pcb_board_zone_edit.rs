//! `edit_zone`: change one zone's outline, priority or name in place.
//!
//! Before this tool, the only way to reshape a zone or change its priority
//! was `delete_zone` followed by `add_zone`, which takes a single polygon
//! without holes and loses every setting it does not expose (clearance, min
//! width, thermal relief, island removal, fill mode, hatch). Here the zone's
//! own message is read from KiCad, only the requested fields are replaced, and
//! the whole message is sent back with `UpdateItems` in one undoable commit.
//!
//! The edit is bound to the complete-board revision `list_zones` returned for
//! the live board, rechecked inside the commit before anything is sent. After
//! the commit the zone is read back by UUID: the requested fields must hold
//! the requested values and every other field of the message must be as it
//! was. The board text is compared too, because KiCad's API resets what its
//! message does not carry and the message read-back cannot see that. Zones are
//! then refilled and the inventory is read until it settles, as the other zone
//! tools do.
//!
//! Copper zones and rule areas are both supported: outline and name for
//! either, priority for copper zones only, since a rule area has no fill
//! priority (KiCad's rule-area dialog does not offer one). Live board only: a
//! saved-file edit of an arbitrary outline with holes is out of scope, and a
//! board KiCad does not hold is refused without touching the file.

use super::pcb_board_rule_area::{parse_mm_coord, same_closed_polygon, twice_signed_area};
use super::pcb_board_zones::{self as zones, ZoneInventory, ZoneKind};
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::outcome::{self, OutcomeStatus};
use crate::tool;
use crate::tools::{
    invalid_arg, ipc_failure_result, with_bound_board_ipc_classified, BoardAccess, BoardBinding,
    ToolContext, ToolDef,
};
use copperpour_ipc::builders::{self, nm_to_mm};
use copperpour_ipc::client::{diff_nodes, IpcOutcomeUnknown, KiCadIpcClient};
use copperpour_ipc::gen::kiapi::board::types::{Zone, ZoneType};
use copperpour_ipc::gen::kiapi::common::types::{
    poly_line_node::Geometry, DocumentSpecifier, PolyLine, PolyLineNode, PolySet, PolygonWithHoles,
    Vector2,
};
use copperpour_sexp::SexpNode;
use prost::Message;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

const TOOL: &str = "edit_zone";
const ZONE_TYPE_URL: &str = "kiapi.board.types.Zone";
const UNDO_DESCRIPTION: &str = "Edit PCB zone";
const REFILL_SETTLE_DELAY: Duration = Duration::from_millis(500);
const REFILL_POLL_TIMEOUT: Duration = Duration::from_secs(30);
/// Vertices accepted per ring. The simplicity checks are quadratic.
const MAX_RING_POINTS: usize = 4096;
/// Holes accepted per outline.
const MAX_HOLES: usize = 256;

/// The zone block children an edit may change in the board text: the outline,
/// the fill KiCad rebuilds, and the two scalar fields.
const EDITED_HEADS: [&str; 4] = ["polygon", "filled_polygon", "name", "priority"];

type Ring = Vec<(i64, i64)>;

pub(crate) fn tool() -> ToolDef {
    let point = json!({
        "type": "object",
        "properties": {
            "x": { "type": "number", "description": "X in mm" },
            "y": { "type": "number", "description": "Y in mm" }
        },
        "required": ["x", "y"]
    });
    let ring = json!({
        "type": "array",
        "minItems": 3,
        "maxItems": MAX_RING_POINTS,
        "items": point
    });
    tool!(
        "edit_zone",
        "Edit one copper zone or rule area in place on a live board open in KiCad: replace its \
         outline (an outer polygon plus optional holes), its priority (copper zones only) or its \
         name, keeping every other setting (net, layers, clearance, minimum width, thermal relief, \
         island removal, fill mode, keep-out flags). Pass the uuid and the ipc revision from \
         list_zones; a changed board is refused as stale_target, an unknown UUID or an invalid \
         polygon (fewer than 3 vertices, zero area, self-intersecting, or a hole not strictly \
         inside the outline or overlapping another hole) as invalid_argument, and a locked zone \
         or one whose hatch smoothing KiCad's API would drop as plan_blocked, all before writing. \
         One undoable KiCad commit; the zone is read back by UUID and the board text compared, so \
         a change to anything not requested is reported as mutation_outcome_uncertain. Zones are \
         then refilled. Returns the read-back zone and a fresh revision for a further edit. The \
         board is not saved.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file KiCad holds open" },
                "uuid": { "type": "string", "minLength": 1, "description": "Zone UUID from list_zones" },
                "revision": { "type": "string", "minLength": 1, "description": "Revision list_zones returned with source 'ipc'" },
                "outline": {
                    "type": "object",
                    "description": "New outline in mm. Replaces the whole outline, holes included: a zone's existing holes are dropped unless listed again.",
                    "properties": {
                        "outer": {
                            "description": "Outer polygon vertices [{x, y}]; a repeated closing vertex is ignored",
                            "type": "array",
                            "minItems": 3,
                            "maxItems": MAX_RING_POINTS,
                            "items": point
                        },
                        "holes": {
                            "type": "array",
                            "maxItems": MAX_HOLES,
                            "description": "Cut-outs, each a polygon strictly inside the outer polygon and clear of the others",
                            "items": ring
                        }
                    },
                    "required": ["outer"]
                },
                "priority": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": u32::MAX,
                    "description": "Copper zone fill priority; a higher priority fills first where zones overlap"
                },
                "name": { "type": "string", "description": "Zone name, as pcbnew's zone properties show it; an empty string clears it" }
            },
            "required": ["board", "uuid", "revision"],
            "anyOf": [
                { "required": ["outline"] },
                { "required": ["priority"] },
                { "required": ["name"] }
            ]
        }),
        |args, ctx| async move { handle_edit_zone(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)
}

// ─── Request ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Outline {
    outer: Ring,
    holes: Vec<Ring>,
}

#[derive(Debug, Clone)]
struct EditRequest {
    uuid: String,
    revision: String,
    outline: Option<Outline>,
    priority: Option<u32>,
    name: Option<String>,
}

fn parse_request(args: &Value) -> Result<EditRequest, CallToolResult> {
    let text = |field: &str| match args.get(field) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value.clone()),
        _ => Err(invalid_arg(field, "missing or not a nonempty string")),
    };
    let uuid = text("uuid")?;
    let revision = text("revision")?;
    let outline = match args.get("outline") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_outline(value)?),
    };
    let priority =
        match args.get("priority") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(raw) => Some(u32::try_from(raw).map_err(|_| {
                    invalid_arg("priority", &format!("must be at most {}", u32::MAX))
                })?),
                None => {
                    return Err(invalid_arg(
                        "priority",
                        "must be a non-negative whole number",
                    ))
                }
            },
        };
    let name = match args.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(invalid_arg("name", "must be a string")),
    };
    if outline.is_none() && priority.is_none() && name.is_none() {
        return Err(invalid_arg(
            "outline",
            "give at least one of outline, priority or name to change",
        ));
    }
    Ok(EditRequest {
        uuid,
        revision,
        outline,
        priority,
        name,
    })
}

fn parse_outline(value: &Value) -> Result<Outline, CallToolResult> {
    let Some(object) = value.as_object() else {
        return Err(invalid_arg(
            "outline",
            "must be an object with an 'outer' polygon",
        ));
    };
    let outer = parse_ring(object.get("outer").unwrap_or(&Value::Null), "outline.outer")?;
    let holes = match object.get("holes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_HOLES {
                return Err(invalid_arg(
                    "outline.holes",
                    &format!("at most {MAX_HOLES} holes are accepted"),
                ));
            }
            items
                .iter()
                .enumerate()
                .map(|(index, ring)| parse_ring(ring, &format!("outline.holes[{index}]")))
                .collect::<Result<Vec<_>, _>>()?
        }
        Some(_) => return Err(invalid_arg("outline.holes", "must be an array of polygons")),
    };
    for (index, hole) in holes.iter().enumerate() {
        let field = format!("outline.holes[{index}]");
        if rings_touch(&outer, hole) {
            return Err(invalid_arg(
                &field,
                "touches or crosses the outer polygon; a hole must lie strictly inside it",
            ));
        }
        if hole
            .iter()
            .any(|&point| point_in_ring(point, &outer) != Some(true))
        {
            return Err(invalid_arg(
                &field,
                "is not strictly inside the outer polygon",
            ));
        }
        for (other_index, other) in holes.iter().enumerate().take(index) {
            if rings_touch(hole, other)
                || point_in_ring(hole[0], other) == Some(true)
                || point_in_ring(other[0], hole) == Some(true)
            {
                return Err(invalid_arg(
                    &field,
                    &format!("overlaps outline.holes[{other_index}]; holes must be disjoint"),
                ));
            }
        }
    }
    Ok(Outline { outer, holes })
}

fn parse_ring(value: &Value, field: &str) -> Result<Ring, CallToolResult> {
    let Some(items) = value.as_array() else {
        return Err(invalid_arg(field, "must be an array of {x, y} points"));
    };
    if items.len() > MAX_RING_POINTS {
        return Err(invalid_arg(
            field,
            &format!("at most {MAX_RING_POINTS} vertices are accepted"),
        ));
    }
    let mut ring = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(point) = item.as_object() else {
            return Err(invalid_arg(
                &format!("{field}[{index}]"),
                "must be an object with numeric 'x' and 'y'",
            ));
        };
        let x = parse_mm_coord(
            point.get("x").unwrap_or(&Value::Null),
            &format!("{field}[{index}].x"),
        )?;
        let y = parse_mm_coord(
            point.get("y").unwrap_or(&Value::Null),
            &format!("{field}[{index}].y"),
        )?;
        ring.push((x, y));
    }
    if ring.len() >= 4 && ring.first() == ring.last() {
        ring.pop();
    }
    if ring.len() < 3 {
        return Err(invalid_arg(field, "a polygon needs at least 3 vertices"));
    }
    if ring.windows(2).any(|pair| pair[0] == pair[1]) || ring.first() == ring.last() {
        return Err(invalid_arg(
            field,
            "polygon contains consecutive duplicate vertices",
        ));
    }
    if twice_signed_area(&ring) == 0 {
        return Err(invalid_arg(
            field,
            "polygon has zero area (collinear or coincident vertices)",
        ));
    }
    if !ring_is_simple(&ring) {
        return Err(invalid_arg(
            field,
            "polygon intersects itself; KiCad cannot fill a self-intersecting outline",
        ));
    }
    Ok(ring)
}

// ─── Polygon geometry (integer nanometres) ───────────────────────────────────

fn orientation(a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> i8 {
    let value = (b.0 as i128 - a.0 as i128) * (c.1 as i128 - a.1 as i128)
        - (b.1 as i128 - a.1 as i128) * (c.0 as i128 - a.0 as i128);
    value.signum() as i8
}

fn on_segment(a: (i64, i64), b: (i64, i64), p: (i64, i64)) -> bool {
    p.0 >= a.0.min(b.0) && p.0 <= a.0.max(b.0) && p.1 >= a.1.min(b.1) && p.1 <= a.1.max(b.1)
}

/// Whether segments `ab` and `cd` share any point, endpoints included.
fn segments_touch(a: (i64, i64), b: (i64, i64), c: (i64, i64), d: (i64, i64)) -> bool {
    let (o1, o2, o3, o4) = (
        orientation(a, b, c),
        orientation(a, b, d),
        orientation(c, d, a),
        orientation(c, d, b),
    );
    if o1 != o2 && o3 != o4 && o1 != 0 && o2 != 0 && o3 != 0 && o4 != 0 {
        return true;
    }
    (o1 == 0 && on_segment(a, b, c))
        || (o2 == 0 && on_segment(a, b, d))
        || (o3 == 0 && on_segment(c, d, a))
        || (o4 == 0 && on_segment(c, d, b))
}

fn edges(ring: &[(i64, i64)]) -> impl Iterator<Item = ((i64, i64), (i64, i64))> + '_ {
    (0..ring.len()).map(move |index| (ring[index], ring[(index + 1) % ring.len()]))
}

/// No two edges meet except neighbours at their shared vertex, and no
/// neighbours fold back over each other.
fn ring_is_simple(ring: &[(i64, i64)]) -> bool {
    let count = ring.len();
    for i in 0..count {
        let (a, b) = (ring[i], ring[(i + 1) % count]);
        // The next edge shares `b`: it only overlaps when it doubles back.
        let c = ring[(i + 2) % count];
        if orientation(a, b, c) == 0 {
            let dot = (a.0 as i128 - b.0 as i128) * (c.0 as i128 - b.0 as i128)
                + (a.1 as i128 - b.1 as i128) * (c.1 as i128 - b.1 as i128);
            if dot > 0 {
                return false;
            }
        }
        for j in (i + 2)..count {
            // The last edge neighbours the first one.
            if i == 0 && j == count - 1 {
                continue;
            }
            let (c, d) = (ring[j], ring[(j + 1) % count]);
            if segments_touch(a, b, c, d) {
                return false;
            }
        }
    }
    true
}

fn rings_touch(left: &[(i64, i64)], right: &[(i64, i64)]) -> bool {
    edges(left).any(|(a, b)| edges(right).any(|(c, d)| segments_touch(a, b, c, d)))
}

/// `Some(true)` strictly inside, `Some(false)` strictly outside, `None` on
/// the boundary.
fn point_in_ring(point: (i64, i64), ring: &[(i64, i64)]) -> Option<bool> {
    let mut inside = false;
    for (a, b) in edges(ring) {
        if orientation(a, b, point) == 0 && on_segment(a, b, point) {
            return None;
        }
        if (a.1 > point.1) != (b.1 > point.1) {
            // x of the edge at the point's y, compared without division.
            let lhs = (point.0 as i128 - a.0 as i128) * (b.1 as i128 - a.1 as i128);
            let rhs = (b.0 as i128 - a.0 as i128) * (point.1 as i128 - a.1 as i128);
            let crosses = if b.1 > a.1 { lhs < rhs } else { lhs > rhs };
            if crosses {
                inside = !inside;
            }
        }
    }
    Some(inside)
}

// ─── Zone message helpers ─────────────────────────────────────────────────────

fn ring_polyline(ring: &[(i64, i64)]) -> PolyLine {
    PolyLine {
        nodes: ring
            .iter()
            .map(|&(x, y)| PolyLineNode {
                geometry: Some(Geometry::Point(Vector2 { x_nm: x, y_nm: y })),
            })
            .collect(),
        closed: true,
    }
}

fn outline_polyset(outline: &Outline) -> PolySet {
    PolySet {
        polygons: vec![PolygonWithHoles {
            outline: Some(ring_polyline(&outline.outer)),
            holes: outline
                .holes
                .iter()
                .map(|hole| ring_polyline(hole))
                .collect(),
        }],
    }
}

fn polyline_ring(line: &PolyLine) -> Option<Ring> {
    line.nodes
        .iter()
        .map(|node| match node.geometry.as_ref() {
            Some(Geometry::Point(point)) => Some((point.x_nm, point.y_nm)),
            _ => None,
        })
        .collect()
}

/// The zone's outline as one polygon with holes, when it is one made only of
/// points. A multi-polygon outline or one with arcs is `None`.
fn zone_outline(zone: &Zone) -> Option<Outline> {
    let set = zone.outline.as_ref()?;
    let [polygon] = set.polygons.as_slice() else {
        return None;
    };
    Some(Outline {
        outer: polyline_ring(polygon.outline.as_ref()?)?,
        holes: polygon
            .holes
            .iter()
            .map(polyline_ring)
            .collect::<Option<Vec<_>>>()?,
    })
}

/// Same outline up to where each ring starts and its direction, and the
/// order of the holes.
fn same_outline(expected: &Outline, actual: &Outline) -> bool {
    if !same_closed_polygon(&expected.outer, &actual.outer)
        || expected.holes.len() != actual.holes.len()
    {
        return false;
    }
    let mut unmatched: Vec<&Ring> = actual.holes.iter().collect();
    for hole in &expected.holes {
        match unmatched
            .iter()
            .position(|candidate| same_closed_polygon(hole, candidate))
        {
            Some(index) => {
                unmatched.remove(index);
            }
            None => return false,
        }
    }
    true
}

fn outline_json(outline: &Outline) -> Value {
    let ring = |ring: &Ring| {
        ring.iter()
            .map(|&(x, y)| json!({"x": nm_to_mm(x), "y": nm_to_mm(y)}))
            .collect::<Vec<_>>()
    };
    json!({
        "outer": ring(&outline.outer),
        "holes": outline.holes.iter().map(ring).collect::<Vec<_>>(),
        "point_count": outline.outer.len(),
        "hole_count": outline.holes.len(),
    })
}

/// Everything in the message an edit must leave alone: the zone with its
/// outline, name, priority and fill taken out. KiCad may rebuild the fill
/// when it pushes the commit.
fn invariant_part(zone: &Zone) -> Zone {
    let mut zone = zone.clone();
    zone.outline = None;
    zone.name.clear();
    zone.priority = 0;
    zone.filled = false;
    zone.filled_polygons.clear();
    zone
}

/// The top-level message fields that differ between `expected` and `actual`.
fn differing_fields(expected: &Zone, actual: &Zone) -> Vec<&'static str> {
    let mut fields = Vec::new();
    let mut check = |name: &'static str, same: bool| {
        if !same {
            fields.push(name);
        }
    };
    check("id", expected.id == actual.id);
    check("type", expected.r#type == actual.r#type);
    check("layers", expected.layers == actual.layers);
    check("settings", expected.settings == actual.settings);
    check("border", expected.border == actual.border);
    check("locked", expected.locked == actual.locked);
    check(
        "layer_properties",
        expected.layer_properties == actual.layer_properties,
    );
    check("parent", expected.parent == actual.parent);
    fields
}

fn decode_single_zone(items: &[prost_types::Any], uuid: &str) -> Result<Zone, String> {
    let [item] = items else {
        return Err(format!(
            "KiCad returned {} item(s) for zone '{uuid}', expected 1",
            items.len()
        ));
    };
    if !builders::any_is(item, ZONE_TYPE_URL) {
        return Err(format!(
            "KiCad returned '{}' for zone '{uuid}', not a zone",
            item.type_url
        ));
    }
    let zone = Zone::decode(item.value.as_slice())
        .map_err(|error| format!("KiCad returned an unreadable zone '{uuid}': {error}"))?;
    if zone.id.as_ref().map(|id| id.value.as_str()) != Some(uuid) {
        return Err(format!("KiCad answered zone '{uuid}' with another item"));
    }
    Ok(zone)
}

fn zone_row(record_json: Value, zone: &Zone) -> Value {
    let mut row = record_json;
    row["name"] = json!(zone.name);
    row["priority"] = json!(zone.priority);
    row["outline"] = zone_outline(zone).map_or(Value::Null, |outline| outline_json(&outline));
    row
}

// ─── Board text ───────────────────────────────────────────────────────────────

fn top_level_zone<'a>(tree: &'a SexpNode, uuid: &str) -> Option<&'a SexpNode> {
    tree.children()
        .unwrap_or_default()
        .iter()
        .skip(1)
        .find(|node| node.head() == Some("zone") && node.find_str("uuid") == Some(uuid))
}

/// `node` without its direct children whose heads `drop` names.
fn without_children(node: &SexpNode, drop: &[&str]) -> SexpNode {
    match node {
        SexpNode::List(children) => SexpNode::List(
            children
                .iter()
                .filter(|child| child.head().is_none_or(|head| !drop.contains(&head)))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `node` without the nodes whose heads `drop` names, at any depth.
fn stripped(node: &SexpNode, drop: &[&str]) -> SexpNode {
    match node {
        SexpNode::List(children) => SexpNode::List(
            children
                .iter()
                .filter(|child| child.head().is_none_or(|head| !drop.contains(&head)))
                .map(|child| stripped(child, drop))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// What the board text `after` the commit holds that an edit of zone `uuid`
/// does not explain, as paths. The target may differ only in its outline,
/// fill, name and priority; every other block only in a zone fill KiCad may
/// rebuild on the push. Zones without a UUID are KiCad's generated teardrops.
fn board_text_changes(before: &str, after: &str, uuid: &str) -> anyhow::Result<Vec<String>> {
    let split = |text: &str| -> anyhow::Result<(BTreeMap<String, SexpNode>, Vec<SexpNode>)> {
        let tree = copperpour_sexp::parse_sexp(text)?;
        let (mut blocks, mut rest) = (BTreeMap::new(), Vec::new());
        for node in tree.children().unwrap_or_default().iter().skip(1) {
            match node.find_str("uuid") {
                Some(id) => {
                    let node = if id == uuid && node.head() == Some("zone") {
                        without_children(node, &EDITED_HEADS)
                    } else {
                        stripped(node, &["filled_polygon"])
                    };
                    blocks.insert(id.to_string(), node);
                }
                None if node.head() == Some("zone") => {}
                None => rest.push(node.clone()),
            }
        }
        Ok((blocks, rest))
    };
    let ((blocks, rest), (blocks_after, rest_after)) = (split(before)?, split(after)?);
    let mut paths = Vec::new();
    let ids: BTreeSet<&String> = blocks.keys().chain(blocks_after.keys()).collect();
    for id in ids {
        match (blocks.get(id), blocks_after.get(id)) {
            (Some(was), Some(now)) => diff_nodes("kicad_pcb", was, now, &mut paths),
            (Some(was), None) => paths.push(format!(
                "kicad_pcb/{}[{id}] is gone",
                was.head().unwrap_or("?")
            )),
            (None, Some(now)) => paths.push(format!(
                "kicad_pcb/{}[{id}] appeared",
                now.head().unwrap_or("?")
            )),
            (None, None) => {}
        }
    }
    if rest.len() != rest_after.len() {
        paths.push("kicad_pcb: its nodes without a uuid changed in number".into());
    } else {
        for (was, now) in rest.iter().zip(&rest_after) {
            diff_nodes("kicad_pcb", was, now, &mut paths);
        }
    }
    Ok(paths)
}

// ─── Live execution ───────────────────────────────────────────────────────────

enum LiveOutcome {
    Refused(CallToolResult),
    Unchanged {
        record: Value,
        revision: String,
    },
    Uncertain {
        reason: String,
        observed: Option<Value>,
    },
    Applied(Box<Applied>),
}

struct Applied {
    changed: Vec<&'static str>,
    previous: Value,
    zone: Value,
    refill_accepted: bool,
    board_ready_after_refill: bool,
    zone_present_after_refill: Option<bool>,
    unrelated_zones_preserved: Option<bool>,
    copper_zones_filled: Option<bool>,
    revision: Option<String>,
    diagnostic: Option<String>,
}

fn stale(uuid: &str, reason: &str) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::StaleTarget {
            target: uuid.to_string(),
            reason: reason.to_string(),
        },
        format!(
            "edit_zone refused for UUID '{uuid}': {reason}. Nothing was written. Run list_zones \
             again and retry with its current revision."
        ),
    )
}

fn blocked(uuid: &str, reasons: Vec<String>) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::PlanBlocked {
            operation: TOOL.to_string(),
            reasons: reasons.clone(),
        },
        format!(
            "edit_zone refused for zone '{uuid}': {}. Nothing was written.",
            reasons.join("; ")
        ),
    )
}

fn execute_live(
    client: &KiCadIpcClient,
    document: DocumentSpecifier,
    board_path: &Path,
    request: &EditRequest,
    settle_delay: Duration,
) -> anyhow::Result<LiveOutcome> {
    let uuid = request.uuid.as_str();
    let (initial, snapshot) =
        zones::live_inventory_with_snapshot(client, document.clone(), board_path)?;
    if initial.revision != request.revision {
        return Ok(LiveOutcome::Refused(stale(
            uuid,
            "the live board changed since list_zones, or the revision was not list_zones' ipc \
             revision of this board",
        )));
    }
    let Some(record) = initial.zones.iter().find(|zone| zone.uuid == uuid) else {
        let known = initial
            .zones
            .iter()
            .filter(|zone| matches!(zone.kind, ZoneKind::Copper | ZoneKind::RuleArea))
            .count();
        return Ok(LiveOutcome::Refused(invalid_arg(
            "uuid",
            &format!(
                "no zone or rule area '{uuid}' on this board; list_zones lists {known} at this \
                 revision"
            ),
        )));
    };
    match &record.kind {
        ZoneKind::Copper | ZoneKind::RuleArea => {}
        ZoneKind::Unsupported(kind) => {
            return Ok(LiveOutcome::Refused(invalid_arg(
                "uuid",
                &format!("zone '{uuid}' is a {kind} zone, which edit_zone does not edit"),
            )))
        }
    }
    if request.priority.is_some() && record.kind == ZoneKind::RuleArea {
        return Ok(LiveOutcome::Refused(invalid_arg(
            "priority",
            &format!(
                "zone '{uuid}' is a rule area, which has no fill priority; change only its \
                 outline or name"
            ),
        )));
    }

    let tree = copperpour_sexp::parse_sexp(&snapshot)?;
    let Some(block) = top_level_zone(&tree, uuid) else {
        anyhow::bail!("KiCad's board text has no zone '{uuid}' although its zone list does");
    };
    let mut reasons = Vec::new();
    if super::pcb_item_transform::zone_locked(&tree, uuid) == Some(true) {
        reasons.push(
            "the zone is locked; KiCad's zone message carries no lock state, so an update \
             would unlock it. Unlock it in KiCad first"
                .to_string(),
        );
    }
    reasons.extend(super::pcb_item_transform::api_losses(block));
    if !reasons.is_empty() {
        return Ok(LiveOutcome::Refused(blocked(uuid, reasons)));
    }

    let before = match decode_single_zone(
        &client.get_items_by_id_in(document.clone(), &[uuid.to_string()])?,
        uuid,
    ) {
        Ok(zone) => zone,
        Err(reason) => anyhow::bail!("{reason}"),
    };
    let expected_kind = match record.kind {
        ZoneKind::Copper => ZoneType::ZtCopper,
        _ => ZoneType::ZtRuleArea,
    };
    anyhow::ensure!(
        before.r#type == expected_kind as i32,
        "KiCad's zone message for '{uuid}' disagrees with its zone list about the zone's kind"
    );
    let before_outline = zone_outline(&before);
    if request.outline.is_some() && before_outline.is_none() {
        // Replacing an outline that is not one point polygon would change
        // more than the caller can see in list_zones.
        return Ok(LiveOutcome::Refused(blocked(
            uuid,
            vec![
                "the zone's current outline is not a single polygon of straight edges, so \
                 replacing it could drop parts the request does not name"
                    .to_string(),
            ],
        )));
    }

    let mut after = before.clone();
    let mut changed = Vec::new();
    if let Some(outline) = &request.outline {
        if before_outline
            .as_ref()
            .is_none_or(|current| !same_outline(outline, current))
        {
            after.outline = Some(outline_polyset(outline));
            changed.push("outline");
        }
    }
    if let Some(priority) = request.priority {
        if priority != before.priority {
            after.priority = priority;
            changed.push("priority");
        }
    }
    if let Some(name) = &request.name {
        if *name != before.name {
            after.name = name.clone();
            changed.push("name");
        }
    }
    let previous = json!({
        "name": before.name,
        "priority": before.priority,
        "outline": before_outline.as_ref().map_or(Value::Null, outline_json),
    });
    if changed.is_empty() {
        return Ok(LiveOutcome::Unchanged {
            record: zone_row(zones::zone_json(record), &before),
            revision: initial.revision,
        });
    }

    let packed = builders::pack_any(&after, ZONE_TYPE_URL);
    let mut prewrite_refusal = None;
    let commit = client.run_commit_recovering_in(document.clone(), UNDO_DESCRIPTION, |scoped| {
        // The prewrite gate: the revision again, now that the commit is open.
        let current = zones::live_inventory(scoped, document.clone(), board_path)?;
        if current.revision != request.revision {
            prewrite_refusal = Some(stale(
                uuid,
                "the live board changed before the KiCad commit opened",
            ));
            anyhow::bail!("zone observation became stale before the KiCad edit commit");
        }
        scoped.update_items_in(document.clone(), vec![packed])
    });
    if let Some(result) = prewrite_refusal {
        return match commit {
            Err(error) if error.downcast_ref::<IpcOutcomeUnknown>().is_some() => Err(error),
            Err(_) => Ok(LiveOutcome::Refused(result)),
            Ok(()) => Err(anyhow::anyhow!(
                "stale zone gate unexpectedly committed without editing"
            )),
        };
    }
    commit?;

    // Read back the message by UUID.
    let observed = match client
        .get_items_by_id_in(document.clone(), &[uuid.to_string()])
        .map_err(|error| format!("post-commit readback failed: {error:#}"))
        .and_then(|items| decode_single_zone(&items, uuid))
    {
        Ok(zone) => zone,
        Err(reason) => {
            return Ok(LiveOutcome::Uncertain {
                reason,
                observed: None,
            })
        }
    };
    let observed_row = zone_row(zones::zone_json(record), &observed);
    let mut mismatches = Vec::new();
    let expected_outline = request.outline.clone().or(before_outline);
    match (expected_outline.as_ref(), zone_outline(&observed)) {
        (Some(expected), Some(actual)) if same_outline(expected, &actual) => {}
        _ => mismatches.push("the outline read back differs from the requested one".to_string()),
    }
    if observed.name != after.name {
        mismatches.push(format!(
            "name read back {:?}, expected {:?}",
            observed.name, after.name
        ));
    }
    if observed.priority != after.priority {
        mismatches.push(format!(
            "priority read back {}, expected {}",
            observed.priority, after.priority
        ));
    }
    let untouched = differing_fields(&invariant_part(&before), &invariant_part(&observed));
    if !untouched.is_empty() {
        mismatches.push(format!(
            "fields not requested changed: {}",
            untouched.join(", ")
        ));
    }
    if !mismatches.is_empty() {
        return Ok(LiveOutcome::Uncertain {
            reason: format!(
                "KiCad's read-back did not match the edit: {}",
                mismatches.join("; ")
            ),
            observed: Some(observed_row),
        });
    }
    match client
        .save_document_to_string_in(document.clone())
        .and_then(|text| board_text_changes(&snapshot, &text, uuid))
    {
        Ok(paths) if paths.is_empty() => {}
        Ok(paths) => {
            return Ok(LiveOutcome::Uncertain {
                reason: format!(
                    "the board text changed besides the edit: {}; one undo in KiCad reverses \
                     the commit",
                    paths.join("; ")
                ),
                observed: Some(observed_row),
            })
        }
        Err(error) => {
            return Ok(LiveOutcome::Uncertain {
                reason: format!("the board text cannot be compared after the commit: {error:#}"),
                observed: Some(observed_row),
            })
        }
    }

    let refill = client.refill_zones_in(document.clone());
    if refill.is_ok() && !settle_delay.is_zero() {
        std::thread::sleep(settle_delay);
    }
    let settled = zones::read_settled_inventory(REFILL_POLL_TIMEOUT, || {
        zones::live_inventory(client, document.clone(), board_path)
    });
    Ok(LiveOutcome::Applied(Box::new(applied(
        &initial,
        uuid,
        &after,
        changed,
        previous,
        observed_row,
        refill,
        settled,
    ))))
}

#[allow(clippy::too_many_arguments)]
fn applied(
    before: &ZoneInventory,
    uuid: &str,
    after: &Zone,
    changed: Vec<&'static str>,
    previous: Value,
    zone: Value,
    refill: anyhow::Result<()>,
    settled: anyhow::Result<ZoneInventory>,
) -> Applied {
    let refill_accepted = refill.is_ok();
    let refill_error = refill
        .err()
        .map(|error| format!("edited, but zone refill failed: {error:#}"));
    match settled {
        Ok(inventory) => {
            let target = inventory.zones.iter().find(|zone| zone.uuid == uuid);
            let present = target.is_some_and(|zone| zone.name == after.name);
            let expected: BTreeSet<_> = before
                .zones
                .iter()
                .filter(|zone| zone.uuid != uuid)
                .map(zones::zone_invariant)
                .collect();
            let actual: BTreeSet<_> = inventory
                .zones
                .iter()
                .filter(|zone| zone.uuid != uuid)
                .map(zones::zone_invariant)
                .collect();
            let preserved = expected == actual;
            let filled = inventory
                .zones
                .iter()
                .filter(|zone| zone.kind == ZoneKind::Copper)
                .all(|zone| zone.filled == Some(true));
            let diagnostic = refill_error
                .or_else(|| {
                    (!present)
                        .then(|| format!("zone '{uuid}' is missing or renamed after the refill"))
                })
                .or_else(|| {
                    (!preserved).then(|| "other zones changed during the edit or refill".into())
                })
                .or_else(|| {
                    (!filled).then(|| {
                        "KiCad did not report every copper zone as filled after the refill".into()
                    })
                });
            Applied {
                changed,
                previous,
                zone,
                refill_accepted,
                board_ready_after_refill: true,
                zone_present_after_refill: Some(present),
                unrelated_zones_preserved: Some(preserved),
                copper_zones_filled: Some(filled),
                revision: Some(inventory.revision),
                diagnostic,
            }
        }
        Err(error) => Applied {
            changed,
            previous,
            zone,
            refill_accepted,
            board_ready_after_refill: false,
            zone_present_after_refill: None,
            unrelated_zones_preserved: None,
            copper_zones_filled: None,
            revision: None,
            diagnostic: Some(refill_error.unwrap_or_else(|| {
                format!("edited, but the post-refill zone inventory could not be read: {error:#}")
            })),
        },
    }
}

// ─── Results ──────────────────────────────────────────────────────────────────

fn with_outcome(
    result: CallToolResult,
    status: OutcomeStatus,
    target: &str,
    source: &str,
) -> CallToolResult {
    let complete = status == OutcomeStatus::Complete;
    let retry = match status {
        OutcomeStatus::Complete => None,
        OutcomeStatus::Failed => Some(outcome::retry_whole_request()),
        OutcomeStatus::Partial | OutcomeStatus::Uncertain => Some(outcome::inspect_before_retry()),
    };
    outcome::attach(
        result,
        outcome::summary(
            status,
            target,
            source,
            1,
            usize::from(complete),
            usize::from(!complete),
            retry,
        ),
    )
}

fn uncertain_result(
    target: &str,
    uuid: &str,
    reason: String,
    observed: Option<Value>,
) -> CallToolResult {
    let mut result = CallToolResult::error_kind(
        ToolErrorKind::MutationOutcomeUncertain {
            operation: TOOL.to_string(),
            path: target.to_string(),
            reason: format!("zone '{uuid}': {reason}"),
        },
        format!(
            "edit_zone committed on KiCad, but could not prove the result for zone '{uuid}': \
             {reason}. Inspect the live board (list_zones) before retrying."
        ),
    );
    if let Some(observed) = observed {
        result = outcome::extend(result, json!({ "uuid": uuid, "zone": observed }));
    }
    with_outcome(result, OutcomeStatus::Uncertain, target, "ipc")
}

fn applied_result(board_path: &Path, applied: Applied) -> CallToolResult {
    let target = board_path.display().to_string();
    let refill_completed = applied.refill_accepted
        && applied.board_ready_after_refill
        && applied.zone_present_after_refill == Some(true)
        && applied.unrelated_zones_preserved == Some(true)
        && applied.copper_zones_filled == Some(true);
    let status = if refill_completed {
        OutcomeStatus::Complete
    } else {
        OutcomeStatus::Partial
    };
    let result = CallToolResult::json(&json!({
        "success": refill_completed,
        "applied": true,
        "changed": applied.changed,
        "readback_verified": true,
        "other_settings_preserved": true,
        "refill_request_accepted": applied.refill_accepted,
        "refill_completed": refill_completed,
        "board_ready_after_refill": applied.board_ready_after_refill,
        "zone_present_after_refill": applied.zone_present_after_refill,
        "unrelated_zones_preserved": applied.unrelated_zones_preserved,
        "copper_zones_filled": applied.copper_zones_filled,
        "zone": applied.zone,
        "previous": applied.previous,
        "revision": applied.revision,
        "source": "ipc_readback",
        "board": board_path,
        "undo": format!(
            "One KiCad undo step ('{UNDO_DESCRIPTION}') restores the zone. The board was not saved."
        ),
        "diagnostic": applied.diagnostic,
    }));
    with_outcome(result, status, &target, "ipc_readback")
}

async fn handle_edit_zone(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let fallback_target = args["board"]
        .as_str()
        .unwrap_or("unknown board")
        .to_string();
    let board_path = match zones::canonical_board(args) {
        Ok(path) => path,
        Err(result) => {
            return Ok(with_outcome(
                result,
                OutcomeStatus::Failed,
                &fallback_target,
                "pre_ipc",
            ))
        }
    };
    let target = board_path.display().to_string();
    let request = match parse_request(args) {
        Ok(request) => request,
        Err(result) => {
            return Ok(with_outcome(
                result,
                OutcomeStatus::Failed,
                &target,
                "pre_ipc",
            ))
        }
    };
    let uuid = request.uuid.clone();
    let path = board_path.clone();
    let live = with_bound_board_ipc_classified(ctx, &board_path, move |client, document| {
        execute_live(client, document, &path, &request, REFILL_SETTLE_DELAY)
    })
    .await?;
    Ok(match live {
        Ok(BoardBinding::Bound(LiveOutcome::Refused(result))) => {
            with_outcome(result, OutcomeStatus::Failed, &target, "ipc")
        }
        Ok(BoardBinding::Bound(LiveOutcome::Unchanged { record, revision })) => with_outcome(
            CallToolResult::json(&json!({
                "success": true,
                "applied": false,
                "unchanged": true,
                "changed": [],
                "zone": record,
                "revision": revision,
                "source": "ipc",
                "board": board_path,
                "note": "the zone already has every requested value; nothing was sent to KiCad",
            })),
            OutcomeStatus::Complete,
            &target,
            "ipc",
        ),
        Ok(BoardBinding::Bound(LiveOutcome::Uncertain { reason, observed })) => {
            uncertain_result(&target, &uuid, reason, observed)
        }
        Ok(BoardBinding::Bound(LiveOutcome::Applied(applied))) => {
            applied_result(&board_path, *applied)
        }
        Ok(BoardBinding::Unserved { absence, message }) => with_outcome(
            crate::tools::ipc_unserved_result(absence, &message),
            OutcomeStatus::Failed,
            &target,
            "ipc",
        ),
        Err(failure) => {
            let uncertain = matches!(
                failure,
                copperpour_ipc::IpcFailure::Uncertain(_)
                    | copperpour_ipc::IpcFailure::ItemRejected {
                        rollback: copperpour_ipc::client::ItemRejectionRollback::Unconfirmed,
                        ..
                    }
            );
            with_outcome(
                ipc_failure_result(failure),
                if uncertain {
                    OutcomeStatus::Uncertain
                } else {
                    OutcomeStatus::Failed
                },
                &target,
                "ipc",
            )
        }
    })
}

#[cfg(test)]
#[path = "pcb_board_zone_edit_tests.rs"]
mod tests;
