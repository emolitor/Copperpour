//! Lock or unlock existing routing (tracks, arcs and vias) in one revision-bound
//! live commit. The Specctra round trip keeps locked copper and refuses unlocked
//! copper, so a caller locks what must stay and leaves what may be re-routed.

use super::pcb_via_positions::{blocked, envelope, snapshot, uncertain};
use crate::hex::encode_hex;
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, ipc_failure_result, opt_bool_flag, with_bound_board_ipc_classified,
    BoardAccess, BoardBinding, ToolContext, ToolDef,
};
use copperpour_ipc::builders::{any_type_name, pack_any};
use copperpour_ipc::client::{IpcBatchRecovered, IpcOutcomeUnknown, KiCadIpcClient};
use copperpour_ipc::gen::kiapi::{
    board::types::{Arc, Track, Via},
    common::types::{DocumentSpecifier, KiCadObjectType as Kot, LockedState},
};
use prost::Message;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const OPERATION: &str = "set_routing_lock";
const TRACK: &str = "kiapi.board.types.Track";
const ARC: &str = "kiapi.board.types.Arc";
const VIA: &str = "kiapi.board.types.Via";
const KINDS: [Kot; 3] = [Kot::KotPcbTrace, Kot::KotPcbArc, Kot::KotPcbVia];

type Refusal<T> = Result<T, CallToolResult>;

pub(crate) fn tool() -> ToolDef {
    tool!(
        "set_routing_lock",
        "Lock or unlock existing tracks, arcs and vias on the board open in KiCad, in one live \
         commit and undo step. Select them by `uuids`, by `nets` (every routing item on those \
         nets), or with `all: true`; `item_types` narrows the selection to track, arc and/or \
         via. `locked` is the state to set. Items already in that state are left alone and \
         reported. Dry run by default; apply requires its expected_plan_revision. Every changed \
         item is read back after the commit; an unconfirmed outcome reports \
         mutation_outcome_uncertain with the UUIDs to inspect. No save. The Specctra round trip \
         keeps locked copper as fixed routing and refuses unlocked copper, so lock what must stay \
         and delete or leave unlocked what is to be re-routed.",
        json!({
            "type": "object",
            "properties": {
                "board": {"type": "string"},
                "locked": {"type": "boolean", "description": "true locks, false unlocks"},
                "uuids": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1}},
                "nets": {"type": "array", "minItems": 1,
                    "items": {"type": "string", "minLength": 1}},
                "all": {"type": "boolean", "description": "Every track, arc and via on the board"},
                "item_types": {"type": "array", "minItems": 1, "items": {
                    "type": "string", "enum": ["track", "arc", "via"]},
                    "description": "Kinds to change; default all three"},
                "dry_run": {"type": "boolean", "default": true},
                "expected_plan_revision": {"type": "string"}
            },
            "required": ["board", "locked"],
            "oneOf": [
                {"required": ["uuids"]},
                {"required": ["nets"]},
                {"required": ["all"]}
            ]
        }),
        |args, ctx| async move { handle_set_routing_lock(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)
}

/// One routing item as KiCad stores it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Item {
    Track(Track),
    Arc(Arc),
    Via(Box<Via>),
}

impl Item {
    pub(super) fn decode(any: &prost_types::Any) -> anyhow::Result<Option<Self>> {
        let bytes = any.value.as_slice();
        Ok(match any_type_name(any) {
            TRACK => Some(Item::Track(Track::decode(bytes)?)),
            ARC => Some(Item::Arc(Arc::decode(bytes)?)),
            VIA => Some(Item::Via(Box::new(Via::decode(bytes)?))),
            _ => None,
        })
    }

    pub(super) fn kind(&self) -> &'static str {
        match self {
            Item::Track(_) => "track",
            Item::Arc(_) => "arc",
            Item::Via(_) => "via",
        }
    }

    pub(super) fn id(&self) -> Option<&str> {
        match self {
            Item::Track(item) => item.id.as_ref(),
            Item::Arc(item) => item.id.as_ref(),
            Item::Via(item) => item.id.as_ref(),
        }
        .map(|id| id.value.as_str())
    }

    pub(super) fn net(&self) -> &str {
        match self {
            Item::Track(item) => item.net.as_ref(),
            Item::Arc(item) => item.net.as_ref(),
            Item::Via(item) => item.net.as_ref(),
        }
        .map_or("", |net| net.name.as_str())
    }

    pub(super) fn locked(&self) -> i32 {
        match self {
            Item::Track(item) => item.locked,
            Item::Arc(item) => item.locked,
            Item::Via(item) => item.locked,
        }
    }

    fn with_locked(&self, state: LockedState) -> Self {
        let mut item = self.clone();
        match &mut item {
            Item::Track(inner) => inner.locked = state as i32,
            Item::Arc(inner) => inner.locked = state as i32,
            Item::Via(inner) => inner.locked = state as i32,
        }
        item
    }

    pub(super) fn pack(&self) -> prost_types::Any {
        match self {
            Item::Track(item) => pack_any(item, TRACK),
            Item::Arc(item) => pack_any(item, ARC),
            Item::Via(item) => pack_any(item.as_ref(), VIA),
        }
    }

    fn encode(&self) -> Vec<u8> {
        match self {
            Item::Track(item) => item.encode_to_vec(),
            Item::Arc(item) => item.encode_to_vec(),
            Item::Via(item) => item.encode_to_vec(),
        }
    }
}

#[derive(Debug)]
pub(super) enum Selection {
    Uuids(BTreeSet<String>),
    Nets(BTreeSet<String>),
    All,
}

/// Which routing items a request names: a selection narrowed to kinds.
#[derive(Debug)]
pub(super) struct Picked {
    pub(super) selection: Selection,
    pub(super) kinds: BTreeSet<&'static str>,
}

#[derive(Debug)]
struct Request {
    locked: bool,
    picked: Picked,
}

pub(super) fn string_set(args: &Value, field: &str) -> Refusal<BTreeSet<String>> {
    let items = args[field]
        .as_array()
        .ok_or_else(|| invalid_arg(field, "must be an array of strings"))?;
    if items.is_empty() {
        return Err(invalid_arg(field, "must not be empty"));
    }
    let mut set = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                invalid_arg(&format!("{field}[{index}]"), "must be a nonempty string")
            })?;
        if !set.insert(text.to_string()) {
            return Err(invalid_arg(field, &format!("repeats '{text}'")));
        }
    }
    Ok(set)
}

fn parse(args: &Value) -> Refusal<Request> {
    let locked = args
        .get("locked")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid_arg("locked", "must be true or false"))?;
    Ok(Request {
        locked,
        picked: parse_picked(args)?,
    })
}

/// The `uuids` / `nets` / `all` selection and its `item_types`.
pub(super) fn parse_picked(args: &Value) -> Refusal<Picked> {
    let given: Vec<_> = ["uuids", "nets", "all"]
        .into_iter()
        .filter(|field| args.get(*field).is_some())
        .collect();
    let selection = match given.as_slice() {
        ["uuids"] => Selection::Uuids(string_set(args, "uuids")?),
        ["nets"] => Selection::Nets(string_set(args, "nets")?),
        ["all"] => match args["all"].as_bool() {
            Some(true) => Selection::All,
            _ => return Err(invalid_arg("all", "must be true when given")),
        },
        _ => {
            return Err(invalid_arg(
                "uuids",
                "give exactly one of uuids, nets or all",
            ))
        }
    };
    let kinds = match args.get("item_types") {
        None => ["track", "arc", "via"].into_iter().collect(),
        Some(value) => {
            let items = value
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or_else(|| invalid_arg("item_types", "must be a nonempty array"))?;
            let mut kinds = BTreeSet::new();
            for item in items {
                let kind = match item.as_str() {
                    Some("track") => "track",
                    Some("arc") => "arc",
                    Some("via") => "via",
                    _ => return Err(invalid_arg("item_types", "takes only track, arc and via")),
                };
                kinds.insert(kind);
            }
            kinds
        }
    };
    Ok(Picked { selection, kinds })
}

/// Every routing item `request` selects, by UUID, or why the selection is refused.
pub(super) fn select(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    request: &Picked,
) -> anyhow::Result<Result<BTreeMap<String, Item>, Vec<String>>> {
    let mut selected = BTreeMap::new();
    let anys = match &request.selection {
        Selection::Uuids(ids) => {
            let ids: Vec<_> = ids.iter().cloned().collect();
            client.get_items_by_id_in(document.clone(), &ids)?
        }
        _ => client.get_items_of_types_in(document.clone(), &KINDS)?,
    };
    let mut reasons = Vec::new();
    for any in &anys {
        let Some(item) = Item::decode(any)? else {
            if matches!(request.selection, Selection::Uuids(_)) {
                reasons.push(format!(
                    "a requested item is a {}, not a track, arc or via",
                    any.type_url.rsplit('.').next().unwrap_or("?")
                ));
            }
            continue;
        };
        let Some(id) = item.id().map(str::to_string) else {
            reasons.push(format!("a {} has no UUID", item.kind()));
            continue;
        };
        let wanted = match &request.selection {
            Selection::Uuids(ids) => ids.contains(&id),
            Selection::Nets(nets) => nets.contains(item.net()),
            Selection::All => true,
        };
        if wanted
            && request.kinds.contains(item.kind())
            && selected.insert(id.clone(), item).is_some()
        {
            reasons.push(format!("KiCad returned UUID '{id}' twice"));
        }
    }
    if let Selection::Uuids(ids) = &request.selection {
        for id in ids {
            if !anys
                .iter()
                .filter_map(|any| Item::decode(any).ok().flatten())
                .any(|item| item.id() == Some(id.as_str()))
            {
                reasons.push(format!(
                    "UUID '{id}' is not a track, arc or via on the board"
                ));
            }
        }
        let excluded: Vec<_> = ids
            .iter()
            .filter(|id| !selected.contains_key(*id))
            .filter(|id| {
                anys.iter()
                    .filter_map(|any| Item::decode(any).ok().flatten())
                    .any(|item| item.id() == Some(id.as_str()))
            })
            .cloned()
            .collect();
        if !excluded.is_empty() {
            reasons.push(format!(
                "UUIDs [{}] are not of the requested item_types",
                excluded.join(", ")
            ));
        }
    }
    Ok(if reasons.is_empty() {
        Ok(selected)
    } else {
        Err(reasons)
    })
}

/// The changed items, read back by UUID; every one must come back once.
pub(super) fn read_back(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    ids: &[String],
) -> anyhow::Result<BTreeMap<String, Item>> {
    let wanted: BTreeSet<_> = ids.iter().map(String::as_str).collect();
    let mut items = BTreeMap::new();
    for any in client.get_items_by_id_in(document.clone(), ids)? {
        let item = Item::decode(&any)?
            .ok_or_else(|| anyhow::anyhow!("a read-back item is not a track, arc or via"))?;
        let id = item
            .id()
            .ok_or_else(|| anyhow::anyhow!("a read-back item has no UUID"))?
            .to_string();
        anyhow::ensure!(
            wanted.contains(id.as_str()),
            "unrequested item '{id}' in readback"
        );
        anyhow::ensure!(
            items.insert(id, item).is_none(),
            "duplicate UUID in readback"
        );
    }
    anyhow::ensure!(
        items.len() == wanted.len(),
        "a changed item is missing from the readback"
    );
    Ok(items)
}

/// A stale plan: the board or the selected items changed since the dry run.
fn stale(path: &Path) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::StaleTarget {
            target: path.display().to_string(),
            reason: "board or routing lock plan changed since the dry run".into(),
        },
        "The plan is stale. Nothing was written; dry-run again against the live board.",
    )
}

fn revision(
    document: &DocumentSpecifier,
    contents: &str,
    before: &BTreeMap<String, Item>,
    after: &BTreeMap<String, Item>,
) -> String {
    let mut hash = Sha256::new();
    for bytes in std::iter::once(b"set_routing_lock/1".to_vec())
        .chain([document.encode_to_vec(), contents.as_bytes().to_vec()])
        .chain(before.values().chain(after.values()).map(Item::encode))
    {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    format!("sha256:{}", encode_hex(&hash.finalize()))
}

fn counts(items: &BTreeMap<String, Item>) -> Value {
    let mut by_kind = BTreeMap::new();
    for item in items.values() {
        *by_kind.entry(item.kind()).or_insert(0usize) += 1;
    }
    json!(by_kind)
}

fn apply(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    path: &Path,
    request: &Request,
    dry: bool,
    expected: Option<&str>,
) -> anyhow::Result<CallToolResult> {
    let target = if request.locked {
        LockedState::LsLocked
    } else {
        LockedState::LsUnlocked
    };
    let contents = snapshot(client, document)?;
    let selected = match select(client, document, &request.picked)? {
        Ok(selected) => selected,
        Err(reasons) => return Ok(blocked(OPERATION, reasons)),
    };
    let (unchanged, before): (BTreeMap<_, _>, BTreeMap<_, _>) = selected
        .into_iter()
        .partition(|(_, item)| item.locked() == target as i32);
    let after: BTreeMap<_, _> = before
        .iter()
        .map(|(id, item)| (id.clone(), item.with_locked(target)))
        .collect();
    let nets_without_routing: Vec<_> = match &request.picked.selection {
        Selection::Nets(nets) => nets
            .iter()
            .filter(|net| {
                !before
                    .values()
                    .chain(unchanged.values())
                    .any(|item| item.net() == net.as_str())
            })
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let rev = revision(document, &contents, &before, &after);
    let summary = |source: &str, changed: &BTreeMap<String, Item>| {
        json!({
            "locked": request.locked,
            "plan_revision": rev,
            "changed_count": changed.len(),
            "changed": counts(changed),
            "changed_uuids": changed.keys().collect::<Vec<_>>(),
            "already_in_state_count": unchanged.len(),
            "nets_without_routing": nets_without_routing,
            "source": source,
        })
    };
    if dry {
        let mut body = summary("ipc_plan", &after);
        body["dry_run"] = json!(true);
        return Ok(CallToolResult::json(&body));
    }
    if expected != Some(rev.as_str()) {
        return Ok(stale(path));
    }
    if after.is_empty() {
        let mut body = summary("ipc_readback", &after);
        body["dry_run"] = json!(false);
        body["unchanged"] = json!(true);
        return Ok(CallToolResult::json(&body));
    }
    let ids: Vec<_> = after.keys().cloned().collect();
    let undo = if request.locked {
        "Lock routing"
    } else {
        "Unlock routing"
    };
    let mut stale_inside = false;
    let mut update_attempted = false;
    let committed = client.run_commit_recovering_in(document.clone(), undo, |scoped| {
        if snapshot(scoped, document)? != contents || read_back(scoped, document, &ids)? != before {
            stale_inside = true;
            anyhow::bail!("live board changed before the batch update");
        }
        update_attempted = true;
        scoped.update_items_in(document.clone(), after.values().map(Item::pack).collect())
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
                format!("batch outcome cannot be confirmed: {error:#}"),
            ));
        }
        if stale_inside {
            return Ok(stale(path));
        }
        if !update_attempted {
            return Ok(blocked(
                OPERATION,
                vec![format!(
                    "pre-update check failed; no update was sent: {error:#}"
                )],
            ));
        }
        return Ok(match read_back(client, document, &ids) {
            Ok(observed) if observed == before => blocked(
                OPERATION,
                vec![format!(
                    "commit failed; original lock states verified: {error:#}"
                )],
            ),
            _ => uncertain(
                OPERATION,
                "routing item",
                path,
                &ids,
                format!("commit failed and original lock states could not be verified: {error:#}"),
            ),
        });
    }
    match read_back(client, document, &ids) {
        Ok(observed) if observed == after => {
            let mut body = summary("ipc_readback", &after);
            body["dry_run"] = json!(false);
            body["undo"] = json!("One KiCad undo step; board not saved");
            Ok(CallToolResult::json(&body))
        }
        Ok(_) => Ok(uncertain(
            OPERATION,
            "routing item",
            path,
            &ids,
            "readback differs from the planned lock state or a preserved property".into(),
        )),
        Err(error) => Ok(uncertain(
            OPERATION,
            "routing item",
            path,
            &ids,
            format!("committed items cannot be read back: {error:#}"),
        )),
    }
}

async fn handle_request(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "board")?;
    let request = match parse(args) {
        Ok(value) => value,
        Err(result) => return Ok(result),
    };
    let dry = match opt_bool_flag(args, "dry_run") {
        Ok(value) => value.unwrap_or(true),
        Err(result) => return Ok(result),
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
    Ok(match result {
        Ok(BoardBinding::Bound(result)) => result,
        Ok(BoardBinding::Unserved { absence, message }) => {
            crate::tools::ipc_unserved_result(absence, &message)
        }
        Err(failure) => ipc_failure_result(failure),
    })
}

async fn handle_set_routing_lock(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "board")?;
    let result = handle_request(args, ctx).await?;
    let count = changed_count(&result);
    Ok(envelope(result, &path, count))
}

/// The `changed_count` of a successful response, else 0.
pub(super) fn changed_count(result: &CallToolResult) -> usize {
    let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first() else {
        return 0;
    };
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|body| body.get("changed_count").and_then(Value::as_u64))
        .unwrap_or(0) as usize
}

#[cfg(test)]
#[path = "pcb_routing_lock_tests.rs"]
pub(super) mod tests;
