//! Served-dispatch checks of `set_routing_lock` against a fake KiCad.
use super::*;
use crate::mcp::handler::McpHandler;
use crate::test_support::MockIpcServer;
use crate::tools::pcb_board::board_mock::{board_document, spawn_kicad_holding_board};
use copperpour_ipc::gen::kiapi::board::types::Net;
use copperpour_ipc::gen::kiapi::common::commands;
use copperpour_ipc::gen::kiapi::common::types::{ItemRequestStatus, Kiid, Vector2};
use std::sync::{Arc as Shared, Mutex};

const BOARD: &str =
    include_str!("../../../copperpour-ipc/tests/fixtures/teardrops_kicad10.kicad_pcb");

#[derive(Default)]
pub(crate) struct State {
    pub(crate) items: BTreeMap<String, Item>,
    precommit: Option<BTreeMap<String, Item>>,
    pub(crate) updates: usize,
    pub(crate) deletes: usize,
    pub(crate) generation: u32,
    pub(crate) race: bool,
    refuse_update: bool,
}

fn net(name: &str) -> Option<Net> {
    Some(Net {
        name: name.into(),
        ..Default::default()
    })
}

fn id(value: &str) -> Option<Kiid> {
    Some(Kiid {
        value: value.into(),
    })
}

fn point(x_mm: i64, y_mm: i64) -> Option<Vector2> {
    Some(Vector2 {
        x_nm: x_mm * 1_000_000,
        y_nm: y_mm * 1_000_000,
    })
}

/// Two GND tracks, a ROW1 track, a ROW1 arc, a GND via and a ROW1 via, all
/// unlocked except the ROW1 via.
pub(crate) fn fixture() -> State {
    let mut state = State::default();
    let unlocked = LockedState::LsUnlocked as i32;
    let items = [
        Item::Track(Track {
            id: id("10000000-0000-4000-8000-000000000001"),
            start: point(10, 10),
            end: point(20, 10),
            locked: unlocked,
            net: net("GND"),
            ..Default::default()
        }),
        Item::Track(Track {
            id: id("10000000-0000-4000-8000-000000000002"),
            start: point(20, 10),
            end: point(20, 20),
            locked: unlocked,
            net: net("GND"),
            ..Default::default()
        }),
        Item::Track(Track {
            id: id("10000000-0000-4000-8000-000000000003"),
            start: point(30, 10),
            end: point(40, 10),
            locked: unlocked,
            net: net("ROW1"),
            ..Default::default()
        }),
        Item::Arc(Arc {
            id: id("10000000-0000-4000-8000-000000000004"),
            start: point(40, 10),
            mid: point(45, 12),
            end: point(50, 10),
            locked: unlocked,
            net: net("ROW1"),
            ..Default::default()
        }),
        Item::Via(Box::new(Via {
            id: id("10000000-0000-4000-8000-000000000005"),
            position: point(20, 20),
            locked: unlocked,
            net: net("GND"),
            ..Default::default()
        })),
        Item::Via(Box::new(Via {
            id: id("10000000-0000-4000-8000-000000000006"),
            position: point(50, 10),
            locked: LockedState::LsLocked as i32,
            net: net("ROW1"),
            ..Default::default()
        })),
    ];
    for item in items {
        state.items.insert(item.id().unwrap().to_string(), item);
    }
    state
}

fn items_response(items: Vec<prost_types::Any>) -> prost_types::Any {
    pack_any(
        &commands::GetItemsResponse {
            status: ItemRequestStatus::IrsOk as i32,
            items,
            ..Default::default()
        },
        "kiapi.common.commands.GetItemsResponse",
    )
}

fn answer(
    state: &mut State,
    document: &DocumentSpecifier,
    any: &prost_types::Any,
) -> Option<prost_types::Any> {
    let bytes = any.value.as_slice();
    match any.type_url.rsplit('.').next().unwrap() {
        "SaveDocumentToString" => Some(pack_any(
            &commands::SavedDocumentResponse {
                document: Some(document.clone()),
                contents: format!("{BOARD}\n{:?}/{}", state.items, state.generation),
            },
            "kiapi.common.commands.SavedDocumentResponse",
        )),
        "GetItems" => {
            let request = commands::GetItems::decode(bytes).unwrap();
            let wanted: Vec<i32> = request.types.clone();
            let items = state
                .items
                .values()
                .filter(|item| {
                    let kind = match item {
                        Item::Track(_) => Kot::KotPcbTrace,
                        Item::Arc(_) => Kot::KotPcbArc,
                        Item::Via(_) => Kot::KotPcbVia,
                    };
                    wanted.contains(&(kind as i32))
                })
                .map(Item::pack)
                .collect();
            Some(items_response(items))
        }
        "GetItemsById" => {
            let request = commands::GetItemsById::decode(bytes).unwrap();
            let items = request
                .items
                .iter()
                .filter_map(|id| state.items.get(&id.value))
                .map(Item::pack)
                .collect();
            Some(items_response(items))
        }
        "BeginCommit" => {
            if state.race {
                state.generation += 1;
            }
            state.precommit = Some(state.items.clone());
            Some(pack_any(
                &commands::BeginCommitResponse {
                    id: id("routing-lock"),
                },
                "kiapi.common.commands.BeginCommitResponse",
            ))
        }
        "UpdateItems" => {
            let request = commands::UpdateItems::decode(bytes).unwrap();
            state.updates += 1;
            let mut updated_items = Vec::new();
            for item in &request.items {
                let decoded = Item::decode(item).unwrap().unwrap();
                if !state.refuse_update {
                    state
                        .items
                        .insert(decoded.id().unwrap().to_string(), decoded);
                }
                updated_items.push(commands::ItemUpdateResult {
                    status: Some(commands::ItemStatus {
                        code: if state.refuse_update {
                            commands::ItemStatusCode::IscInvalidData
                        } else {
                            commands::ItemStatusCode::IscOk
                        } as i32,
                        error_message: if state.refuse_update {
                            "injected refusal".into()
                        } else {
                            String::new()
                        },
                    }),
                    item: Some(item.clone()),
                });
            }
            Some(pack_any(
                &commands::UpdateItemsResponse {
                    status: ItemRequestStatus::IrsOk as i32,
                    updated_items,
                    ..Default::default()
                },
                "kiapi.common.commands.UpdateItemsResponse",
            ))
        }
        "DeleteItems" => {
            let request = commands::DeleteItems::decode(bytes).unwrap();
            state.deletes += 1;
            let mut deleted_items = Vec::new();
            for id in &request.item_ids {
                state.items.remove(&id.value);
                deleted_items.push(commands::ItemDeletionResult {
                    id: Some(id.clone()),
                    status: commands::ItemDeletionStatus::IdsOk as i32,
                });
            }
            Some(pack_any(
                &commands::DeleteItemsResponse {
                    status: ItemRequestStatus::IrsOk as i32,
                    deleted_items,
                    ..Default::default()
                },
                "kiapi.common.commands.DeleteItemsResponse",
            ))
        }
        "EndCommit" => {
            let request = commands::EndCommit::decode(bytes).unwrap();
            if request.action == commands::CommitAction::CmaDrop as i32 {
                state.items = state.precommit.take().unwrap();
            }
            Some(pack_any(
                &commands::EndCommitResponse {},
                "kiapi.common.commands.EndCommitResponse",
            ))
        }
        _ => None,
    }
}

pub(crate) struct Scene {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    pub(crate) state: Shared<Mutex<State>>,
    _server: MockIpcServer,
    handler: McpHandler,
}

impl Scene {
    pub(crate) async fn new(state: State) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("teardrops_kicad10.kicad_pcb");
        std::fs::write(&path, BOARD).unwrap();
        let document = board_document(path.to_str().unwrap());
        let state = Shared::new(Mutex::new(state));
        let held = state.clone();
        let server = spawn_kicad_holding_board(&path, move |any| {
            answer(&mut held.lock().unwrap(), &document, any)
        });
        let handler = McpHandler::new(crate::tools::ServerConfig {
            ipc_address: server.address().into(),
            eager_toolsets: true,
            ..Default::default()
        })
        .await
        .unwrap();
        Self {
            _dir: dir,
            path,
            state,
            _server: server,
            handler,
        }
    }

    async fn call(&self, args: Value) -> (bool, Value) {
        self.call_tool("set_routing_lock", args).await
    }

    pub(crate) async fn call_tool(&self, name: &str, mut args: Value) -> (bool, Value) {
        args["board"] = json!(self.path);
        let response = self
            .handler
            .handle_message(json!({"jsonrpc": "2.0", "id": 1,
            "method": "tools/call", "params": {"name": name, "arguments": args}}))
            .await
            .unwrap();
        let result = response.result.unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            result["isError"] == true,
            serde_json::from_str(text).unwrap(),
        )
    }

    fn locked(&self, uuid_suffix: u32) -> bool {
        let key = format!("10000000-0000-4000-8000-{uuid_suffix:012}");
        self.state.lock().unwrap().items[&key].locked() == LockedState::LsLocked as i32
    }
}

/// Locking a net's routing changes only that net's unlocked items, in one
/// commit, and the readback confirms it.
#[tokio::test]
async fn locking_a_net_locks_only_its_unlocked_items() {
    let scene = Scene::new(fixture()).await;
    let (error, plan) = scene.call(json!({"locked": true, "nets": ["ROW1"]})).await;
    assert!(!error, "{plan}");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["changed_count"], 2, "{plan}");
    assert_eq!(plan["changed"], json!({"arc": 1, "track": 1}));
    assert_eq!(plan["already_in_state_count"], 1, "{plan}");
    assert_eq!(scene.state.lock().unwrap().updates, 0);

    let (error, done) = scene
        .call(json!({"locked": true, "nets": ["ROW1"], "dry_run": false,
            "expected_plan_revision": plan["plan_revision"]}))
        .await;
    assert!(!error, "{done}");
    assert_eq!(done["source"], "ipc_readback");
    assert_eq!(scene.state.lock().unwrap().updates, 1);
    assert!(scene.locked(3) && scene.locked(4) && scene.locked(6));
    assert!(!scene.locked(1) && !scene.locked(2) && !scene.locked(5));
}

/// `all` with `item_types` narrows to vias; unlocking leaves other kinds.
#[tokio::test]
async fn all_with_item_types_changes_only_those_kinds() {
    let scene = Scene::new(fixture()).await;
    let (error, plan) = scene
        .call(json!({"locked": false, "all": true, "item_types": ["via"]}))
        .await;
    assert!(!error, "{plan}");
    assert_eq!(plan["changed"], json!({"via": 1}), "{plan}");
    let (error, done) = scene
        .call(
            json!({"locked": false, "all": true, "item_types": ["via"], "dry_run": false,
            "expected_plan_revision": plan["plan_revision"]}),
        )
        .await;
    assert!(!error, "{done}");
    assert!(!scene.locked(6));
}

/// Locking every item of the board, then asking again, changes nothing.
#[tokio::test]
async fn items_already_in_the_state_are_reported_not_changed() {
    let scene = Scene::new(fixture()).await;
    let (_, plan) = scene.call(json!({"locked": true, "all": true})).await;
    assert_eq!(plan["changed_count"], 5);
    scene
        .call(json!({"locked": true, "all": true, "dry_run": false,
            "expected_plan_revision": plan["plan_revision"]}))
        .await;
    let (error, again) = scene.call(json!({"locked": true, "all": true})).await;
    assert!(!error, "{again}");
    assert_eq!(again["changed_count"], 0);
    assert_eq!(again["already_in_state_count"], 6);
}

/// A net with no routing is named, not refused, so a typo shows in the plan.
#[tokio::test]
async fn a_net_without_routing_is_named() {
    let scene = Scene::new(fixture()).await;
    let (error, plan) = scene
        .call(json!({"locked": true, "nets": ["GND", "ROW9"]}))
        .await;
    assert!(!error, "{plan}");
    assert_eq!(plan["nets_without_routing"], json!(["ROW9"]));
    assert_eq!(plan["changed_count"], 3);
}

/// A UUID that is not a routing item, or not of the requested kind, refuses
/// the whole request before anything is written.
#[tokio::test]
async fn an_unknown_or_excluded_uuid_is_refused() {
    let scene = Scene::new(fixture()).await;
    let (error, body) = scene
        .call(
            json!({"locked": true, "uuids": ["10000000-0000-4000-8000-000000000001",
            "10000000-0000-4000-8000-999999999999"]}),
        )
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "plan_blocked", "{body}");
    assert!(
        body.to_string().contains("not a track, arc or via"),
        "{body}"
    );
    let (error, body) = scene
        .call(json!({"locked": true, "item_types": ["via"],
            "uuids": ["10000000-0000-4000-8000-000000000001"]}))
        .await;
    assert!(error, "{body}");
    assert!(
        body.to_string().contains("not of the requested item_types"),
        "{body}"
    );
    assert_eq!(scene.state.lock().unwrap().updates, 0);
}

/// Apply needs the dry run's revision, and refuses once the board changed.
#[tokio::test]
async fn a_stale_or_missing_revision_is_refused() {
    let scene = Scene::new(fixture()).await;
    let (error, body) = scene
        .call(json!({"locked": true, "all": true, "dry_run": false}))
        .await;
    assert!(error, "{body}");
    let (_, plan) = scene.call(json!({"locked": true, "all": true})).await;
    scene.state.lock().unwrap().generation += 1;
    let (error, body) = scene
        .call(json!({"locked": true, "all": true, "dry_run": false,
            "expected_plan_revision": plan["plan_revision"]}))
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "stale_target", "{body}");
    assert_eq!(scene.state.lock().unwrap().updates, 0);
}

/// A board change between the plan and the commit is caught inside the
/// commit, before any update is sent.
#[tokio::test]
async fn a_change_inside_the_commit_sends_no_update() {
    let scene = Scene::new(fixture()).await;
    let (_, plan) = scene.call(json!({"locked": true, "all": true})).await;
    scene.state.lock().unwrap().race = true;
    let (error, body) = scene
        .call(json!({"locked": true, "all": true, "dry_run": false,
            "expected_plan_revision": plan["plan_revision"]}))
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "stale_target", "{body}");
    assert_eq!(scene.state.lock().unwrap().updates, 0);
    assert!(!scene.locked(1));
}

/// Exactly one selection is required.
#[tokio::test]
async fn selections_are_exclusive_and_required() {
    let scene = Scene::new(fixture()).await;
    for args in [
        json!({"locked": true}),
        json!({"locked": true, "all": true, "nets": ["GND"]}),
        json!({"locked": true, "all": false}),
        json!({"all": true}),
    ] {
        let (error, body) = scene.call(args.clone()).await;
        assert!(error, "{args}: {body}");
    }
}
