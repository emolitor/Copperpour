//! Served checks of `edit_zone` against a KiCad double seeded from KiCad 10's
//! own captured zone messages (`tests/fixtures/issue_474_ipc.README.md`) and
//! the native boards they came from.
use super::*;
use crate::mcp::error::extract_error_kind;
use crate::mcp::handler::McpHandler;
use crate::test_support::MockIpcServer;
use crate::tools::pcb_board::board_mock::board_document;
use crate::tools::ServerConfig;
use copperpour_ipc::gen::kiapi;
use copperpour_ipc::gen::kiapi::board::types::zone::Settings as ZoneSettings;
use copperpour_ipc::gen::kiapi::common::commands as cmd;
use copperpour_ipc::gen::kiapi::common::types::{ItemRequestStatus, Kiid};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const COPPER_BOARD: &str =
    include_str!("../../../copperpour-sexp/tests/fixtures/ecc83-pp.kicad_pcb");
const COPPER_ZONE: &[u8] = include_bytes!("../../tests/fixtures/issue_474_copper_zone_0.ipc.bin");
const COPPER_UUID: &str = "00000000-0000-0000-0000-00004eed97a2";
const RULE_AREA_BOARD: &str =
    include_str!("../../../copperpour-ipc/tests/fixtures/live_ipc.kicad_pcb");
const RULE_AREA_ZONE: &[u8] = include_bytes!("../../tests/fixtures/issue_474_zone_0.ipc.bin");
const RULE_AREA_UUID: &str = "b762a88c-55f2-48e9-8e30-f803555c9eb3";

/// The span of the top-level zone block holding `uuid`, leading whitespace
/// included.
fn zone_span(text: &str, uuid: &str) -> (usize, usize) {
    let offset = text
        .find(&format!("(uuid \"{uuid}\")"))
        .expect("the zone's UUID is in the board text");
    let start = text[..offset].rfind("(zone").expect("the UUID is a zone's");
    copperpour_sexp::writer::find_block_with_leading_whitespace(text, start)
        .expect("the zone block is balanced")
}

/// The ecc83 copper board with live_ipc's rule area added, as KiCad wrote both.
fn native_board() -> String {
    let (start, end) = zone_span(RULE_AREA_BOARD, RULE_AREA_UUID);
    let mut board = COPPER_BOARD.to_string();
    let close = board.rfind(')').unwrap();
    board.insert_str(close, &format!("{}\n", &RULE_AREA_BOARD[start..end]));
    board
}

fn mm(text: f64) -> String {
    let value = format!("{text:.6}");
    value
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// The zone block KiCad would write after an update: the native block with
/// its outline, name and priority taken from `zone`.
fn rewritten_block(block: &str, zone: &Zone) -> String {
    let children = copperpour_sexp::writer::find_direct_child_blocks(block, "zone");
    let mut kept = String::from("\t(zone");
    for (start, end) in children {
        let child = &block[start..end];
        let head = child[1..]
            .split(|c: char| c.is_whitespace() || c == ')')
            .next()
            .unwrap_or_default();
        if ["polygon", "name", "priority"].contains(&head) {
            continue;
        }
        kept.push_str("\n\t\t");
        kept.push_str(child);
    }
    if !zone.name.is_empty() {
        kept.push_str(&format!("\n\t\t(name \"{}\")", zone.name));
    }
    if zone.priority > 0 {
        kept.push_str(&format!("\n\t\t(priority {})", zone.priority));
    }
    for polygon in &zone.outline.as_ref().unwrap().polygons {
        for line in polygon.outline.iter().chain(&polygon.holes) {
            let points = polyline_ring(line)
                .unwrap()
                .iter()
                .map(|&(x, y)| format!("(xy {} {})", mm(nm_to_mm(x)), mm(nm_to_mm(y))))
                .collect::<Vec<_>>()
                .join(" ");
            kept.push_str(&format!("\n\t\t(polygon (pts {points}))"));
        }
    }
    kept.push_str("\n\t)");
    format!("\n{kept}")
}

#[derive(Default)]
struct Double {
    zones: Vec<Zone>,
    staged: Vec<Zone>,
    /// UUIDs KiCad has updated, whose board text is rewritten.
    updated: BTreeSet<String>,
    /// Another writer's change to the board text since the list.
    drift: bool,
    drift_on_begin_commit: bool,
    /// KiCad resets the copper zone's clearance on update, as its API resets
    /// what the message does not carry.
    reset_clearance_on_update: bool,
    /// The copper zone is locked in KiCad, which writes `(locked yes)`.
    lock_copper: bool,
    commands: Vec<String>,
}

impl Double {
    fn text(&self) -> String {
        let mut text = native_board();
        for zone in self.zones.iter().rev() {
            let uuid = &zone.id.as_ref().unwrap().value;
            if !self.updated.contains(uuid) {
                continue;
            }
            let (start, end) = zone_span(&text, uuid);
            let block = text[start..end].to_string();
            text.replace_range(start..end, &rewritten_block(&block, zone));
        }
        if self.lock_copper {
            let marker = format!("(uuid \"{COPPER_UUID}\")");
            text = text.replacen(&marker, &format!("{marker}\n\t\t(locked yes)"), 1);
        }
        if self.drift {
            text.push('\n');
        }
        text
    }
}

fn ok(message: Option<prost_types::Any>) -> kiapi::common::ApiResponse {
    kiapi::common::ApiResponse {
        header: None,
        status: Some(kiapi::common::ApiResponseStatus {
            status: kiapi::common::ApiStatusCode::AsOk as i32,
            error_message: String::new(),
        }),
        message,
    }
}

fn spawn_double(board: &Path, state: Arc<Mutex<Double>>) -> MockIpcServer {
    let document = board_document(&board.to_string_lossy());
    MockIpcServer::spawn("edit-zone", move |request| {
        let message = request.message.expect("a command");
        let name = message
            .type_url
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_string();
        let mut st = state.lock().unwrap();
        st.commands.push(name.clone());
        match name.as_str() {
            "GetOpenDocuments" => ok(Some(builders::pack_any(
                &cmd::GetOpenDocumentsResponse {
                    documents: vec![document.clone()],
                },
                "kiapi.common.commands.GetOpenDocumentsResponse",
            ))),
            "SaveDocumentToString" => ok(Some(builders::pack_any(
                &cmd::SavedDocumentResponse {
                    document: Some(document.clone()),
                    contents: st.text(),
                },
                "kiapi.common.commands.SavedDocumentResponse",
            ))),
            "GetItems" => {
                let items = st
                    .zones
                    .iter()
                    .map(|zone| builders::pack_any(zone, ZONE_TYPE_URL))
                    .collect();
                ok(Some(builders::pack_any(
                    &cmd::GetItemsResponse {
                        header: None,
                        status: ItemRequestStatus::IrsOk as i32,
                        items,
                    },
                    "kiapi.common.commands.GetItemsResponse",
                )))
            }
            "GetItemsById" => {
                let asked = cmd::GetItemsById::decode(message.value.as_slice()).unwrap();
                let ids: Vec<String> = asked.items.into_iter().map(|id| id.value).collect();
                let items = st
                    .zones
                    .iter()
                    .filter(|zone| ids.contains(&zone.id.as_ref().unwrap().value))
                    .map(|zone| builders::pack_any(zone, ZONE_TYPE_URL))
                    .collect();
                ok(Some(builders::pack_any(
                    &cmd::GetItemsResponse {
                        header: None,
                        status: ItemRequestStatus::IrsOk as i32,
                        items,
                    },
                    "kiapi.common.commands.GetItemsResponse",
                )))
            }
            "BeginCommit" => {
                if st.drift_on_begin_commit {
                    st.drift = true;
                }
                ok(Some(builders::pack_any(
                    &cmd::BeginCommitResponse {
                        id: Some(Kiid {
                            value: "commit-edit-zone".into(),
                        }),
                    },
                    "kiapi.common.commands.BeginCommitResponse",
                )))
            }
            "EndCommit" => {
                let end = cmd::EndCommit::decode(message.value.as_slice()).unwrap();
                let staged = std::mem::take(&mut st.staged);
                if end.action == cmd::CommitAction::CmaCommit as i32 {
                    st.commands.push("EndCommit:commit".into());
                    for zone in staged {
                        let uuid = zone.id.clone().unwrap().value;
                        st.updated.insert(uuid.clone());
                        let slot = st
                            .zones
                            .iter_mut()
                            .find(|held| held.id.as_ref().unwrap().value == uuid)
                            .unwrap();
                        *slot = zone;
                    }
                } else {
                    st.commands.push("EndCommit:drop".into());
                }
                ok(Some(builders::pack_any(
                    &cmd::EndCommitResponse {},
                    "kiapi.common.commands.EndCommitResponse",
                )))
            }
            "UpdateItems" => {
                let update = cmd::UpdateItems::decode(message.value.as_slice()).unwrap();
                let mut results = Vec::new();
                for any in update.items {
                    let mut zone = Zone::decode(any.value.as_slice()).unwrap();
                    if st.reset_clearance_on_update {
                        if let Some(ZoneSettings::CopperSettings(settings)) = zone.settings.as_mut()
                        {
                            settings.clearance = None;
                        }
                    }
                    results.push(cmd::ItemUpdateResult {
                        status: Some(cmd::ItemStatus {
                            code: cmd::ItemStatusCode::IscOk as i32,
                            error_message: String::new(),
                        }),
                        item: Some(builders::pack_any(&zone, ZONE_TYPE_URL)),
                    });
                    st.staged.push(zone);
                }
                ok(Some(builders::pack_any(
                    &cmd::UpdateItemsResponse {
                        header: None,
                        status: ItemRequestStatus::IrsOk as i32,
                        updated_items: results,
                    },
                    "kiapi.common.commands.UpdateItemsResponse",
                )))
            }
            "RefillZones" => {
                for zone in &mut st.zones {
                    if zone.r#type == ZoneType::ZtCopper as i32 {
                        zone.filled = true;
                    }
                }
                ok(None)
            }
            other => kiapi::common::ApiResponse {
                header: None,
                status: Some(kiapi::common::ApiResponseStatus {
                    status: kiapi::common::ApiStatusCode::AsUnhandled as i32,
                    error_message: format!("unexpected command {other}"),
                }),
                message: None,
            },
        }
    })
}

struct Fixture {
    _dir: tempfile::TempDir,
    board: PathBuf,
    state: Arc<Mutex<Double>>,
    _server: MockIpcServer,
    handler: McpHandler,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("ecc83-pp.kicad_pcb");
    std::fs::write(&board, native_board()).unwrap();
    let board = board.canonicalize().unwrap();
    let state = Arc::new(Mutex::new(Double {
        zones: vec![
            Zone::decode(COPPER_ZONE).unwrap(),
            Zone::decode(RULE_AREA_ZONE).unwrap(),
        ],
        ..Double::default()
    }));
    let server = spawn_double(&board, state.clone());
    let handler = McpHandler::new(ServerConfig {
        ipc_address: server.address().to_string(),
        auto_load_toolsets: true,
        eager_toolsets: true,
        ..ServerConfig::default()
    })
    .await
    .expect("handler builds");
    Fixture {
        _dir: dir,
        board,
        state,
        _server: server,
        handler,
    }
}

async fn call(handler: &McpHandler, name: &str, arguments: Value) -> CallToolResult {
    let response = handler
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }))
        .await
        .expect("tools/call answers");
    assert!(response.error.is_none(), "{:?}", response.error);
    serde_json::from_value(response.result.unwrap()).expect("a CallToolResult")
}

fn body(result: &CallToolResult) -> Value {
    let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
        panic!("expected text");
    };
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

async fn listed_revision(fixture: &Fixture) -> String {
    let listed = call(
        &fixture.handler,
        "list_zones",
        json!({ "board": fixture.board, "board_source": "live" }),
    )
    .await;
    let listed = body(&listed);
    assert_eq!(listed["source"], "ipc", "{listed}");
    listed["revision"].as_str().unwrap().to_string()
}

fn sent(fixture: &Fixture, command: &str) -> usize {
    let st = fixture.state.lock().unwrap();
    st.commands.iter().filter(|name| *name == command).count()
}

fn rect(x1: f64, y1: f64, x2: f64, y2: f64) -> Value {
    json!([
        { "x": x1, "y": y1 }, { "x": x2, "y": y1 }, { "x": x2, "y": y2 }, { "x": x1, "y": y2 }
    ])
}

fn copper_settings(zone: &Zone) -> ZoneSettings {
    zone.settings
        .clone()
        .expect("the captured zone has settings")
}

#[tokio::test]
async fn edit_replaces_outline_with_a_hole_priority_and_name_and_keeps_the_rest() {
    let fixture = fixture().await;
    let original = Zone::decode(COPPER_ZONE).unwrap();
    let revision = listed_revision(&fixture).await;

    let result = call(
        &fixture.handler,
        TOOL,
        json!({
            "board": fixture.board,
            "uuid": COPPER_UUID,
            "revision": revision,
            "outline": {
                "outer": rect(120.0, 90.0, 175.0, 140.0),
                "holes": [rect(140.0, 110.0, 150.0, 120.0)]
            },
            "priority": 3,
            "name": "GND_POUR"
        }),
    )
    .await;
    let answer = body(&result);
    assert!(!result.is_error, "{answer}");
    assert_eq!(answer["outcome"]["status"], "complete", "{answer}");
    assert_eq!(answer["changed"], json!(["outline", "priority", "name"]));
    // Read back from KiCad, not echoed from the request.
    assert_eq!(answer["zone"]["name"], "GND_POUR");
    assert_eq!(answer["zone"]["priority"], 3);
    assert_eq!(answer["zone"]["net"], "GND");
    assert_eq!(answer["zone"]["outline"]["hole_count"], 1);
    assert_eq!(
        answer["zone"]["outline"]["holes"][0][0],
        json!({"x": 140.0, "y": 110.0})
    );
    assert_eq!(answer["previous"]["priority"], original.priority);
    assert_ne!(answer["revision"].as_str(), Some(revision.as_str()));

    {
        let st = fixture.state.lock().unwrap();
        let held = st
            .zones
            .iter()
            .find(|zone| zone.id.as_ref().unwrap().value == COPPER_UUID)
            .unwrap();
        assert_eq!(
            copper_settings(held),
            copper_settings(&original),
            "settings kept"
        );
        assert_eq!(held.layers, original.layers);
        assert_eq!(held.border, original.border);
        assert_eq!(held.outline.as_ref().unwrap().polygons[0].holes.len(), 1);
        assert_eq!(
            st.commands
                .iter()
                .filter(|name| *name == "UpdateItems")
                .count(),
            1
        );
        assert_eq!(
            st.commands
                .iter()
                .filter(|name| *name == "EndCommit:commit")
                .count(),
            1,
            "one KiCad commit"
        );
        assert!(st.commands.iter().any(|name| name == "RefillZones"));
    }

    // The fresh revision binds a further edit.
    let again = call(
        &fixture.handler,
        TOOL,
        json!({
            "board": fixture.board,
            "uuid": COPPER_UUID,
            "revision": answer["revision"],
            "priority": 3
        }),
    )
    .await;
    let again = body(&again);
    assert_eq!(again["unchanged"], true, "{again}");
    assert_eq!(
        sent(&fixture, "UpdateItems"),
        1,
        "an unchanged edit sends nothing"
    );
}

#[tokio::test]
async fn a_rule_area_takes_a_new_outline_and_name_but_no_priority() {
    let fixture = fixture().await;
    let revision = listed_revision(&fixture).await;

    let refused = call(
        &fixture.handler,
        TOOL,
        json!({
            "board": fixture.board, "uuid": RULE_AREA_UUID, "revision": revision,
            "priority": 2
        }),
    )
    .await;
    let refused = body(&refused);
    assert_eq!(refused["error"]["kind"], "invalid_argument", "{refused}");
    assert_eq!(refused["error"]["field"], "priority");
    assert_eq!(sent(&fixture, "BeginCommit"), 0);

    let edited = call(
        &fixture.handler,
        TOOL,
        json!({
            "board": fixture.board, "uuid": RULE_AREA_UUID, "revision": revision,
            "outline": { "outer": rect(60.0, 140.0, 200.0, 146.0) },
            "name": "edge keep-out"
        }),
    )
    .await;
    let edited = body(&edited);
    assert_eq!(edited["outcome"]["status"], "complete", "{edited}");
    assert_eq!(edited["zone"]["kind"], "rule_area");
    assert_eq!(edited["zone"]["name"], "edge keep-out");
    assert_eq!(edited["zone"]["outline"]["point_count"], 4);
    let st = fixture.state.lock().unwrap();
    let held = st
        .zones
        .iter()
        .find(|zone| zone.id.as_ref().unwrap().value == RULE_AREA_UUID)
        .unwrap();
    assert_eq!(
        held.settings,
        Zone::decode(RULE_AREA_ZONE).unwrap().settings,
        "keep-out flags kept"
    );
}

#[tokio::test]
async fn a_stale_revision_is_refused_before_any_commit() {
    let fixture = fixture().await;
    let revision = listed_revision(&fixture).await;
    fixture.state.lock().unwrap().drift = true;

    let result = call(
        &fixture.handler,
        TOOL,
        json!({ "board": fixture.board, "uuid": COPPER_UUID, "revision": revision, "name": "X" }),
    )
    .await;
    let answer = body(&result);
    assert_eq!(answer["error"]["kind"], "stale_target", "{answer}");
    assert_eq!(answer["outcome"]["status"], "failed");
    assert_eq!(sent(&fixture, "BeginCommit"), 0);
    assert_eq!(sent(&fixture, "UpdateItems"), 0);
}

#[tokio::test]
async fn a_board_changed_once_the_commit_opens_is_refused_and_dropped() {
    let fixture = fixture().await;
    let revision = listed_revision(&fixture).await;
    fixture.state.lock().unwrap().drift_on_begin_commit = true;

    let result = call(
        &fixture.handler,
        TOOL,
        json!({ "board": fixture.board, "uuid": COPPER_UUID, "revision": revision, "name": "X" }),
    )
    .await;
    let answer = body(&result);
    assert_eq!(answer["error"]["kind"], "stale_target", "{answer}");
    assert_eq!(sent(&fixture, "UpdateItems"), 0);
    assert_eq!(sent(&fixture, "EndCommit:drop"), 1);
    assert_eq!(sent(&fixture, "EndCommit:commit"), 0);
}

#[tokio::test]
async fn a_locked_zone_is_refused_before_any_commit() {
    let fixture = fixture().await;
    fixture.state.lock().unwrap().lock_copper = true;
    let revision = listed_revision(&fixture).await;
    let result = call(
        &fixture.handler,
        TOOL,
        json!({ "board": fixture.board, "uuid": COPPER_UUID, "revision": revision, "priority": 1 }),
    )
    .await;
    let answer = body(&result);
    assert_eq!(answer["error"]["kind"], "plan_blocked", "{answer}");
    assert!(
        answer["error"]["reasons"][0]
            .as_str()
            .unwrap()
            .contains("locked"),
        "{answer}"
    );
    assert_eq!(sent(&fixture, "BeginCommit"), 0);
}

#[tokio::test]
async fn an_unknown_uuid_is_an_invalid_argument() {
    let fixture = fixture().await;
    let revision = listed_revision(&fixture).await;
    let result = call(
        &fixture.handler,
        TOOL,
        json!({
            "board": fixture.board,
            "uuid": "00000000-0000-0000-0000-000000000bad",
            "revision": revision,
            "name": "X"
        }),
    )
    .await;
    let answer = body(&result);
    assert_eq!(answer["error"]["kind"], "invalid_argument", "{answer}");
    assert_eq!(answer["error"]["field"], "uuid");
    assert_eq!(sent(&fixture, "BeginCommit"), 0);
}

#[tokio::test]
async fn invalid_polygons_are_refused_before_kicad_is_asked() {
    let fixture = fixture().await;
    let cases = [
        (
            json!({ "outer": [{ "x": 0, "y": 0 }, { "x": 10, "y": 10 }, { "x": 10, "y": 0 }, { "x": 0, "y": 10 }] }),
            "outline.outer",
        ),
        (
            json!({ "outer": [{ "x": 0, "y": 0 }, { "x": 5, "y": 0 }, { "x": 10, "y": 0 }] }),
            "outline.outer",
        ),
        (
            json!({ "outer": rect(0.0, 0.0, 10.0, 10.0), "holes": [rect(8.0, 8.0, 12.0, 12.0)] }),
            "outline.holes[0]",
        ),
        (
            json!({ "outer": rect(0.0, 0.0, 10.0, 10.0), "holes": [rect(20.0, 20.0, 22.0, 22.0)] }),
            "outline.holes[0]",
        ),
        (
            json!({
                "outer": rect(0.0, 0.0, 10.0, 10.0),
                "holes": [rect(2.0, 2.0, 5.0, 5.0), rect(4.0, 4.0, 6.0, 6.0)]
            }),
            "outline.holes[1]",
        ),
    ];
    for (outline, field) in cases {
        let result = call(
            &fixture.handler,
            TOOL,
            json!({
                "board": fixture.board, "uuid": COPPER_UUID, "revision": "sha256:any",
                "outline": outline
            }),
        )
        .await;
        let answer = body(&result);
        assert_eq!(answer["error"]["kind"], "invalid_argument", "{answer}");
        assert_eq!(answer["error"]["field"], field, "{answer}");
    }
    assert!(
        fixture.state.lock().unwrap().commands.is_empty(),
        "nothing reaches KiCad"
    );

    let nothing = call(
        &fixture.handler,
        TOOL,
        json!({ "board": fixture.board, "uuid": COPPER_UUID, "revision": "sha256:any" }),
    )
    .await;
    assert_eq!(
        extract_error_kind(&nothing).as_deref(),
        Some("invalid_argument")
    );
}

#[tokio::test]
async fn a_setting_kicad_resets_on_update_is_an_uncertain_outcome() {
    let fixture = fixture().await;
    let revision = listed_revision(&fixture).await;
    fixture.state.lock().unwrap().reset_clearance_on_update = true;

    let result = call(
        &fixture.handler,
        TOOL,
        json!({ "board": fixture.board, "uuid": COPPER_UUID, "revision": revision, "priority": 5 }),
    )
    .await;
    let answer = body(&result);
    assert_eq!(
        answer["error"]["kind"], "mutation_outcome_uncertain",
        "{answer}"
    );
    assert_eq!(answer["outcome"]["status"], "uncertain");
    assert!(
        answer["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("settings"),
        "{answer}"
    );
    assert_eq!(
        answer["zone"]["priority"], 5,
        "the observed zone is reported"
    );
}

#[test]
fn geometry_checks_tell_simple_rings_and_strict_containment() {
    let square = vec![(0, 0), (10, 0), (10, 10), (0, 10)];
    assert!(ring_is_simple(&square));
    assert!(!ring_is_simple(&[(0, 0), (10, 10), (10, 0), (0, 10)]));
    // A spike folding back along its own edge.
    assert!(!ring_is_simple(&[(0, 0), (10, 0), (5, 0), (5, 5)]));
    assert_eq!(point_in_ring((5, 5), &square), Some(true));
    assert_eq!(point_in_ring((15, 5), &square), Some(false));
    assert_eq!(point_in_ring((10, 5), &square), None);
    assert!(same_outline(
        &Outline {
            outer: square.clone(),
            holes: vec![]
        },
        &Outline {
            outer: vec![(0, 10), (10, 10), (10, 0), (0, 0)],
            holes: vec![]
        }
    ));
}

#[test]
fn the_board_text_compare_allows_only_the_edited_heads() {
    let before = "(kicad_pcb (zone (uuid \"z\") (net 1) (polygon (pts (xy 0 0)))) \
                  (zone (uuid \"o\") (filled_polygon (pts (xy 1 1)))) (gr_text \"a\"))";
    let edited = "(kicad_pcb (zone (uuid \"z\") (net 1) (name \"N\") (priority 2) \
                  (polygon (pts (xy 5 5)))) (zone (uuid \"o\") (filled_polygon (pts (xy 2 2)))) \
                  (gr_text \"a\"))";
    assert!(board_text_changes(before, edited, "z").unwrap().is_empty());
    let reset = edited.replace("(net 1)", "(net 0)");
    assert!(!board_text_changes(before, &reset, "z").unwrap().is_empty());
    let other = edited.replace("(gr_text \"a\")", "(gr_text \"b\")");
    assert!(!board_text_changes(before, &other, "z").unwrap().is_empty());
}
