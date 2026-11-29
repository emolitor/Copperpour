//! Try re-routing named nets without touching the board: take the live
//! board, leave those nets' copper out of a Specctra export that routes only
//! them, route it with Freerouting, plan the session's import, and compare
//! the result with the copper the nets have now against acceptance criteria.
//! Nothing on the board changes. An accepted trial comes with the
//! `delete_routing` and `apply_copper` arguments that make it real, each
//! revision-bound and read back by its own tool, and the plan that puts the
//! old copper back.

use super::pcb_export::{manifest_with_rules, router_invariant_record};
use super::pcb_routing_delete::{round3, summarize};
use super::pcb_routing_lock::{select, string_set, Item, Picked, Selection};
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::{CallToolResult, ToolContent};
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, ipc_failure_result, with_bound_board_ipc_classified, BoardAccess,
    BoardBinding, ToolContext, ToolDef,
};
use anyhow::Context;
use copperpour_sexp::parse_sexp;
use copperpour_sexp::writer::direct_children_with_tag;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) fn tool() -> ToolDef {
    tool!(
        "plan_net_reroute",
        "Try re-routing named nets on the board open in KiCad, without changing the board. \
         The live board is read with its effective routing rules; the named nets' tracks, arcs \
         and vias are left out of a Specctra export that routes only those nets (every other \
         net keeps its copper as fixed routing and is not routed), Freerouting routes it \
         (router_preset and router_settings as route_specctra_dsn takes them), and the session \
         is planned as plan_specctra_ses_import plans it. The response compares the nets' copper \
         now with the trial's (per net and in total: via count, length, length per layer) and \
         judges the trial against `accept` (by default: every pad of each net joined, no more vias, \
         and at most 15 % + 5 mm more copper). It also gives `apply`: the `delete_routing` \
         arguments that remove the nets' current copper and the `apply_copper` arguments that \
         create the trial's, each to be run dry first and applied with its own revision, and \
         `restore_plan`, the current copper in apply_copper's shape. The DSN, manifest and SES \
         are written to `work_dir` (new; a fresh temporary folder by default). Refused while \
         the board changes during the read, for a net with no pad, when a net's copper includes \
         an arc (apply_copper cannot recreate one), or when the board's custom rules are refused \
         by export_specctra_dsn.",
        json!({
            "type": "object",
            "properties": {
                "board": {"type": "string"},
                "nets": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1},
                    "description": "The nets to rip up and re-route"},
                "router_preset": {"type": "string", "enum": ["keyboard_matrix"],
                    "description": "As route_specctra_dsn's router_preset"},
                "router_settings": {"type": "object", "additionalProperties": true,
                    "description": "As route_specctra_dsn's router_settings, merged onto the preset"},
                "max_passes": {"type": "integer", "minimum": 1, "maximum": 100},
                "optimizer_enabled": {"type": "boolean"},
                "optimize_seconds": {"type": "integer", "minimum": 0, "maximum": 86399},
                "overall_timeout_seconds": {"type": "integer", "minimum": 10, "maximum": 86400},
                "jar_path": {"type": "string"},
                "accept": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "When the trial is accepted, over all the named nets together",
                    "properties": {
                        "require_complete": {"type": "boolean", "default": true,
                            "description": "Freerouting reports no unrouted connection"},
                        "max_via_change": {"type": "integer", "default": 0,
                            "description": "Trial vias minus current vias at most this (-1: at least one fewer)"},
                        "max_length_ratio": {"type": "number", "minimum": 1, "default": 1.15},
                        "length_slack_mm": {"type": "number", "minimum": 0, "default": 5,
                            "description": "Trial length at most current length x max_length_ratio + this"},
                        "max_layer_increase_mm": {"type": "object",
                            "additionalProperties": {"type": "number", "minimum": 0},
                            "description": "Per copper layer, the trial's length there at most the current one plus this"}
                    }
                },
                "work_dir": {"type": "string",
                    "description": "New folder for the DSN, manifest and SES; must not exist"}
            },
            "required": ["board", "nets"]
        }),
        |args, ctx| async move { handle_plan_net_reroute(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)
}

/// When a trial is accepted.
#[derive(Debug, Clone, PartialEq)]
struct Accept {
    require_complete: bool,
    max_via_change: i64,
    max_length_ratio: f64,
    length_slack_mm: f64,
    max_layer_increase_mm: BTreeMap<String, f64>,
}

fn parse_accept(args: &Value) -> Result<Accept, CallToolResult> {
    let mut accept = Accept {
        require_complete: true,
        max_via_change: 0,
        max_length_ratio: 1.15,
        length_slack_mm: 5.0,
        max_layer_increase_mm: BTreeMap::new(),
    };
    let Some(value) = args.get("accept") else {
        return Ok(accept);
    };
    let object = value
        .as_object()
        .ok_or_else(|| invalid_arg("accept", "must be an object"))?;
    for (key, value) in object {
        match key.as_str() {
            "require_complete" => {
                accept.require_complete = value
                    .as_bool()
                    .ok_or_else(|| invalid_arg("accept.require_complete", "must be a boolean"))?;
            }
            "max_via_change" => {
                accept.max_via_change = value
                    .as_i64()
                    .ok_or_else(|| invalid_arg("accept.max_via_change", "must be an integer"))?;
            }
            "max_length_ratio" => {
                accept.max_length_ratio = value
                    .as_f64()
                    .filter(|ratio| ratio.is_finite() && *ratio >= 1.0)
                    .ok_or_else(|| {
                        invalid_arg("accept.max_length_ratio", "must be a number of at least 1")
                    })?;
            }
            "length_slack_mm" => {
                accept.length_slack_mm = value
                    .as_f64()
                    .filter(|slack| slack.is_finite() && *slack >= 0.0)
                    .ok_or_else(|| {
                        invalid_arg("accept.length_slack_mm", "must be a non-negative number")
                    })?;
            }
            "max_layer_increase_mm" => {
                let layers = value.as_object().ok_or_else(|| {
                    invalid_arg("accept.max_layer_increase_mm", "must be an object")
                })?;
                for (layer, cap) in layers {
                    let cap = cap
                        .as_f64()
                        .filter(|cap| cap.is_finite() && *cap >= 0.0)
                        .ok_or_else(|| {
                            invalid_arg(
                                "accept.max_layer_increase_mm",
                                &format!("{layer} must be a non-negative number"),
                            )
                        })?;
                    accept.max_layer_increase_mm.insert(layer.clone(), cap);
                }
            }
            other => {
                return Err(invalid_arg(
                    "accept",
                    &format!("unknown criterion '{other}'"),
                ))
            }
        }
    }
    Ok(accept)
}

/// The board text without the tracks, arcs and vias on `nets`, and how
/// many it left out.
fn without_net_copper(source: &str, nets: &BTreeSet<String>) -> anyhow::Result<(String, usize)> {
    let mut spans = Vec::new();
    for tag in ["segment", "arc", "via"] {
        for (start, end) in direct_children_with_tag(source, "kicad_pcb", tag) {
            let node =
                parse_sexp(&source[start..end]).with_context(|| format!("parse a board {tag}"))?;
            let net = node
                .find("net")
                .and_then(|net| net.get(1))
                .and_then(|name| name.as_str())
                .unwrap_or("");
            if nets.contains(net) {
                spans.push((start, end));
            }
        }
    }
    spans.sort();
    let mut out = String::with_capacity(source.len());
    let mut at = 0;
    for &(start, end) in &spans {
        // Drop the item's own line: the whitespace before it, back to the
        // previous newline.
        let line_start = source[..start]
            .rfind('\n')
            .filter(|newline| source[newline + 1..start].trim().is_empty())
            .unwrap_or(start);
        out.push_str(&source[at..line_start]);
        at = end;
    }
    out.push_str(&source[at..]);
    Ok((out, spans.len()))
}

/// One piece of a net's copper: centre line from a to b (a pad or via has
/// a == b), half its width, and its copper layers.
type CopperItem<'a> = ((f64, f64), (f64, f64), f64, Vec<&'a str>);

/// How the trial's copper joins one net's pads: the pad count and the
/// number of separate groups they fall into (1 when the net is complete).
///
/// Items touch on a shared copper layer when their copper overlaps: a pad
/// is taken as a circle of half its larger size around its anchor, a via
/// as a circle of half its size on every layer, a track as its centre line
/// widened by half its width. A through-hole pad is on both outer layers,
/// an SMD pad on its footprint's side.
fn pad_groups(
    tree: &copperpour_sexp::SexpNode,
    net: &str,
    plan: &crate::specctra_ses::SesImportPlan,
) -> (usize, usize) {
    use copperpour_sexp::board::{footprint_reference, footprints, PcbConnectivityIndex, Side};
    const BOTH: [&str; 2] = ["F.Cu", "B.Cu"];
    let mut pad_radius: BTreeMap<(String, String), f64> = BTreeMap::new();
    for footprint in footprints(tree) {
        let Some(reference) = footprint_reference(footprint) else {
            continue;
        };
        for pad in footprint.find_all("pad") {
            let number = pad
                .get(1)
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let size = pad.find("size");
            let radius = size
                .map(|size| {
                    size.get_f64(1)
                        .unwrap_or(0.0)
                        .max(size.get_f64(2).unwrap_or(0.0))
                        / 2.0
                })
                .unwrap_or(0.0);
            let entry = pad_radius.entry((reference.clone(), number)).or_insert(0.0);
            *entry = entry.max(radius);
        }
    }
    // (centre a, centre b, half width, layers): a pad or via has a == b.
    let mut items: Vec<CopperItem> = Vec::new();
    let index = PcbConnectivityIndex::build(tree);
    let pads = index.pads_of_net(net);
    for pad in pads {
        let radius = pad_radius
            .get(&(pad.reference.clone(), pad.pad_number.clone()))
            .copied()
            .unwrap_or(0.0);
        let layers = if pad.reaches_both_faces {
            BOTH.to_vec()
        } else {
            match pad.layer_side {
                Side::Front => vec!["F.Cu"],
                Side::Back => vec!["B.Cu"],
            }
        };
        items.push((pad.at, pad.at, radius, layers));
    }
    for via in plan.vias.iter().filter(|via| via.net_name == net) {
        let at = (via.x_mm, via.y_mm);
        items.push((at, at, via.size_mm / 2.0, BOTH.to_vec()));
    }
    for track in plan.tracks.iter().filter(|track| track.net_name == net) {
        items.push((
            (track.x1_mm, track.y1_mm),
            (track.x2_mm, track.y2_mm),
            track.width_mm / 2.0,
            vec![track.layer.as_str()],
        ));
    }
    let mut parent: Vec<usize> = (0..items.len()).collect();
    fn find(parent: &mut [usize], mut at: usize) -> usize {
        while parent[at] != at {
            parent[at] = parent[parent[at]];
            at = parent[at];
        }
        at
    }
    for left in 0..items.len() {
        for right in left + 1..items.len() {
            let (a, b) = (&items[left], &items[right]);
            if !a.3.iter().any(|layer| b.3.contains(layer)) {
                continue;
            }
            if segment_distance(a.0, a.1, b.0, b.1) <= a.2 + b.2 + 1e-6 {
                let (x, y) = (find(&mut parent, left), find(&mut parent, right));
                parent[x] = y;
            }
        }
    }
    let groups: BTreeSet<usize> = (0..pads.len()).map(|pad| find(&mut parent, pad)).collect();
    (pads.len(), groups.len())
}

/// The shortest distance between segments a0-a1 and b0-b1 (either may be a
/// point).
fn segment_distance(a0: (f64, f64), a1: (f64, f64), b0: (f64, f64), b1: (f64, f64)) -> f64 {
    fn point_to_segment(p: (f64, f64), s0: (f64, f64), s1: (f64, f64)) -> f64 {
        let (dx, dy) = (s1.0 - s0.0, s1.1 - s0.1);
        let length2 = dx * dx + dy * dy;
        let t = if length2 == 0.0 {
            0.0
        } else {
            (((p.0 - s0.0) * dx + (p.1 - s0.1) * dy) / length2).clamp(0.0, 1.0)
        };
        ((p.0 - s0.0 - t * dx).powi(2) + (p.1 - s0.1 - t * dy).powi(2)).sqrt()
    }
    fn cross(o: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
        (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
    }
    let (d1, d2) = (cross(b0, b1, a0), cross(b0, b1, a1));
    let (d3, d4) = (cross(a0, a1, b0), cross(a0, a1, b1));
    if d1 * d2 < 0.0 && d3 * d4 < 0.0 {
        return 0.0;
    }
    point_to_segment(a0, b0, b1)
        .min(point_to_segment(a1, b0, b1))
        .min(point_to_segment(b0, a0, a1))
        .min(point_to_segment(b1, a0, a1))
}

/// Totals over a per-net figure map (`via_count`, `length_mm`,
/// `length_mm_by_layer`).
fn totals(nets: &Value) -> (i64, f64, BTreeMap<String, f64>) {
    let mut vias = 0;
    let mut length = 0.0;
    let mut by_layer: BTreeMap<String, f64> = BTreeMap::new();
    for net in nets.as_object().into_iter().flat_map(|nets| nets.values()) {
        vias += net["via_count"].as_i64().unwrap_or(0);
        length += net["length_mm"].as_f64().unwrap_or(0.0);
        for (layer, value) in net["length_mm_by_layer"].as_object().into_iter().flatten() {
            *by_layer.entry(layer.clone()).or_default() += value.as_f64().unwrap_or(0.0);
        }
    }
    (vias, length, by_layer)
}

fn totals_json((vias, length, by_layer): &(i64, f64, BTreeMap<String, f64>)) -> Value {
    json!({
        "via_count": vias,
        "length_mm": round3(*length),
        "length_mm_by_layer": by_layer
            .iter()
            .map(|(layer, length)| (layer.clone(), round3(*length)))
            .collect::<BTreeMap<_, _>>(),
    })
}

/// Why the trial fails `accept`; empty when it passes.
fn judge(
    accept: &Accept,
    incomplete: &[String],
    arcs: usize,
    current: &(i64, f64, BTreeMap<String, f64>),
    trial: &(i64, f64, BTreeMap<String, f64>),
) -> Vec<String> {
    let mut reasons = Vec::new();
    if accept.require_complete && !incomplete.is_empty() {
        reasons.push(format!(
            "the trial leaves pads unjoined on {}",
            incomplete.join(", ")
        ));
    }
    if arcs > 0 {
        reasons.push(format!(
            "the session has {arcs} arc(s), which apply_copper cannot create"
        ));
    }
    let via_change = trial.0 - current.0;
    if via_change > accept.max_via_change {
        reasons.push(format!(
            "via count changes by {via_change} ({} -> {}), more than {}",
            current.0, trial.0, accept.max_via_change
        ));
    }
    let length_cap = current.1 * accept.max_length_ratio + accept.length_slack_mm;
    if trial.1 > length_cap {
        reasons.push(format!(
            "length {:.3} mm exceeds {:.3} mm (current {:.3} mm x {} + {} mm)",
            trial.1, length_cap, current.1, accept.max_length_ratio, accept.length_slack_mm
        ));
    }
    for (layer, cap) in &accept.max_layer_increase_mm {
        let now = current.2.get(layer).copied().unwrap_or(0.0);
        let then = trial.2.get(layer).copied().unwrap_or(0.0);
        if then - now > *cap {
            reasons.push(format!(
                "{layer} length grows by {:.3} mm ({now:.3} -> {then:.3}), more than {cap} mm",
                then - now
            ));
        }
    }
    reasons
}

/// The planned session in apply_copper's argument shape.
fn apply_copper_args(board: &Path, plan: &crate::specctra_ses::SesImportPlan) -> Value {
    json!({
        "board": board,
        "tracks": plan.tracks.iter().map(|track| json!({
            "start": {"x": track.x1_mm, "y": track.y1_mm},
            "end": {"x": track.x2_mm, "y": track.y2_mm},
            "layer": track.layer,
            "net": track.net_name,
            "width": track.width_mm,
        })).collect::<Vec<_>>(),
        "vias": plan.vias.iter().map(|via| json!({
            "position": {"x": via.x_mm, "y": via.y_mm},
            "net": via.net_name,
            "drill": via.drill_mm,
            "size": via.size_mm,
        })).collect::<Vec<_>>(),
    })
}

/// The JSON body of a tool result.
fn body(result: &CallToolResult) -> Value {
    result
        .content
        .iter()
        .find_map(|content| match content {
            ToolContent::Text { text } => serde_json::from_str(text).ok(),
            _ => None,
        })
        .unwrap_or(Value::Null)
}

fn refused(reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        ToolErrorKind::HandlerError {
            reason: reason.clone(),
        },
        format!("plan_net_reroute refused: {reason}. The board was not changed."),
    )
}

fn blocked(reasons: Vec<String>) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::PlanBlocked {
            operation: "plan_net_reroute".to_string(),
            reasons: reasons.clone(),
        },
        format!(
            "plan_net_reroute refused: {}. The board was not changed.",
            reasons.join("; ")
        ),
    )
}

/// What the live board gave: its text, its effective routing rules and the
/// named nets' routing items.
type LiveRead = (
    String,
    copperpour_ipc::IpcEffectiveRoutingRules,
    Result<BTreeMap<String, Item>, Vec<String>>,
);

async fn handle_plan_net_reroute(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "board")?;
    let nets = match string_set(args, "nets") {
        Ok(nets) => nets,
        Err(refusal) => return Ok(refusal),
    };
    let accept = match parse_accept(args) {
        Ok(accept) => accept,
        Err(refusal) => return Ok(refusal),
    };
    let work_dir = match args.get("work_dir").and_then(Value::as_str) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::temp_dir().join(format!("copperpour-reroute-{}", fresh_suffix())),
    };
    if work_dir.exists() {
        return Ok(invalid_arg(
            "work_dir",
            &format!("{} already exists; name a new folder", work_dir.display()),
        ));
    }
    let board_path = path
        .canonicalize()
        .with_context(|| format!("resolve board {}", path.display()))?;
    let rules_record = match router_invariant_record(&board_path)? {
        Ok(record) => record,
        Err(refusal) => return Ok(refusal),
    };

    let picked = Picked {
        selection: Selection::Nets(nets.clone()),
        kinds: ["track", "arc", "via"].into_iter().collect(),
    };
    let read = with_bound_board_ipc_classified(ctx, &path, move |client, document| {
        let before = client.save_document_to_string_in(document.clone())?;
        let rules = client.get_effective_routing_rules_in(document.clone())?;
        let items = select(client, &document, &picked)?;
        let after = client.save_document_to_string_in(document)?;
        if before != after {
            anyhow::bail!(
                "KiCad board changed while it was read; retry from a stable editor revision"
            );
        }
        Ok::<LiveRead, anyhow::Error>((before, rules, items))
    })
    .await?;
    let (source, rules, items) = match read {
        Ok(BoardBinding::Bound(read)) => read,
        Ok(BoardBinding::Unserved { absence, message }) => {
            return Ok(crate::tools::ipc_unserved_result(absence, &message))
        }
        Err(failure) => return Ok(ipc_failure_result(failure)),
    };
    let items = match items {
        Ok(items) => items,
        Err(reasons) => return Ok(blocked(reasons)),
    };
    let arcs_now: Vec<String> = items
        .iter()
        .filter(|(_, item)| matches!(item, Item::Arc(_)))
        .map(|(id, _)| id.clone())
        .collect();
    if !arcs_now.is_empty() {
        return Ok(blocked(vec![format!(
            "the nets' copper includes arc(s) [{}], which apply_copper cannot put back",
            arcs_now.join(", ")
        )]));
    }

    let (ripped, left_out) = without_net_copper(&source, &nets)?;
    if left_out != items.len() {
        return Ok(refused(format!(
            "the board text has {left_out} routing item(s) on the nets, KiCad reported {}",
            items.len()
        )));
    }
    let mut snapshot = match crate::specctra::prepare_export(&board_path, &ripped, &rules) {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(refused(format!("Specctra export refused: {error:#}"))),
    };
    if let Err(error) = snapshot.select_routed_nets(Some(&nets), None) {
        return Ok(invalid_arg("nets", &format!("{error:#}")));
    }
    let export = match snapshot.export_rust() {
        Ok(export) => export,
        Err(error) => return Ok(refused(format!("Specctra export refused: {error:#}"))),
    };
    let manifest = manifest_with_rules(&export.manifest, rules_record.as_ref())?;

    std::fs::create_dir_all(&work_dir)
        .with_context(|| format!("create work_dir {}", work_dir.display()))?;
    let dsn_path = work_dir.join("reroute.dsn");
    let manifest_path = work_dir.join("reroute.dsn.copperpour.json");
    let ses_path = work_dir.join("reroute.ses");
    std::fs::write(&dsn_path, &export.dsn)
        .with_context(|| format!("write {}", dsn_path.display()))?;
    std::fs::write(&manifest_path, &manifest)
        .with_context(|| format!("write {}", manifest_path.display()))?;

    let mut route_args = json!({
        "dsn_path": dsn_path,
        "ses_output_path": ses_path,
    });
    let project = board_path.with_extension("kicad_pro");
    if project.is_file() {
        route_args["project_path"] = json!(project);
    }
    for key in [
        "router_preset",
        "router_settings",
        "max_passes",
        "optimizer_enabled",
        "optimize_seconds",
        "overall_timeout_seconds",
        "jar_path",
    ] {
        if let Some(value) = args.get(key) {
            route_args[key] = value.clone();
        }
    }
    let routed = crate::autorouting::freerouting::route_specctra_dsn(&route_args, ctx).await?;
    let routing = body(&routed);
    if routed.is_error {
        return Ok(routed);
    }
    let unrouted = routing["unrouted_connections"].as_u64();
    let ses = std::fs::read_to_string(&ses_path)
        .with_context(|| format!("read {}", ses_path.display()))?;
    let plan = match crate::specctra_ses::parse_import_plan(&board_path, &ripped, &manifest, &ses) {
        Ok(plan) => plan,
        Err(error) => {
            return Ok(refused(format!(
                "the session cannot be imported: {error:#}"
            )))
        }
    };

    let (current_nets, restore_plan, _) = summarize(&items);
    let trial_nets = super::pcb_routing::session_nets(&plan);
    let current = totals(&current_nets);
    let trial = totals(&trial_nets);
    let ripped_tree = parse_sexp(&ripped).context("parse the board without the nets' copper")?;
    let mut completeness = BTreeMap::new();
    let mut incomplete = Vec::new();
    for net in &nets {
        let (pads, groups) = pad_groups(&ripped_tree, net, &plan);
        if groups > 1 {
            incomplete.push(net.clone());
        }
        completeness.insert(net.clone(), json!({"pads": pads, "pad_groups": groups}));
    }
    let reasons = judge(&accept, &incomplete, plan.arcs.len(), &current, &trial);
    let change_by_layer: BTreeMap<String, f64> = current
        .2
        .keys()
        .chain(trial.2.keys())
        .map(|layer| {
            let now = current.2.get(layer).copied().unwrap_or(0.0);
            let then = trial.2.get(layer).copied().unwrap_or(0.0);
            (layer.clone(), round3(then - now))
        })
        .collect();
    let uuids: Vec<&String> = items.keys().collect();
    Ok(CallToolResult::json(&json!({
        "success": true,
        "dry_run": true,
        "board": board_path,
        "nets": nets,
        "source_sha256": crate::hex::sha256_hex(source.as_bytes()),
        "work_dir": work_dir,
        "dsn_path": dsn_path,
        "manifest_path": manifest_path,
        "ses_path": ses_path,
        "routing": {
            "unrouted_connections": unrouted,
            "completeness": completeness,
            "router_preset": args.get("router_preset"),
            "ignored_net_classes": routing["ignored_net_classes"],
            "freerouting": routing,
        },
        "current": {"nets": current_nets, "total": totals_json(&current)},
        "trial": {"nets": trial_nets, "total": totals_json(&trial)},
        "change": {
            "via_count": trial.0 - current.0,
            "length_mm": round3(trial.1 - current.1),
            "length_mm_by_layer": change_by_layer,
        },
        "acceptance": {
            "accepted": reasons.is_empty(),
            "reasons": reasons,
            "criteria": {
                "require_complete": accept.require_complete,
                "max_via_change": accept.max_via_change,
                "max_length_ratio": accept.max_length_ratio,
                "length_slack_mm": accept.length_slack_mm,
                "max_layer_increase_mm": accept.max_layer_increase_mm,
            },
        },
        "apply": {
            "delete_routing": {"board": board_path, "uuids": uuids, "include_locked": true},
            "apply_copper": apply_copper_args(&board_path, &plan),
        },
        "restore_plan": restore_plan,
    })))
}

/// A short suffix for a fresh temporary folder name.
pub(crate) fn fresh_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

#[cfg(test)]
#[path = "pcb_net_reroute_tests.rs"]
mod tests;
