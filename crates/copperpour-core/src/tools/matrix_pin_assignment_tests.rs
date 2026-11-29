//! `suggest_matrix_pin_assignment` on KiCad 10.0.8 saves of a 4 × 4 matrix
//! wired to an ESP32-S3 (`tests/fixtures/matrix_pins_esp32s3_kicad10.README.md`).
//!
//! Expected pins come from the README's `kicad-cli` netlist of the schematic,
//! and expected angles from the README's coordinates, never from the code
//! under test.

use super::*;
use crate::mcp::handler::McpHandler;
use crate::tools::ServerConfig;

const NAMED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/matrix_pins_esp32s3_kicad10.kicad_pcb"
);
const UNNAMED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/matrix_pins_esp32s3_no_pin_names_kicad10.kicad_pcb"
);
const SHEET: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/matrix_pins_esp32s3_kicad10.kicad_sch"
);

/// Allowed pins in angle order around the package: GPIO33–37 on the right
/// (pins 38–42), GPIO38 and GPIO45–46 on the top (43, 51, 52), GPIO0–14 on
/// the left and bottom (5–19) and GPIO17–18 on the bottom (23, 24).
const PAD_ORDER: [&str; 25] = [
    "38", "39", "40", "41", "42", "43", "51", "52", "5", "6", "7", "8", "9", "10", "11", "12",
    "13", "14", "15", "16", "17", "18", "19", "23", "24",
];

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

async fn call(args: Value) -> CallToolResult {
    handle_suggest_matrix_pin_assignment(&args, &ctx())
        .await
        .unwrap()
}

async fn suggest_ok(args: Value) -> Value {
    let result = call(args).await;
    assert!(!result.is_error, "the tool errored: {result:?}");
    body(&result)
}

fn close(actual: &Value, expected: f64, tolerance: f64) {
    let actual = actual
        .as_f64()
        .unwrap_or_else(|| panic!("expected a number, got {actual}"));
    assert!(
        (actual - expected).abs() <= tolerance,
        "expected {expected}, got {actual}"
    );
}

fn net<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["nets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["net"] == name)
        .unwrap_or_else(|| panic!("no net {name} in {}", report["nets"]))
}

fn excluded<'a>(report: &'a Value, pin: &str) -> &'a Value {
    report["excluded_pins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["pin"] == pin)
        .unwrap_or_else(|| panic!("pin {pin} is not excluded"))
}

#[tokio::test]
async fn allowed_pins_follow_names_types_and_board_nets() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1" })).await;
    assert_eq!(r["mcu"]["pin_source"], "board_pads");
    assert_eq!(r["sources"]["pins"], "saved_board");
    assert_eq!(r["mcu"]["pin_count"], 57);
    assert_eq!(r["pad_order"], json!(PAD_ORDER));
    assert_eq!(r["excluded_pins"].as_array().unwrap().len(), 57 - 25);
    assert_eq!(excluded(&r, "25")["reason"], "dedicated_function");
    assert_eq!(excluded(&r, "25")["function"], "USB");
    assert_eq!(excluded(&r, "26")["reason"], "dedicated_function");
    assert_eq!(excluded(&r, "27")["reason"], "in_use");
    assert_eq!(excluded(&r, "27")["net"], "LED");
    assert_eq!(excluded(&r, "44")["reason"], "not_a_gpio_name");
    assert_eq!(excluded(&r, "4")["reason"], "not_bidirectional");
    assert_eq!(excluded(&r, "57")["reason"], "not_bidirectional");
    assert_eq!(r["classification"]["switch_side"], 4);
    assert_eq!(r["classification"]["diode_side"], 4);
    assert_eq!(r["writes"], false);
}

#[tokio::test]
async fn copper_arrival_is_where_the_escape_leaves_the_circle() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "arrival_radius_mm": 10 })).await;
    assert_eq!(r["arrival"]["method"], "copper");
    close(&r["arrival"]["radius_mm"], 10.0, 1e-9);
    assert_eq!(r["arrival"]["from_copper"], 8);
    // Each escape crosses 10 mm at its own pad's angle; PB5 and PB6 swapped.
    for (name, degrees) in [
        ("GP17", 163.836),
        ("GP18", 176.682),
        ("PB4", 189.866),
        ("PB5", 212.525),
        ("PB6", 202.087),
        ("PB7", 232.998),
        ("GP19", 242.447),
        ("GP20", 253.836),
    ] {
        let n = net(&r, name);
        assert_eq!(n["arrival_from"], "copper", "{name}");
        close(&n["arrival_deg"], degrees, 0.06);
        let point = n["arrival_point"].as_array().unwrap();
        let (x, y) = (point[0].as_f64().unwrap(), point[1].as_f64().unwrap());
        close(&json!((x - 200.0).hypot(y - 130.0)), 10.0, 2e-3);
    }
}

#[tokio::test]
async fn the_swapped_pair_is_one_crossing_and_the_proposal_swaps_it_back() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "arrival_radius_mm": 10 })).await;
    // Pads 11 and 13 are 10.44° apart; PB5 turns +10.44° and PB6 −10.44°.
    assert_eq!(r["current"]["crossings"], 1);
    assert_eq!(r["current"]["crossing_pairs"], json!([["PB5", "PB6"]]));
    close(
        &r["current"]["total_turn_deg"],
        2.0 * (212.525 - 202.087),
        0.1,
    );
    assert_eq!(r["status"], "suggested");
    assert_eq!(r["proposed"]["crossings"], 0);
    assert_eq!(r["proposed"]["nets_changed"], 2);
    close(&r["proposed"]["total_turn_deg"], 0.0, 0.1);
    assert_eq!(net(&r, "PB5")["current"][0]["pin"], "11");
    assert_eq!(net(&r, "PB5")["proposed"]["pin"], "13");
    assert_eq!(net(&r, "PB5")["proposed"]["name"], "GPIO8");
    assert_eq!(net(&r, "PB6")["proposed"]["pin"], "11");
    for (name, pin) in [
        ("GP17", "5"),
        ("GP18", "7"),
        ("PB4", "9"),
        ("PB7", "15"),
        ("GP19", "17"),
        ("GP20", "19"),
    ] {
        assert_eq!(net(&r, name)["proposed"]["pin"], pin, "{name}");
    }
}

#[tokio::test]
async fn default_radius_is_three_mm_past_the_farthest_pad_edge() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1" })).await;
    close(&r["arrival"]["radius_mm"], 4.720 + 3.0, 2e-3);
    close(&r["arrival"]["tie_mm"], 0.2, 1e-9);
    // One pad step: 0.4 mm at the corner pins' 4.320 mm, in degrees.
    close(&r["move_cost_deg"], (0.4f64 / 4.320).to_degrees(), 0.06);
}

#[tokio::test]
async fn pad_arrival_ignores_copper() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "arrival": "centroid" })).await;
    assert_eq!(r["arrival"]["from_copper"], 0);
    // PB4: pin 1 of column 0, (102.54, 94.92 + 19.05 r); GP17: row 0's
    // cathodes, (99.49 + 19.05 c, 107).
    assert_eq!(net(&r, "PB4")["arrival_from"], "centroid");
    close(&net(&r, "PB4")["arrival_deg"], 176.181, 0.06);
    close(&net(&r, "GP17")["arrival_deg"], 162.269, 0.06);

    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "arrival": "nearest_pad" })).await;
    // PB4's nearest pad is row 2's, (102.54, 133.02).
    assert_eq!(net(&r, "PB4")["arrival_from"], "nearest_pad");
    close(&net(&r, "PB4")["arrival_deg"], 181.775, 0.06);
}

#[tokio::test]
async fn the_schematic_names_pins_the_board_does_not() {
    let refused = call(json!({ "board": UNNAMED, "mcu": "U1" })).await;
    assert!(refused.is_error);
    let error = body(&refused);
    assert_eq!(error["error"]["kind"], "invalid_argument");
    assert_eq!(error["error"]["field"], "schematic");

    let r = suggest_ok(json!({
        "board": UNNAMED, "mcu": "U1", "schematic": SHEET, "arrival_radius_mm": 10
    }))
    .await;
    assert_eq!(r["mcu"]["pin_source"], "schematic");
    assert_eq!(r["sources"]["pins"], "saved_schematic");
    assert_eq!(
        r["source_evidence"]["schematic"]["schematic_state"],
        "saved_schematic"
    );
    assert_eq!(r["pad_order"], json!(PAD_ORDER));
    assert_eq!(excluded(&r, "25")["name"], "GPIO19/USB_D-");
    assert_eq!(r["current"]["crossings"], 1);
    assert_eq!(r["proposed"]["crossings"], 0);
}

#[tokio::test]
async fn exclude_pins_holds_pads_back() {
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "exclude_pins": ["10", "23"] })).await;
    assert_eq!(excluded(&r, "10")["reason"], "excluded_by_caller");
    assert_eq!(excluded(&r, "23")["reason"], "excluded_by_caller");
    let order: Vec<&str> = PAD_ORDER
        .iter()
        .copied()
        .filter(|p| *p != "10" && *p != "23")
        .collect();
    assert_eq!(r["pad_order"], json!(order));

    let unknown = call(json!({ "board": NAMED, "mcu": "U1", "exclude_pins": ["99"] })).await;
    assert!(unknown.is_error);
    assert_eq!(body(&unknown)["error"]["field"], "exclude_pins");
}

#[tokio::test]
async fn refuses_a_controller_it_cannot_find() {
    let missing = call(json!({ "board": NAMED, "mcu": "U9" })).await;
    assert!(missing.is_error);
    assert_eq!(body(&missing)["error"]["kind"], "invalid_argument");
    assert_eq!(body(&missing)["error"]["field"], "mcu");

    // R1 is on the board but not on the sheet.
    let unplaced = call(json!({ "board": NAMED, "mcu": "R1", "schematic": SHEET })).await;
    assert!(unplaced.is_error);
    assert_eq!(body(&unplaced)["error"]["field"], "schematic");

    let diode = call(json!({ "board": NAMED, "mcu": "D1" })).await;
    assert!(diode.is_error);
    assert_eq!(body(&diode)["error"]["field"], "mcu");

    let gone = call(json!({ "board": "/no/such/board.kicad_pcb", "mcu": "U1" })).await;
    assert_eq!(body(&gone)["error"]["kind"], "file_not_found");
}

/// The board with R1's footprint placed a second time under the same
/// reference. Derived from the KiCad save by copying one footprint block.
#[tokio::test]
async fn refuses_a_reference_two_footprints_share() {
    let source = std::fs::read_to_string(NAMED).unwrap();
    let reference = source.find("(property \"Reference\" \"R1\"\n").unwrap();
    let start = source[..reference].rfind("\n\t(footprint ").unwrap() + 1;
    let end = start + source[start..].find("\n\t)\n").unwrap() + 4;
    let copy = source[start..end].replace("(uuid \"", "(uuid \"a");
    let derived = format!("{}{}{}", &source[..end], copy, &source[end..]);
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("two_r1.kicad_pcb");
    std::fs::write(&board, derived).unwrap();
    let result = call(json!({ "board": board, "mcu": "R1" })).await;
    assert!(result.is_error);
    let error = body(&result);
    assert_eq!(error["error"]["field"], "mcu");
    assert!(
        error["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("2 footprints"),
        "{error}"
    );
}

#[tokio::test]
async fn too_few_allowed_pins_or_no_matrix_gives_no_proposal() {
    // Hold back 18 of the 25 allowed pins: 7 remain for 8 nets.
    let held: Vec<&str> = PAD_ORDER[..18].to_vec();
    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "exclude_pins": held })).await;
    assert_eq!(r["status"], "not_enough_pins");
    assert_eq!(r["needed_pins"], 8);
    assert_eq!(r["pad_order"].as_array().unwrap().len(), 7);
    assert!(r.get("proposed").is_none());

    let r = suggest_ok(json!({ "board": NAMED, "mcu": "U1", "switch_prefixes": ["XX"] })).await;
    assert_eq!(r["status"], "no_switches_matched");
    assert!(r.get("current").is_none());
}

#[tokio::test]
async fn limit_caps_the_listed_crossing_pairs_not_the_count() {
    let r = suggest_ok(json!({
        "board": NAMED, "mcu": "U1", "arrival_radius_mm": 10, "limit": 0
    }))
    .await;
    assert_eq!(r["current"]["crossings"], 1);
    assert_eq!(r["current"]["crossing_pairs"], json!([]));
}

#[tokio::test]
async fn served_dispatch_suggests_and_refuses_unknown_arguments() {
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
    let served = |arguments: Value| {
        let handler = &handler;
        async move {
            let response = handler
                .handle_message(json!({
                    "jsonrpc": "2.0", "id": 89, "method": "tools/call",
                    "params": { "name": "suggest_matrix_pin_assignment", "arguments": arguments }
                }))
                .await
                .expect("tools/call receives a response");
            let result: CallToolResult =
                serde_json::from_value(response.result.expect("a result")).unwrap();
            result
        }
    };
    let ok = served(json!({ "board": NAMED, "mcu": "U1", "arrival_radius_mm": 10 })).await;
    assert!(!ok.is_error, "{ok:?}");
    assert_eq!(body(&ok)["current"]["crossings"], 1);

    let typo = served(json!({ "board": NAMED, "mcu": "U1", "radius": 10 })).await;
    assert!(typo.is_error);
    assert_eq!(body(&typo)["error"]["kind"], "invalid_argument");
}

// ─── The model on its own ────────────────────────────────────────────────────

fn deg(d: f64) -> f64 {
    d.to_radians()
}

#[test]
fn paths_cross_once_per_whole_turn_their_difference_passes() {
    // Pads 10° apart, arrivals swapped: one crossing.
    assert_eq!(
        pair_crossings(deg(0.0), deg(10.0), deg(10.0), deg(-10.0)),
        1
    );
    // Same order at both ends: none.
    assert_eq!(pair_crossings(deg(0.0), deg(5.0), deg(10.0), deg(5.0)), 0);
    // The difference sweeps from −10° to 330°: past 0°, not 360°.
    assert_eq!(
        pair_crossings(deg(0.0), deg(170.0), deg(10.0), deg(-170.0)),
        1
    );
    // Ending at the same angle is a meeting, not a crossing.
    assert_eq!(
        pair_crossings(deg(0.0), deg(10.0), deg(20.0), deg(-10.0)),
        0
    );
}

#[test]
fn arrivals_closer_than_the_tie_are_not_ordered() {
    let assigned = [(0, deg(0.0)), (1, deg(10.0))];
    let swapped = Arrivals {
        angles: vec![deg(5.2), deg(5.0)],
        tie: deg(0.1),
    };
    assert_eq!(measure(&assigned, &swapped).crossings, 1);
    let tied = Arrivals {
        angles: vec![deg(5.2), deg(5.0)],
        tie: deg(0.5),
    };
    assert_eq!(measure(&assigned, &tied).crossings, 0);
}

#[test]
fn a_crossing_free_assignment_stays_unless_a_move_saves_more_than_it_costs() {
    // Five pads 10° apart, every net 3° past its current pad: shifting the
    // nets one pad on saves too little turn to pay for the moves.
    let pads = [deg(0.0), deg(10.0), deg(20.0), deg(30.0), deg(40.0)];
    let arrivals = Arrivals {
        angles: vec![deg(3.0), deg(13.0), deg(23.0), deg(33.0)],
        tie: 0.0,
    };
    let current = [Some(0), Some(1), Some(2), Some(3)];
    assert_eq!(
        propose(&arrivals, &pads, &current, deg(5.0)),
        Some(vec![0, 1, 2, 3])
    );
    // Every net 8° past its pad: moving each one pad on saves 6° for a cost of
    // 5°, so all move; with a 7° move cost none does.
    let arrivals = Arrivals {
        angles: vec![deg(8.0), deg(18.0), deg(28.0), deg(38.0)],
        tie: 0.0,
    };
    assert_eq!(
        propose(&arrivals, &pads, &current, deg(5.0)),
        Some(vec![1, 2, 3, 4])
    );
    assert_eq!(
        propose(&arrivals, &pads, &current, deg(7.0)),
        Some(vec![0, 1, 2, 3])
    );
    // More nets than pads: no proposal.
    assert_eq!(propose(&arrivals, &pads[..3], &current, deg(5.0)), None);
}

#[test]
fn gpio_names_and_dedicated_functions() {
    let matrix: BTreeSet<&str> = ["COL0"].into_iter().collect();
    let none = BTreeSet::new();
    let pin = |name: &str, kind: &str| PinInfo {
        name: name.to_string(),
        electrical_type: kind.to_string(),
    };
    let check = |name: &str, net: Option<&str>| {
        pin_exclusion("1", Some(&pin(name, "bidirectional")), net, &matrix, &none)
    };
    for allowed in [
        "GPIO12",
        "GP3",
        "IO21",
        "GPIO26/ADC0",
        "GPIO26_ADC0",
        "PA7",
        "P0.13",
        "P1_02",
    ] {
        assert_eq!(check(allowed, None), None, "{allowed}");
    }
    assert_eq!(check("GPIO4", Some("COL0")), None);
    assert_eq!(check("GPIO4", Some("unconnected-(U1-GPIO4-Pad7)")), None);
    assert_eq!(
        check("GPIO4", Some("LED")),
        Some(Exclusion::InUse("LED".into()))
    );
    for dedicated in [
        "PA13/SWDIO",
        "PA0/XTAL1",
        "PC6/~{RESET}",
        "GPIO19/USB_D-",
        "PB7_BOOT0",
    ] {
        assert!(
            matches!(
                check(dedicated, None),
                Some(Exclusion::DedicatedFunction(_))
            ),
            "{dedicated}"
        );
    }
    for other in ["SWDIO", "USB_DP", "QSPI_SD0", "MTCK", "XIN"] {
        assert_eq!(check(other, None), Some(Exclusion::NotGpioName), "{other}");
    }
    assert_eq!(
        pin_exclusion("1", Some(&pin("GPIO2", "input")), None, &matrix, &none),
        Some(Exclusion::NotSignalType("input".into()))
    );
}

/// The sheet with the controller's `lib_id` pointing at a symbol its
/// `lib_symbols` does not embed. Derived from the KiCad save by renaming the
/// placed symbol's `lib_id`.
#[tokio::test]
async fn a_sheet_without_the_controller_symbol_is_malformed() {
    let source = std::fs::read_to_string(SHEET).unwrap();
    let placed = "(lib_id \"MCU_Espressif:ESP32-S3\")";
    assert_eq!(source.matches(placed).count(), 1);
    let derived = source.replace(placed, "(lib_id \"MCU_Espressif:Missing\")");
    let dir = tempfile::tempdir().unwrap();
    let sheet = dir.path().join("missing_symbol.kicad_sch");
    std::fs::write(&sheet, derived).unwrap();
    let result = call(json!({ "board": UNNAMED, "mcu": "U1", "schematic": sheet })).await;
    assert!(result.is_error);
    assert_eq!(body(&result)["error"]["kind"], "malformed_file");
}

#[test]
fn a_crossing_free_current_assignment_is_kept_when_no_cyclic_order_matches_it() {
    // Nets 0 and 1 arrive 0.01° apart, inside the tie, in the reverse of their
    // pad order. The current assignment has no crossing; every order-preserving
    // matching swaps them and pays for two moves.
    let pads = [deg(0.0), deg(10.0), deg(20.0)];
    let arrivals = Arrivals {
        angles: vec![deg(5.01), deg(5.0), deg(20.0)],
        tie: deg(0.5),
    };
    let current = [Some(0), Some(1), Some(2)];
    assert_eq!(
        propose(&arrivals, &pads, &current, deg(5.0)),
        Some(vec![0, 1, 2])
    );
}
