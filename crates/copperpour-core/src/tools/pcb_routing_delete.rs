//! Delete existing routing (tracks, arcs and vias) in one revision-bound live
//! commit, returning what was deleted, per net, and a plan that recreates it
//! with `apply_copper`. Together with `set_routing_lock` and the Specctra
//! round trip it re-routes named nets: delete their copper, lock the rest,
//! export, route, compare the plan's per-net figures with these, then apply
//! the session or put the old copper back.

use super::pcb_routing_lock::{changed_count, parse_picked, select, Item, Picked, Selection};
use super::pcb_via_positions::{blocked, envelope, snapshot, uncertain};
use crate::hex::encode_hex;
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, ipc_failure_result, opt_bool_flag, with_bound_board_ipc_classified,
    BoardAccess, BoardBinding, ToolContext, ToolDef,
};
use copperpour_ipc::builders::{layer_name, nm_to_mm};
use copperpour_ipc::client::{IpcBatchRecovered, IpcOutcomeUnknown, KiCadIpcClient};
use copperpour_ipc::gen::kiapi::board::types::{BoardLayer, ViaType};
use copperpour_ipc::gen::kiapi::common::types::{DocumentSpecifier, Vector2};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

const OPERATION: &str = "delete_routing";

pub(crate) fn tool() -> ToolDef {
    tool!(
        "delete_routing",
        "Delete existing tracks, arcs and vias on the board open in KiCad, in one live commit \
         and undo step. Select them by `uuids`, by `nets` (every routing item on those nets), or \
         with `all: true`; `item_types` narrows the selection to track, arc and/or via. Locked \
         items are deleted only with `include_locked: true`. Dry run by default; apply requires \
         its expected_plan_revision. The response gives, per net, the deleted copper (track \
         count and length per layer, arc count, via count) and `restore_plan`, the deleted \
         tracks and vias in `apply_copper`'s argument shape, so a rejected re-route can put them \
         back; arcs, which `apply_copper` cannot create, are listed in `not_restorable`. After \
         the commit every deleted UUID is read back as absent; an unconfirmed outcome reports \
         mutation_outcome_uncertain with the UUIDs to inspect. No save and no zone refill.",
        json!({
            "type": "object",
            "properties": {
                "board": {"type": "string"},
                "uuids": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1}},
                "nets": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1}},
                "all": {"type": "boolean", "description": "Every track, arc and via on the board"},
                "item_types": {"type": "array", "minItems": 1, "items": {
                    "type": "string", "enum": ["track", "arc", "via"]},
                    "description": "Kinds to delete; default all three"},
                "include_locked": {"type": "boolean", "default": false,
                    "description": "Also delete locked items; otherwise a locked item refuses the request"},
                "dry_run": {"type": "boolean", "default": true},
                "expected_plan_revision": {"type": "string"}
            },
            "required": ["board"],
            "oneOf": [
                {"required": ["uuids"]},
                {"required": ["nets"]},
                {"required": ["all"]}
            ]
        }),
        |args, ctx| async move { handle_delete_routing(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)
}

#[derive(Debug)]
struct Request {
    picked: Picked,
    include_locked: bool,
}

fn layer(raw: i32) -> String {
    BoardLayer::try_from(raw)
        .ok()
        .and_then(layer_name)
        .unwrap_or("unknown")
        .to_string()
}

fn mm(point: Option<Vector2>) -> (f64, f64) {
    let point = point.unwrap_or_default();
    (nm_to_mm(point.x_nm), nm_to_mm(point.y_nm))
}

pub(super) fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// Length of the circular arc through `start`, `mid` and `end`, or the
/// chord sum when the three points are collinear.
pub(super) fn arc_length(start: (f64, f64), mid: (f64, f64), end: (f64, f64)) -> f64 {
    let (ax, ay) = start;
    let (bx, by) = mid;
    let (cx, cy) = end;
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-12 {
        return distance(start, mid) + distance(mid, end);
    }
    let ux = ((ax * ax + ay * ay) * (by - cy)
        + (bx * bx + by * by) * (cy - ay)
        + (cx * cx + cy * cy) * (ay - by))
        / d;
    let uy = ((ax * ax + ay * ay) * (cx - bx)
        + (bx * bx + by * by) * (ax - cx)
        + (cx * cx + cy * cy) * (bx - ax))
        / d;
    let radius = distance((ux, uy), start);
    let angle = |(x, y): (f64, f64)| (y - uy).atan2(x - ux);
    let (a0, a1, a2) = (angle(start), angle(mid), angle(end));
    let sweep = |from: f64, to: f64| (to - from).rem_euclid(std::f64::consts::TAU);
    // The arc runs from start to end through mid, in whichever direction holds mid.
    let ccw = sweep(a0, a2);
    let total = if sweep(a0, a1) <= ccw {
        ccw
    } else {
        std::f64::consts::TAU - ccw
    };
    radius * total
}

pub(super) fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Per-net figures of `items`, and the plan that recreates the tracks and
/// vias with `apply_copper`, plus the arcs it cannot.
pub(super) fn summarize(items: &BTreeMap<String, Item>) -> (Value, Value, Vec<String>) {
    #[derive(Default)]
    struct Net {
        tracks: usize,
        length: BTreeMap<String, f64>,
        arcs: usize,
        vias: usize,
    }
    let mut nets: BTreeMap<String, Net> = BTreeMap::new();
    let mut tracks = Vec::new();
    let mut vias = Vec::new();
    let mut not_restorable = Vec::new();
    for (id, item) in items {
        let net = nets.entry(item.net().to_string()).or_default();
        match item {
            Item::Track(track) => {
                let (start, end) = (mm(track.start), mm(track.end));
                let name = layer(track.layer);
                net.tracks += 1;
                *net.length.entry(name.clone()).or_default() += distance(start, end);
                tracks.push(json!({
                    "start": {"x": start.0, "y": start.1},
                    "end": {"x": end.0, "y": end.1},
                    "layer": name,
                    "net": item.net(),
                    "width": nm_to_mm(track.width.map_or(0, |width| width.value_nm)),
                }));
            }
            Item::Arc(arc) => {
                let name = layer(arc.layer);
                net.arcs += 1;
                *net.length.entry(name).or_default() +=
                    arc_length(mm(arc.start), mm(arc.mid), mm(arc.end));
                not_restorable.push(id.clone());
            }
            Item::Via(via) => {
                net.vias += 1;
                let stack = via.pad_stack.as_ref();
                let drill = stack.and_then(|stack| stack.drill.as_ref());
                let (x, y) = mm(via.position);
                let mut row = json!({
                    "position": {"x": x, "y": y},
                    "net": item.net(),
                    "drill": drill
                        .and_then(|drill| drill.diameter)
                        .map(|diameter| nm_to_mm(diameter.x_nm)),
                    "size": stack
                        .and_then(|stack| stack.copper_layers.first())
                        .and_then(|layer| layer.size)
                        .map(|size| nm_to_mm(size.x_nm)),
                });
                let kind = match ViaType::try_from(via.r#type).ok() {
                    Some(ViaType::VtBlind) | Some(ViaType::VtBlindBuried) => Some("blind"),
                    Some(ViaType::VtBuried) => Some("buried"),
                    Some(ViaType::VtMicro) => Some("micro"),
                    _ => None,
                };
                if let (Some(kind), Some(drill)) = (kind, drill) {
                    row["via_type"] = json!(kind);
                    row["start_layer"] = json!(layer(drill.start_layer));
                    row["end_layer"] = json!(layer(drill.end_layer));
                }
                vias.push(row);
            }
        }
    }
    let per_net = nets
        .into_iter()
        .map(|(name, net)| {
            let total: f64 = net.length.values().sum();
            (
                name,
                json!({
                    "track_count": net.tracks,
                    "arc_count": net.arcs,
                    "via_count": net.vias,
                    "length_mm": round3(total),
                    "length_mm_by_layer": net
                        .length
                        .into_iter()
                        .map(|(layer, length)| (layer, round3(length)))
                        .collect::<BTreeMap<_, _>>(),
                }),
            )
        })
        .collect::<BTreeMap<_, _>>();
    (
        json!(per_net),
        json!({"tracks": tracks, "vias": vias}),
        not_restorable,
    )
}

fn revision(
    document: &DocumentSpecifier,
    contents: &str,
    items: &BTreeMap<String, Item>,
) -> String {
    let mut hash = Sha256::new();
    for bytes in std::iter::once(b"delete_routing/1".to_vec())
        .chain([
            prost::Message::encode_to_vec(document),
            contents.as_bytes().to_vec(),
        ])
        .chain(items.values().map(|item| item.pack().value))
    {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    format!("sha256:{}", encode_hex(&hash.finalize()))
}

fn stale(path: &Path) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::StaleTarget {
            target: path.display().to_string(),
            reason: "board or routing deletion plan changed since the dry run".into(),
        },
        "The plan is stale. Nothing was written; dry-run again against the live board.",
    )
}

/// The requested UUIDs that are still on the board.
fn still_present(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    ids: &[String],
) -> anyhow::Result<Vec<String>> {
    let mut present = Vec::new();
    for any in client.get_items_by_id_in(document.clone(), ids)? {
        if let Some(item) = Item::decode(&any)? {
            if let Some(id) = item.id() {
                present.push(id.to_string());
            }
        }
    }
    Ok(present)
}

fn apply(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    path: &Path,
    request: &Request,
    dry: bool,
    expected: Option<&str>,
) -> anyhow::Result<CallToolResult> {
    let contents = snapshot(client, document)?;
    let items = match select(client, document, &request.picked)? {
        Ok(items) => items,
        Err(reasons) => return Ok(blocked(OPERATION, reasons)),
    };
    let locked: Vec<_> = items
        .iter()
        .filter(|(_, item)| {
            item.locked()
                != copperpour_ipc::gen::kiapi::common::types::LockedState::LsUnlocked as i32
        })
        .map(|(id, _)| id.clone())
        .collect();
    if !locked.is_empty() && !request.include_locked {
        return Ok(blocked(
            OPERATION,
            vec![format!(
                "{} selected item(s) are locked or of unknown lock state; pass include_locked: true \
                 to delete them, or unlock them first: {}",
                locked.len(),
                locked.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
            )],
        ));
    }
    let nets_without_routing: Vec<_> = match &request.picked.selection {
        Selection::Nets(nets) => nets
            .iter()
            .filter(|net| !items.values().any(|item| item.net() == net.as_str()))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let (per_net, restore_plan, not_restorable) = summarize(&items);
    let rev = revision(document, &contents, &items);
    let ids: Vec<_> = items.keys().cloned().collect();
    let body = |dry_run: bool, source: &str| {
        json!({
            "dry_run": dry_run,
            "plan_revision": rev,
            "changed_count": ids.len(),
            "deleted_uuids": ids,
            "locked_deleted_count": locked.len(),
            "nets": per_net,
            "nets_without_routing": nets_without_routing,
            "restore_plan": restore_plan,
            "not_restorable": not_restorable,
            "source": source,
        })
    };
    if dry {
        return Ok(CallToolResult::json(&body(true, "ipc_plan")));
    }
    if expected != Some(rev.as_str()) {
        return Ok(stale(path));
    }
    if ids.is_empty() {
        let mut result = body(false, "ipc_readback");
        result["unchanged"] = json!(true);
        return Ok(CallToolResult::json(&result));
    }
    let mut stale_inside = false;
    let mut delete_attempted = false;
    let committed = client.run_commit_recovering_in(document.clone(), "Delete routing", |scoped| {
        let now = match select(scoped, document, &request.picked)? {
            Ok(now) => now,
            Err(_) => {
                stale_inside = true;
                anyhow::bail!("selection no longer resolves");
            }
        };
        if snapshot(scoped, document)? != contents || now != items {
            stale_inside = true;
            anyhow::bail!("live board changed before the deletion");
        }
        delete_attempted = true;
        scoped.delete_items_in(document.clone(), ids.clone())
    });
    if let Err(error) = committed {
        if error.downcast_ref::<IpcBatchRecovered>().is_some() {
            return Ok(crate::tools::ipc_recovered_result(&format!("{error:#}")));
        }
        if error.downcast_ref::<IpcOutcomeUnknown>().is_some() {
            return Ok(uncertain(
                OPERATION,
                "routing item",
                path,
                &ids,
                format!("deletion outcome cannot be confirmed: {error:#}"),
            ));
        }
        if stale_inside {
            return Ok(stale(path));
        }
        if !delete_attempted {
            return Ok(blocked(
                OPERATION,
                vec![format!(
                    "pre-delete check failed; nothing was deleted: {error:#}"
                )],
            ));
        }
        return Ok(match still_present(client, document, &ids) {
            Ok(present) if present.len() == ids.len() => blocked(
                OPERATION,
                vec![format!(
                    "commit failed; every item verified present: {error:#}"
                )],
            ),
            _ => uncertain(
                OPERATION,
                "routing item",
                path,
                &ids,
                format!("commit failed and the items' presence could not be verified: {error:#}"),
            ),
        });
    }
    match still_present(client, document, &ids) {
        Ok(present) if present.is_empty() => {
            let mut result = body(false, "ipc_readback");
            result["undo"] = json!("One KiCad undo step; board not saved");
            result["refill_required_before_drc"] = json!(true);
            Ok(CallToolResult::json(&result))
        }
        Ok(present) => Ok(uncertain(
            OPERATION,
            "routing item",
            path,
            &present,
            format!(
                "{} item(s) are still present after the commit",
                present.len()
            ),
        )),
        Err(error) => Ok(uncertain(
            OPERATION,
            "routing item",
            path,
            &ids,
            format!("deleted items cannot be read back: {error:#}"),
        )),
    }
}

async fn handle_delete_routing(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "board")?;
    let picked = match parse_picked(args) {
        Ok(picked) => picked,
        Err(result) => return Ok(envelope(result, &path, 0)),
    };
    let include_locked = match opt_bool_flag(args, "include_locked") {
        Ok(value) => value.unwrap_or(false),
        Err(result) => return Ok(envelope(result, &path, 0)),
    };
    let dry = match opt_bool_flag(args, "dry_run") {
        Ok(value) => value.unwrap_or(true),
        Err(result) => return Ok(envelope(result, &path, 0)),
    };
    let expected = match args.get("expected_plan_revision") {
        None if dry => None,
        None => {
            return Ok(invalid_arg(
                "expected_plan_revision",
                "required when dry_run is false",
            ))
        }
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => {
            return Ok(invalid_arg(
                "expected_plan_revision",
                "must be a nonempty string",
            ))
        }
    };
    let request = Request {
        picked,
        include_locked,
    };
    let target = path.clone();
    let result = with_bound_board_ipc_classified(ctx, &path, move |client, document| {
        apply(
            client,
            &document,
            &target,
            &request,
            dry,
            expected.as_deref(),
        )
    })
    .await?;
    let result = match result {
        Ok(BoardBinding::Bound(result)) => result,
        Ok(BoardBinding::Unserved { absence, message }) => {
            crate::tools::ipc_unserved_result(absence, &message)
        }
        Err(failure) => ipc_failure_result(failure),
    };
    let count = changed_count(&result);
    Ok(envelope(result, &path, count))
}

#[cfg(test)]
#[path = "pcb_routing_delete_tests.rs"]
mod tests;
