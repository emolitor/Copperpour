//! `plan_zone_stitching` against `tests/fixtures/zone_stitching_kicad10`, a
//! board kicad-cli filled and saved. Its README lists what KiCad's own DRC
//! says about it: two GND pieces are unconnected (the B.Cu piece around U1
//! and the small B.Cu zone around U2), the B.Cu piece walled in around the
//! via at (110, 60) is not. The geometry the assertions measure against is the
//! generator's, not this module's.

use super::*;
use crate::mcp::handler::McpHandler;
use crate::tools::ServerConfig;

const FIXTURE: &str = include_str!("../../tests/fixtures/zone_stitching_kicad10.kicad_pcb");
const NETCLASS_PROJECT: &str =
    include_str!("../../tests/fixtures/netclass_diff_pair_kicad10.kicad_pro");

/// The SIG track on F.Cu across the island around U1, width 0.25.
const F_SIG_TRACK: (P, P, f64) = ((118.0, 60.0), (132.0, 60.0), 0.25);
/// The B.Cu SIG walls of the island around U1, width 0.25.
const U1_WALLS: [(P, P); 4] = [
    ((120.0, 55.0), (130.0, 55.0)),
    ((130.0, 55.0), (130.0, 65.0)),
    ((130.0, 65.0), (120.0, 65.0)),
    ((120.0, 65.0), (120.0, 55.0)),
];
/// U1's pads on B.Cu: 0.8 mm squares, GND then SIG.
const U1_PADS: [P; 2] = [(124.2, 62.5), (125.8, 62.5)];
/// U2's pads on B.Cu: 0.6 mm squares, GND then SIG.
const U2_PADS: [P; 2] = [(144.0, 65.0), (144.0, 68.0)];

fn board_in_temp_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zone_stitching.kicad_pcb");
    std::fs::write(&path, FIXTURE).unwrap();
    (dir, path)
}

async fn served(arguments: Value) -> (bool, Value) {
    let handler = McpHandler::new(ServerConfig {
        // Unreachable: no KiCad is consulted, and `auto` falls back to the file.
        ipc_address: String::new(),
        eager_toolsets: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let response = handler
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "plan_zone_stitching", "arguments": arguments }
        }))
        .await
        .unwrap();
    let result = response.result.unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    (
        result["isError"] == json!(true),
        serde_json::from_str(text).unwrap(),
    )
}

fn island_holding<'a>(body: &'a Value, pad: &str) -> &'a Value {
    body["islands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|island| island["pads"].as_array().unwrap().contains(&json!(pad)))
        .unwrap_or_else(|| panic!("no island holds {pad}: {body:#}"))
}

fn point(value: &Value) -> P {
    (value["x"].as_f64().unwrap(), value["y"].as_f64().unwrap())
}

/// Distance from `p` to an axis-aligned square pad of side `side` at `c`.
fn square_dist(p: P, c: P, side: f64) -> f64 {
    let h = side / 2.0;
    ((p.0 - c.0).abs() - h)
        .max(0.0)
        .hypot(((p.1 - c.1).abs() - h).max(0.0))
}

#[tokio::test]
async fn connected_pour_reports_no_islands() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) =
        served(json!({ "board": board, "net": "VCC", "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    assert_eq!(body["status"], "connected", "{body:#}");
    assert_eq!(body["zone_count"], 1);
    assert_eq!(body["group_count"], 1);
    assert_eq!(body["island_count"], 0);
    assert_eq!(body["plan"], json!({ "tracks": [], "vias": [] }));
    assert_eq!(body["sources"]["board"], "saved_board");
}

#[tokio::test]
async fn island_joined_only_through_a_via_is_not_an_island() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) = served(json!({ "board": board, "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    assert_eq!(body["net"], "GND");
    assert_eq!(body["status"], "islands_found");
    // Six filled pieces in the file, five of them GND.
    assert_eq!(body["fill_piece_count"], 5, "{body:#}");
    // The main group is the F.Cu pour, the outer B.Cu pour (through J1's pin)
    // and the walled-in B.Cu piece around the via at (110, 60).
    assert_eq!(body["main_group"]["piece_count"], 3, "{body:#}");
    assert_eq!(body["main_group"]["layers"], json!(["F.Cu", "B.Cu"]));
    assert_eq!(body["island_count"], 2, "{body:#}");
    for island in body["islands"].as_array().unwrap() {
        let b = &island["bbox"];
        let walled_in_by_via = b["min_x"].as_f64().unwrap() < 115.0
            && b["max_x"].as_f64().unwrap() > 105.0
            && b["min_y"].as_f64().unwrap() < 65.0;
        assert!(
            !walled_in_by_via,
            "the via-joined piece was reported: {island:#}"
        );
    }
}

#[tokio::test]
async fn real_island_gets_a_via_clear_of_other_nets() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) = served(json!({ "board": board, "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    let island = island_holding(&body, "U1.1");
    assert_eq!(island["layers"], json!(["B.Cu"]));
    assert_eq!(island["isolation"]["kind"], "no_layer_change");
    let proposal = &island["proposal"];
    assert_eq!(proposal["kind"], "via", "{island:#}");
    // No project file: KiCad's Default class applies (0.6 / 0.3, clearance 0.2).
    assert_eq!(body["rules"]["source"], "kicad_defaults");
    let via = &proposal["via"];
    assert_eq!(via["size"], 0.6);
    assert_eq!(via["drill"], 0.3);
    assert_eq!(via["net"], "GND");
    let at = point(&via["position"]);
    let (r, clearance) = (0.3, 0.2);
    // Inside the walls, so inside the island.
    assert!(
        at.0 > 120.125 + r && at.0 < 129.875 - r && at.1 > 55.125 + r && at.1 < 64.875 - r,
        "{at:?}"
    );
    let (a, b, w) = F_SIG_TRACK;
    assert!(
        seg_point_dist(at, a, b) - w / 2.0 >= r + clearance - 1e-9,
        "{at:?} too near the F.Cu SIG track"
    );
    for (a, b) in U1_WALLS {
        assert!(
            seg_point_dist(at, a, b) - 0.125 >= r + clearance - 1e-9,
            "{at:?} too near a wall"
        );
    }
    for pad in U1_PADS {
        assert!(
            square_dist(at, pad, 0.8) >= r + clearance - 1e-9,
            "{at:?} too near a U1 pad"
        );
    }
    // The plan carries it in apply_copper's shape.
    assert!(body["plan"]["vias"].as_array().unwrap().contains(via));
}

#[tokio::test]
async fn island_too_small_for_a_via_gets_a_track_and_a_via() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) = served(json!({ "board": board })).await;
    assert!(!is_error, "{body:#}");
    // `auto` with KiCad unreachable read the file and says so.
    assert_eq!(body["source_evidence"]["board_state"], "saved_board");
    let island = island_holding(&body, "U2.1");
    let proposal = &island["proposal"];
    assert_eq!(proposal["kind"], "track_and_via", "{island:#}");
    let track = &proposal["track"];
    assert_eq!(point(&track["start"]), U2_PADS[0]);
    assert_eq!(track["layer"], "B.Cu");
    assert_eq!(track["width"], 0.2);
    assert_eq!(track["net"], "GND");
    let at = point(&proposal["via"]["position"]);
    assert_eq!(point(&track["end"]), at);
    assert!(dist(at, U2_PADS[0]) <= TRACK_REACH_MM);
    for pad in U2_PADS {
        assert!(
            square_dist(at, pad, 0.6) >= 0.3 + 0.2 - 1e-9,
            "{at:?} too near a U2 pad"
        );
    }
    // The track keeps clear of U2's SIG pad, and the via of the VCC pour's
    // zone (140..150 x 72..80), which main GND fill does not cover.
    assert!(
        ring_seg_dist(
            &rounded_rect(0.6, 0.6, 0.0)
                .iter()
                .map(|(x, y)| (x + U2_PADS[1].0, y + U2_PADS[1].1))
                .collect::<Vec<_>>(),
            U2_PADS[0],
            at
        ) >= 0.1 + 0.2 - 1e-9
    );
    assert!(at.1 + 0.3 < 72.0, "{at:?} in the VCC zone");
    assert_eq!(body["plan"]["tracks"], json!([track]));
    assert_eq!(body["plan"]["vias"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn island_with_no_room_for_the_via_is_unresolved_with_a_reason() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) = served(json!({
        "board": board,
        "board_source": "saved",
        "via_diameter_mm": 6,
        "via_drill_mm": 3,
    }))
    .await;
    assert!(!is_error, "{body:#}");
    assert_eq!(body["island_count"], 2);
    assert_eq!(body["unresolved_count"], 2, "{body:#}");
    assert_eq!(body["rules"]["via_size_source"], "argument");
    assert_eq!(body["plan"], json!({ "tracks": [], "vias": [] }));
    let island = island_holding(&body, "U2.1");
    assert_eq!(island["proposal"]["kind"], "unresolved");
    let reason = island["proposal"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("6 mm via") && reason.contains("U2.1"),
        "{reason}"
    );
}

#[tokio::test]
async fn net_with_no_zones_returns_a_clear_result() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) =
        served(json!({ "board": board, "net": "SIG", "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    assert_eq!(body["status"], "no_zones");
    assert_eq!(body["zone_count"], 0);
    assert_eq!(body["island_count"], 0);
    assert!(body["note"]
        .as_str()
        .unwrap()
        .contains("no zone on net 'SIG'"));
}

#[tokio::test]
async fn unknown_net_and_drill_not_smaller_than_the_via_are_refused() {
    let (_dir, board) = board_in_temp_dir();
    let (is_error, body) =
        served(json!({ "board": board, "net": "gnd", "board_source": "saved" })).await;
    assert!(is_error);
    assert_eq!(body["error"]["kind"], "invalid_argument");
    assert_eq!(body["error"]["field"], "net");

    let (is_error, body) = served(json!({
        "board": board,
        "board_source": "saved",
        "via_diameter_mm": 0.4,
        "via_drill_mm": 0.4,
    }))
    .await;
    assert!(is_error);
    assert_eq!(body["error"]["field"], "via_drill_mm");
}

#[tokio::test]
async fn net_class_sets_via_size_and_clearance() {
    let (dir, board) = board_in_temp_dir();
    // KiCad's own project file, with GND assigned to its Power class (via
    // 0.8 / 0.4, clearance 0.3) as assign_net_to_class writes it.
    let mut project: Value = serde_json::from_str(NETCLASS_PROJECT).unwrap();
    project["net_settings"]["netclass_patterns"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "netclass": "Power", "pattern": "GND" }));
    std::fs::write(
        dir.path().join("zone_stitching.kicad_pro"),
        project.to_string(),
    )
    .unwrap();

    let (is_error, body) = served(json!({ "board": board, "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    assert_eq!(body["rules"]["source"], "project_file");
    assert_eq!(body["rules"]["net_class"], "Power");
    let via = &island_holding(&body, "U1.1")["proposal"]["via"];
    assert_eq!(via["size"], 0.8);
    assert_eq!(via["drill"], 0.4);
    let at = point(&via["position"]);
    let (a, b, w) = F_SIG_TRACK;
    assert!(
        seg_point_dist(at, a, b) - w / 2.0 >= 0.4 + 0.3 - 1e-9,
        "{at:?}"
    );
}

#[test]
fn fractured_fill_bridges_are_inside_not_boundary() {
    // A 10 x 10 square with a 2 x 2 hole, written as KiCad fractures it: the
    // hole joined to the outline by a zero-width bridge along y = 5.
    let ring = vec![
        (0.0, 0.0),
        (10.0, 0.0),
        (10.0, 10.0),
        (0.0, 10.0),
        (0.0, 5.0),
        (4.0, 5.0),
        (4.0, 6.0),
        (6.0, 6.0),
        (6.0, 4.0),
        (4.0, 4.0),
        (4.0, 5.0),
        (0.0, 5.0),
    ];
    let region = Region::new(vec![ring]).unwrap();
    assert!((region.area - 96.0).abs() < 1e-9);
    assert!(!region.contains((5.0, 5.0)), "inside the hole");
    assert!(
        region.holds_disc((2.0, 5.0), 1.0),
        "the bridge is not boundary"
    );
    assert!(!region.holds_disc((3.5, 5.0), 1.0), "the hole is");
}

/// The live reader, against a KiCad double holding the board: a GND zone on
/// both layers whose B.Cu fill is two pieces, the left one joined to F.Cu by
/// a via, and a SIG track on F.Cu across the right one.
#[tokio::test]
async fn live_board_is_read_over_ipc() {
    use copperpour_ipc::builders::pack_any;
    use kiapi::board::types as board;
    use kiapi::common::types as common;
    let mm = |v: f64| (v * 1e6).round() as i64;
    let vec2 = |x: f64, y: f64| common::Vector2 {
        x_nm: mm(x),
        y_nm: mm(y),
    };
    let square = |x0: f64, y0: f64, x1: f64, y1: f64| common::PolygonWithHoles {
        outline: Some(common::PolyLine {
            nodes: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .into_iter()
                .map(|(x, y)| common::PolyLineNode {
                    geometry: Some(common::poly_line_node::Geometry::Point(vec2(x, y))),
                })
                .collect(),
            closed: true,
        }),
        holes: Vec::new(),
    };
    let gnd = || {
        Some(board::Net {
            name: "GND".into(),
            ..Default::default()
        })
    };
    let zone = board::Zone {
        r#type: board::ZoneType::ZtCopper as i32,
        layers: vec![
            board::BoardLayer::BlFCu as i32,
            board::BoardLayer::BlBCu as i32,
        ],
        name: "gnd".into(),
        settings: Some(board::zone::Settings::CopperSettings(
            board::CopperZoneSettings {
                net: gnd(),
                ..Default::default()
            },
        )),
        filled: true,
        filled_polygons: vec![
            board::ZoneFilledPolygons {
                layer: board::BoardLayer::BlFCu as i32,
                shapes: Some(common::PolySet {
                    polygons: vec![square(0.0, 0.0, 20.0, 20.0)],
                }),
            },
            board::ZoneFilledPolygons {
                layer: board::BoardLayer::BlBCu as i32,
                shapes: Some(common::PolySet {
                    polygons: vec![square(0.0, 0.0, 9.0, 20.0), square(11.0, 0.0, 20.0, 20.0)],
                }),
            },
        ],
        ..Default::default()
    };
    let via = board::Via {
        position: Some(vec2(5.0, 10.0)),
        pad_stack: Some(board::PadStack {
            drill: Some(board::DrillProperties {
                start_layer: board::BoardLayer::BlFCu as i32,
                end_layer: board::BoardLayer::BlBCu as i32,
                diameter: Some(vec2(0.3, 0.3)),
                ..Default::default()
            }),
            copper_layers: vec![board::PadStackLayer {
                layer: board::BoardLayer::BlFCu as i32,
                size: Some(vec2(0.6, 0.6)),
                ..Default::default()
            }],
            ..Default::default()
        }),
        net: gnd(),
        ..Default::default()
    };
    let track = board::Track {
        start: Some(vec2(11.0, 10.0)),
        end: Some(vec2(20.0, 10.0)),
        width: Some(common::Distance { value_nm: mm(0.25) }),
        layer: board::BoardLayer::BlFCu as i32,
        net: Some(board::Net {
            name: "SIG".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let items = vec![
        pack_any(&zone, "kiapi.board.types.Zone"),
        pack_any(&via, "kiapi.board.types.Via"),
        pack_any(&track, "kiapi.board.types.Track"),
    ];

    let (_dir, board_path) = board_in_temp_dir();
    let server = crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(
        &board_path,
        move |command| {
            if command.type_url.ends_with("GetBoardEnabledLayers") {
                return Some(pack_any(
                    &kiapi::board::commands::BoardEnabledLayersResponse {
                        copper_layer_count: 2,
                        layers: vec![
                            board::BoardLayer::BlFCu as i32,
                            board::BoardLayer::BlBCu as i32,
                            board::BoardLayer::BlEdgeCuts as i32,
                        ],
                    },
                    "kiapi.board.commands.BoardEnabledLayersResponse",
                ));
            }
            if command.type_url.ends_with("GetItems") {
                return Some(pack_any(
                    &kiapi::common::commands::GetItemsResponse {
                        header: None,
                        status: common::ItemRequestStatus::IrsOk as i32,
                        items: items.clone(),
                    },
                    "kiapi.common.commands.GetItemsResponse",
                ));
            }
            None
        },
    );
    let handler = McpHandler::new(ServerConfig {
        ipc_address: server.address().to_string(),
        eager_toolsets: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let response = handler
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "plan_zone_stitching", "arguments": { "board": board_path, "board_source": "live" } }
        }))
        .await
        .unwrap();
    let result = response.result.unwrap();
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_ne!(result["isError"], json!(true), "{body:#}");
    assert_eq!(body["sources"]["board"], "ipc", "{body:#}");
    assert_eq!(body["fill_piece_count"], 3);
    assert_eq!(body["main_group"]["piece_count"], 2, "{body:#}");
    assert_eq!(body["island_count"], 1);
    let island = &body["islands"][0];
    assert_eq!(island["layers"], json!(["B.Cu"]));
    assert_eq!(island["bbox"]["min_x"], 11.0);
    assert_eq!(island["isolation"]["kind"], "no_connections");
    let at = point(&island["proposal"]["via"]["position"]);
    assert!(at.0 >= 11.3 && at.0 <= 19.7, "{at:?}");
    assert!(
        (at.1 - 10.0).abs() >= 0.125 + 0.3 + 0.2 - 1e-9,
        "{at:?} too near the SIG track"
    );
}

#[tokio::test]
async fn via_keepout_moves_the_proposal_out_of_the_rule_area() {
    let (_dir, board) = board_in_temp_dir();
    // A rule area keeping vias out of the top of U1's island, in the form
    // KiCad writes one (copperpour-ipc/tests/fixtures/live_ipc.kicad_pcb).
    let keepout = "\t(zone\n\t\t(net 0)\n\t\t(net_name \"\")\n\t\t(layers \"F.Cu\" \"B.Cu\")\n\
        \t\t(uuid \"5d2bb4f4-1c57-4c55-9a43-0b2b7d0f3a11\")\n\t\t(hatch full 0.5)\n\
        \t\t(connect_pads\n\t\t\t(clearance 0)\n\t\t)\n\t\t(min_thickness 0.25)\n\
        \t\t(keepout\n\t\t\t(tracks allowed)\n\t\t\t(vias not_allowed)\n\t\t\t(pads allowed)\n\
        \t\t\t(copperpour allowed)\n\t\t\t(footprints allowed)\n\t\t)\n\
        \t\t(polygon\n\t\t\t(pts\n\t\t\t\t(xy 119 54) (xy 131 54) (xy 131 60.9) (xy 119 60.9)\n\t\t\t)\n\t\t)\n\t)\n";
    let end = FIXTURE.rfind(')').unwrap();
    std::fs::write(
        &board,
        format!("{}{keepout}{}", &FIXTURE[..end], &FIXTURE[end..]),
    )
    .unwrap();

    let (is_error, body) = served(json!({ "board": board, "board_source": "saved" })).await;
    assert!(!is_error, "{body:#}");
    let proposal = &island_holding(&body, "U1.1")["proposal"];
    assert_eq!(proposal["kind"], "via", "{proposal:#}");
    let at = point(&proposal["via"]["position"]);
    assert!(at.1 - 0.3 >= 60.9 - 1e-9, "{at:?} inside the via keep-out");
    for pad in U1_PADS {
        assert!(
            square_dist(at, pad, 0.8) >= 0.3 + 0.2 - 1e-9,
            "{at:?} too near a U1 pad"
        );
    }
}
