//! `report_key_matrix` on two KiCad 10.0.8 resaves of generated 4-row
//! matrices (`tests/fixtures/key_matrix_kicad10.README.md`).
//!
//! Every expected number below is worked out by hand from the coordinates
//! the README lists, never from the code under test. Stems are on a 19.05 mm
//! grid, so P = 19.05 mm.

use super::*;
use crate::mcp::handler::McpHandler;
use crate::tools::ServerConfig;

const SINGLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/key_matrix_single_diodes_kicad10.kicad_pcb"
);
const DUAL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/key_matrix_dual_diodes_kicad10.kicad_pcb"
);
const P: f64 = 19.05;

fn ctx() -> ToolContext {
    ToolContext::new(
        ServerConfig::default(),
        std::sync::Arc::new(crate::router::ToolRouter::new()),
    )
}

fn body(result: &CallToolResult) -> Value {
    match result.content.first() {
        Some(crate::mcp::protocol::ToolContent::Text { text }) => {
            serde_json::from_str(text).expect("a JSON body")
        }
        other => panic!("expected text content, got {other:?}"),
    }
}

async fn report(board: &str, extra: Value) -> Value {
    let mut args = json!({ "board": board });
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    let result = handle_report_key_matrix(&args, &ctx()).await.unwrap();
    assert!(!result.is_error, "report_key_matrix errored: {result:?}");
    body(&result)
}

fn close(actual: &Value, expected: f64) {
    let actual = actual
        .as_f64()
        .unwrap_or_else(|| panic!("expected a number, got {actual}"));
    assert!(
        (actual - expected).abs() < 1e-3,
        "expected {expected}, got {actual}"
    );
}

fn backbone<'a>(report: &'a Value, net: &str) -> &'a Value {
    report["backbones"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["net"] == net)
        .unwrap_or_else(|| panic!("no backbone {net} in {}", report["backbones"]))
}

/// Columns are named PB4–PB7 and rows GP17–GP20, as boards named after MCU
/// pins do; the classes come from the footprints each net touches.
#[tokio::test]
async fn classifies_matrix_nets_by_the_footprints_they_touch() {
    let r = report(SINGLE, json!({})).await;
    assert_eq!(r["status"], "measured");
    let c = &r["classification"];
    assert_eq!(c["switch_footprints"], 16);
    assert_eq!(c["diode_footprints"], 16);
    assert_eq!(c["matrix_switches"], 16);
    assert_eq!(c["switch_side_backbones"], 4);
    assert_eq!(c["diode_side_backbones"], 4);
    assert_eq!(c["key_links"], 16);
    assert_eq!(c["key_links_with_alternate_switches"], 0);
    assert_eq!(c["diodes_serving_several_keys"], 0);
    assert_eq!(c["unclassified_switch_nets"], 0);
    assert_eq!(c["stems"]["centre_hole"], 16);
    for net in ["PB4", "PB5", "PB6", "PB7"] {
        assert_eq!(backbone(&r, net)["class"], "switch_side");
        assert_eq!(backbone(&r, net)["switches_served"], 4);
        assert_eq!(backbone(&r, net)["key_positions_served"], 4);
        assert_eq!(backbone(&r, net)["diodes"], 0);
    }
    for net in ["GP17", "GP18", "GP19", "GP20"] {
        assert_eq!(backbone(&r, net)["class"], "diode_side");
        assert_eq!(backbone(&r, net)["switches_served"], 4);
        assert_eq!(backbone(&r, net)["diodes"], 4);
    }
    assert_eq!(r["sources"]["board"], "saved_board");
    assert_eq!(r["source_evidence"]["board_state"], "saved_board");
    assert_eq!(r["source_evidence"]["excludes_unsaved_editor_state"], true);
}

/// PB4: three straight F.Cu pitches between pin-1 pads stacked on one x.
/// PB7: the rows 1–2 link detours F.Cu 7.05, B.Cu (8, 6) = 10, F.Cu
/// (−8, 6) = 10, so 2P + 17.05 on F.Cu and 10 on B.Cu; its bounding box is
/// 8 mm wide and 3P tall. GP17: four 1.5 mm F.Cu stubs from the cathodes
/// to vias, and three P-long B.Cu runs; its box is 3P by 1.5 mm.
#[tokio::test]
async fn backbone_copper_detour_and_vias_follow_the_tracks() {
    let r = report(SINGLE, json!({})).await;

    let pb4 = backbone(&r, "PB4");
    close(&pb4["copper_mm"], 3.0 * P);
    close(&pb4["copper_by_layer_mm"]["F.Cu"], 3.0 * P);
    close(&pb4["copper_per_switch_mm"], 3.0 * P / 4.0);
    close(&pb4["detour_ratio"], 1.0);
    assert_eq!(pb4["via_count"], 0);

    let pb7 = backbone(&r, "PB7");
    let pb7_len = 2.0 * P + 17.05 + 10.0;
    close(&pb7["copper_by_layer_mm"]["F.Cu"], 2.0 * P + 17.05);
    close(&pb7["copper_by_layer_mm"]["B.Cu"], 10.0);
    close(&pb7["bbox_diagonal_mm"], 8.0f64.hypot(3.0 * P));
    close(&pb7["detour_ratio"], pb7_len / 8.0f64.hypot(3.0 * P));
    assert_eq!(pb7["via_count"], 2);

    let gp17 = backbone(&r, "GP17");
    close(&gp17["copper_by_layer_mm"]["F.Cu"], 6.0);
    close(&gp17["copper_by_layer_mm"]["B.Cu"], 3.0 * P);
    close(&gp17["copper_per_switch_mm"], (6.0 + 3.0 * P) / 4.0);
    close(
        &gp17["detour_ratio"],
        (6.0 + 3.0 * P) / (3.0 * P).hypot(1.5),
    );
    assert_eq!(gp17["via_count"], 4);

    let rows = &r["backbone_totals"]["diode_side"];
    assert_eq!(rows["count"], 4);
    assert_eq!(rows["via_count"], 16);
    close(
        &rows["whole_net_layer_share"]["B.Cu"],
        3.0 * P / (6.0 + 3.0 * P),
    );
    close(&r["key_link_copper"]["copper_mm"], 16.0 * 9.54);
    close(&r["key_link_copper"]["median_copper_mm"], 9.54);
}

/// Twelve vertical neighbour pairs share a column and twelve horizontal
/// pairs a row. Column links are P on F.Cu except the detour (17.05 F.Cu,
/// 10 B.Cu, two vias); row links are 1.5 + 1.5 on F.Cu and P on B.Cu with a
/// via at each end.
#[tokio::test]
async fn local_links_give_each_backbone_class_its_layer() {
    let r = report(SINGLE, json!({})).await;
    let cols = &r["local_links"]["switch_side"];
    assert_eq!(cols["attempted"], 12);
    assert_eq!(cols["recovered"], 12);
    assert_eq!(cols["skipped_shared_terminal"], 0);
    close(&cols["copper_by_layer_mm"]["F.Cu"], 11.0 * P + 17.05);
    close(&cols["copper_by_layer_mm"]["B.Cu"], 10.0);
    close(
        &cols["layer_share"]["F.Cu"],
        (11.0 * P + 17.05) / (11.0 * P + 27.05),
    );
    assert_eq!(cols["vias_traversed"], 2);
    assert_eq!(cols["recovered_orientation"]["vertical"], 12);
    assert_eq!(cols["axis"], "vertical");

    let rows = &r["local_links"]["diode_side"];
    assert_eq!(rows["attempted"], 12);
    assert_eq!(rows["recovered"], 12);
    close(&rows["copper_by_layer_mm"]["F.Cu"], 36.0);
    close(&rows["copper_by_layer_mm"]["B.Cu"], 12.0 * P);
    close(&rows["layer_share"]["B.Cu"], 12.0 * P / (36.0 + 12.0 * P));
    assert_eq!(rows["vias_traversed"], 24);
    assert_eq!(rows["axis"], "horizontal");

    let convention = &r["convention"];
    assert_eq!(convention["one_direction_per_layer"], true);
    assert_eq!(convention["switch_side_local"]["dominant_layer"], "F.Cu");
    assert_eq!(convention["diode_side_local"]["dominant_layer"], "B.Cu");
    assert!(convention["summary"]
        .as_str()
        .unwrap()
        .contains("one direction per layer"));
}

/// Sixteen row vias sit 8.5 mm below their stems; the column detour's first
/// via is (2.54, 1.97) from its stem and its second (10.54, 7.97).
#[tokio::test]
async fn vias_are_bucketed_by_their_square_distance_to_the_nearest_stem() {
    let r = report(SINGLE, json!({ "limit": 3 })).await;
    let vias = &r["vias"];
    assert_eq!(vias["matrix_via_count"], 18);
    close(&vias["per_matrix_switch"], 18.0 / 16.0);
    assert_eq!(vias["by_class"]["diode_side"], 16);
    assert_eq!(vias["by_class"]["switch_side"], 2);
    assert_eq!(vias["distance_buckets"]["inside_centre_square"], 1);
    assert_eq!(vias["distance_buckets"]["centre_to_cell_edge"], 16);
    assert_eq!(vias["distance_buckets"]["outside_key_cell"], 1);
    close(&vias["bucket_bounds_mm"]["key_cell_half"], P / 2.0);
    assert_eq!(vias["shown"], 3);
    assert_eq!(vias["truncated"], true);
}

/// Each key link runs at x = stem − 3.81 past the 1.7 mm hole at stem −
/// 5.08: 1.27 − 0.85 − 0.125 = 0.295 mm. The nearest other-net plated hole
/// is the next row's 1.5 mm pin 1, 5.47 mm below each B.Cu row run:
/// 5.47 − 0.75 − 0.125 = 4.595 mm.
#[tokio::test]
async fn switch_hole_clearance_reports_the_closest_plated_and_unplated_holes() {
    let r = report(SINGLE, json!({})).await;
    let holes = &r["switch_hole_clearance"];
    close(&holes["unplated"]["gap_mm"], 0.295);
    close(&holes["unplated"]["hole_diameter_mm"], 1.7);
    assert_eq!(holes["unplated"]["layer"], "F.Cu");
    assert!(holes["unplated"]["net"]
        .as_str()
        .unwrap()
        .starts_with("Net-(D"));
    close(&holes["plated"]["gap_mm"], 4.595);
    close(&holes["plated"]["hole_diameter_mm"], 1.5);
    assert_eq!(holes["plated"]["layer"], "B.Cu");
    close(&holes["closest"][0]["gap_mm"], 0.295);
}

/// Sixteen BAV70 packages each serve two keys of one row. Rows R0–R3 are
/// F.Cu: 2 mm stubs from each common cathode and 2P runs between packages.
/// Columns C0–C7 run straight on B.Cu. Neighbours on one package share its
/// cathode, so only the pairs across packages are followed: 2 + 2P + 2.
#[tokio::test]
async fn a_dual_diode_package_serves_two_keys() {
    let r = report(DUAL, json!({})).await;
    let c = &r["classification"];
    assert_eq!(c["switch_footprints"], 32);
    assert_eq!(c["diode_footprints"], 16);
    assert_eq!(c["key_links"], 32);
    assert_eq!(c["diodes_serving_several_keys"], 16);
    assert_eq!(c["switch_side_backbones"], 8);
    assert_eq!(c["diode_side_backbones"], 4);

    let r0 = backbone(&r, "R0");
    assert_eq!(r0["class"], "diode_side");
    assert_eq!(r0["diodes"], 4);
    assert_eq!(r0["switches_served"], 8);
    let row_len = 4.0 * 2.0 + 3.0 * 2.0 * P;
    close(&r0["copper_by_layer_mm"]["F.Cu"], row_len);
    close(&r0["copper_per_switch_mm"], row_len / 8.0);
    close(&r0["detour_ratio"], row_len / (6.0 * P).hypot(2.0));
    assert_eq!(backbone(&r, "C0")["switches_served"], 4);

    let rows = &r["local_links"]["diode_side"];
    assert_eq!(rows["skipped_shared_terminal"], 16);
    assert_eq!(rows["attempted"], 12);
    assert_eq!(rows["recovered"], 12);
    close(&rows["copper_mm"], 12.0 * (4.0 + 2.0 * P));
    close(&rows["layer_share"]["F.Cu"], 1.0);
    let cols = &r["local_links"]["switch_side"];
    assert_eq!(cols["recovered"], 24);
    close(&cols["layer_share"]["B.Cu"], 1.0);

    assert_eq!(r["convention"]["one_direction_per_layer"], true);
    assert_eq!(
        r["convention"]["switch_side_local"]["dominant_layer"],
        "B.Cu"
    );
    assert_eq!(r["vias"]["matrix_via_count"], 0);
    close(&r["vias"]["per_matrix_switch"], 0.0);
}

/// Footprint patterns replace reference prefixes: a pattern no footprint
/// matches finds no switch, and the report says so instead of a convention.
#[tokio::test]
async fn footprint_patterns_replace_reference_prefixes() {
    let r = report(
        SINGLE,
        json!({ "switch_footprints": ["Button_Switch_Keyboard:SW_Alps_*"] }),
    )
    .await;
    assert_eq!(r["status"], "no_switches_matched");
    assert_eq!(
        r["classification"]["switch_rule"]["by"],
        "footprint_pattern"
    );
    assert_eq!(r["convention"]["one_direction_per_layer"], Value::Null);
    assert!(r["convention"]["reason"].is_string());

    let r = report(
        DUAL,
        json!({ "switch_footprints": ["Button_Switch_Keyboard:SW_Cherry_MX_?.00u_*"] }),
    )
    .await;
    assert_eq!(r["classification"]["switch_footprints"], 32);
}

#[tokio::test]
async fn refuses_missing_files_malformed_boards_and_bad_options() {
    let missing = handle_report_key_matrix(&json!({ "board": "/nonexistent/x.kicad_pcb" }), &ctx())
        .await
        .unwrap();
    assert!(missing.is_error);
    assert_eq!(body(&missing)["error"]["kind"], "file_not_found");

    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("not_a_board.kicad_pcb");
    std::fs::write(&schematic, "(kicad_sch (version 20250114))").unwrap();
    let malformed = handle_report_key_matrix(&json!({ "board": schematic }), &ctx())
        .await
        .unwrap();
    assert!(malformed.is_error);
    assert_eq!(body(&malformed)["error"]["kind"], "malformed_file");

    for args in [
        json!({ "board": SINGLE, "switch_prefixes": [] }),
        json!({ "board": SINGLE, "diode_prefixes": "D" }),
        json!({ "board": SINGLE, "key_pitch_mm": 0 }),
        json!({ "board": SINGLE, "limit": -1 }),
    ] {
        let refused = handle_report_key_matrix(&args, &ctx()).await.unwrap();
        assert!(refused.is_error, "{args}");
        assert_eq!(
            body(&refused)["error"]["kind"],
            "invalid_argument",
            "{args}"
        );
    }
}

/// Through served `tools/call`: the advertised schema accepts the options and
/// refuses an unknown one before the handler runs.
#[tokio::test]
async fn served_dispatch_measures_and_refuses_unknown_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let handler = McpHandler::new(ServerConfig {
        kicad_cli: String::new(),
        kicad_binary: String::new(),
        ipc_address: format!("ipc://{}", dir.path().join("no-kicad.sock").display()),
        project_dir: None,
        jlcpcb_db_path: None,
        auto_load_toolsets: true,
        eager_toolsets: true,
    })
    .await
    .expect("handler builds");
    let call = |arguments: Value| {
        let handler = &handler;
        async move {
            let response = handler
                .handle_message(json!({
                    "jsonrpc": "2.0", "id": 88, "method": "tools/call",
                    "params": { "name": "report_key_matrix", "arguments": arguments }
                }))
                .await
                .expect("tools/call receives a response");
            let result: CallToolResult =
                serde_json::from_value(response.result.expect("a result")).unwrap();
            result
        }
    };
    let ok = call(json!({ "board": DUAL, "key_pitch_mm": 19.05, "diode_prefixes": ["D"] })).await;
    assert!(!ok.is_error, "{ok:?}");
    assert_eq!(body(&ok)["classification"]["key_links"], 32);

    let typo = call(json!({ "board": DUAL, "pitch": 19.05 })).await;
    assert!(typo.is_error);
    assert_eq!(body(&typo)["error"]["kind"], "invalid_argument");
}

#[test]
fn arc_length_follows_the_circle_through_its_midpoint() {
    let r = 5.0;
    let mid = (
        r * std::f64::consts::FRAC_1_SQRT_2,
        r * std::f64::consts::FRAC_1_SQRT_2,
    );
    let quarter = arc_length((r, 0.0), mid, (0.0, r));
    assert!((quarter - std::f64::consts::FRAC_PI_2 * r).abs() < 1e-9);
    let major = arc_length((r, 0.0), (-mid.0, -mid.1), (0.0, r));
    assert!((major - 1.5 * std::f64::consts::PI * r).abs() < 1e-9);
}

#[test]
fn reference_prefixes_need_a_digit_after_them() {
    let rule = PartRule::Prefixes(vec!["D".into(), "SW".into()]);
    assert!(rule.matches("D12", ""));
    assert!(rule.matches("SW3", ""));
    assert!(!rule.matches("DS1", ""));
    assert!(!rule.matches("SWITCH1", ""));
    assert!(glob_matches(
        "Package_TO_SOT_SMD:SOT-23*",
        "Package_TO_SOT_SMD:SOT-23-3"
    ));
    assert!(!glob_matches(
        "Package_TO_SOT_SMD:SOT-23",
        "Package_TO_SOT_SMD:SOT-23-3"
    ));
}

/// The single-diode board with MX1's footprint placed a second time as MX17
/// on the same nets: an alternate footprint of the same key, as multi-layout
/// boards carry. Derived from the KiCad save by copying one footprint block.
#[tokio::test]
async fn alternate_switch_footprints_share_one_key_position() {
    let source = std::fs::read_to_string(SINGLE).unwrap();
    let reference = source.find("(property \"Reference\" \"MX1\"\n").unwrap();
    let start = source[..reference].rfind("\n\t(footprint ").unwrap() + 1;
    let end = start + source[start..].find("\n\t)\n").unwrap() + 4;
    let copy = source[start..end]
        .replace("\"MX1\"", "\"MX17\"")
        .replace("(uuid \"", "(uuid \"a");
    let derived = format!("{}{}{}", &source[..end], copy, &source[end..]);
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("alternates.kicad_pcb");
    std::fs::write(&board, derived).unwrap();

    let r = report(board.to_str().unwrap(), json!({})).await;
    let c = &r["classification"];
    assert_eq!(c["switch_footprints"], 17);
    assert_eq!(c["key_links"], 16);
    assert_eq!(c["key_links_with_alternate_switches"], 1);
    assert_eq!(c["matrix_switches"], 17);
    let pb4 = backbone(&r, "PB4");
    assert_eq!(pb4["switches_served"], 5);
    assert_eq!(pb4["key_positions_served"], 4);
    close(&pb4["copper_per_key_position_mm"], 3.0 * P / 4.0);
    assert_eq!(backbone(&r, "GP17")["key_positions_served"], 4);
    assert_eq!(backbone(&r, "GP17")["switches_served"], 5);
}
