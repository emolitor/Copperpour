//! Unit checks of `plan_net_reroute`'s pieces and of `route_specctra_dsn`'s
//! `router_preset`. The trial itself needs KiCad and Freerouting and is
//! exercised live (see the migration note).
use super::*;
use crate::autorouting::freerouting::{merge_router_settings, router_preset_settings};

const LOCKED: &str = include_str!("../../tests/fixtures/specctra_two_resistors_locked.kicad_pcb");

fn nets(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// Leaving a net's copper out removes exactly its tracks and vias, keeps
/// every other item, and leaves a board that still parses.
#[test]
fn a_nets_copper_is_left_out_of_the_board_text_and_nothing_else() {
    let count = |text: &str, tag: &str| direct_children_with_tag(text, "kicad_pcb", tag).len();
    assert_eq!(count(LOCKED, "segment"), 1);
    assert_eq!(count(LOCKED, "via"), 1);
    let (without_gnd, left_out) = without_net_copper(LOCKED, &nets(&["GND"])).unwrap();
    assert_eq!(left_out, 2);
    assert_eq!(count(&without_gnd, "segment"), 0);
    assert_eq!(count(&without_gnd, "via"), 0);
    assert_eq!(count(&without_gnd, "footprint"), count(LOCKED, "footprint"));
    parse_sexp(&without_gnd).unwrap();
    // The pads keep their nets: only routing items go.
    assert_eq!(without_gnd.matches("(net \"GND\")").count(), 2);

    let (without_vcc, left_out) = without_net_copper(LOCKED, &nets(&["VCC"])).unwrap();
    assert_eq!(left_out, 0);
    assert_eq!(without_vcc, LOCKED);
}

#[test]
fn acceptance_criteria_default_and_are_checked() {
    let accept = parse_accept(&json!({})).unwrap();
    assert!(accept.require_complete);
    assert_eq!(accept.max_via_change, 0);
    assert_eq!(accept.max_length_ratio, 1.15);
    assert_eq!(accept.length_slack_mm, 5.0);

    let accept = parse_accept(&json!({"accept": {
        "max_via_change": -1, "max_layer_increase_mm": {"F.Cu": 10}
    }}))
    .unwrap();
    assert_eq!(accept.max_via_change, -1);
    assert_eq!(accept.max_layer_increase_mm["F.Cu"], 10.0);

    for (bad, field) in [
        (
            json!({"accept": {"max_length_ratio": 0.9}}),
            "accept.max_length_ratio",
        ),
        (
            json!({"accept": {"length_slack_mm": -1}}),
            "accept.length_slack_mm",
        ),
        (json!({"accept": {"fewer": true}}), "accept"),
        (
            json!({"accept": {"max_layer_increase_mm": {"F.Cu": -2}}}),
            "accept.max_layer_increase_mm",
        ),
    ] {
        let refusal = parse_accept(&bad).unwrap_err();
        assert!(refusal.is_error);
        assert_eq!(body(&refusal)["error"]["field"], field, "{bad}");
    }
}

/// Each criterion refuses on its own, and a trial meeting all is accepted.
#[test]
fn a_trial_is_judged_against_each_criterion() {
    let accept = Accept {
        require_complete: true,
        max_via_change: 0,
        max_length_ratio: 1.15,
        length_slack_mm: 5.0,
        max_layer_increase_mm: [("F.Cu".to_string(), 10.0)].into_iter().collect(),
    };
    let layers = |front: f64, back: f64| -> BTreeMap<String, f64> {
        [("F.Cu".to_string(), front), ("B.Cu".to_string(), back)]
            .into_iter()
            .collect()
    };
    let current = (3, 100.0, layers(60.0, 40.0));
    assert!(judge(
        &accept,
        Some(0),
        0,
        &current,
        &(2, 104.0, layers(64.0, 40.0))
    )
    .is_empty());

    let reasons = |unrouted, arcs, trial| judge(&accept, unrouted, arcs, &current, &trial);
    assert!(reasons(Some(2), 0, (2, 90.0, layers(50.0, 40.0)))[0].contains("2 connection(s)"));
    assert!(reasons(None, 0, (2, 90.0, layers(50.0, 40.0)))[0].contains("did not report"));
    assert!(reasons(Some(0), 1, (2, 90.0, layers(50.0, 40.0)))[0].contains("arc"));
    assert!(reasons(Some(0), 0, (4, 90.0, layers(50.0, 40.0)))[0].contains("via count"));
    assert!(reasons(Some(0), 0, (2, 121.0, layers(60.0, 61.0)))[0].contains("length 121"));
    assert!(reasons(Some(0), 0, (2, 100.0, layers(71.0, 29.0)))[0].contains("F.Cu length grows"));

    let lenient = Accept {
        require_complete: false,
        ..accept.clone()
    };
    assert!(judge(
        &lenient,
        Some(2),
        0,
        &current,
        &(2, 90.0, layers(50.0, 40.0))
    )
    .is_empty());
}

/// The keyboard_matrix preset is for two copper layers, and the caller's
/// router_settings merge onto it key by key.
#[test]
fn the_keyboard_matrix_preset_applies_to_two_layers_and_merges_with_settings() {
    let preset = router_preset_settings("keyboard_matrix", 2).unwrap();
    assert_eq!(preset["scoring"]["via_costs"], 300);
    assert_eq!(preset["layers"][0]["preferred_direction_horizontal"], false);
    assert_eq!(preset["layers"][1]["preferred_direction_horizontal"], true);
    assert_eq!(preset["autorouter"]["via_in_pad"], false);
    assert!(router_preset_settings("keyboard_matrix", 4)
        .unwrap_err()
        .contains("two copper layers; the DSN has 4"));
    assert!(router_preset_settings("fast", 2)
        .unwrap_err()
        .contains("unknown router preset 'fast'"));

    let mut merged = preset.clone();
    let caller = json!({"scoring": {"via_costs": 5000}, "autorouter": {"max_passes": 20}});
    merge_router_settings(&mut merged, caller.as_object().unwrap());
    assert_eq!(merged["scoring"]["via_costs"], 5000);
    assert_eq!(
        merged["scoring"]["default_undesired_direction_trace_cost"],
        3.0
    );
    assert_eq!(merged["autorouter"]["max_passes"], 20);
    assert_eq!(merged["autorouter"]["via_touching_pad"], false);
}

/// route_specctra_dsn refuses a preset that does not fit the DSN before it
/// looks for Freerouting.
#[tokio::test]
async fn route_refuses_a_preset_for_the_wrong_layer_count_before_routing() {
    let temp = tempfile::tempdir().unwrap();
    for (fixture, expected) in [
        (
            include_str!("../../tests/fixtures/specctra_four_layers.native-kicad-10.dsn"),
            "two copper layers; the DSN has 4",
        ),
        (
            include_str!("../../tests/fixtures/specctra_two_resistors.native-kicad-10.dsn"),
            "jar_path is not a file",
        ),
    ] {
        let dsn = temp.path().join("board.dsn");
        std::fs::write(&dsn, fixture).unwrap();
        let result = crate::autorouting::freerouting::route_specctra_dsn(
            &json!({
                "dsn_path": dsn,
                "ses_output_path": temp.path().join("board.ses"),
                "router_preset": "keyboard_matrix",
                "jar_path": temp.path().join("missing.jar"),
            }),
            &ToolContext::new(
                crate::tools::ServerConfig {
                    kicad_cli: String::new(),
                    kicad_binary: String::new(),
                    ipc_address: String::new(),
                    project_dir: None,
                    jlcpcb_db_path: None,
                    auto_load_toolsets: false,
                    eager_toolsets: false,
                },
                std::sync::Arc::new(crate::router::ToolRouter::new()),
            ),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        let text = body(&result).to_string();
        assert!(text.contains(expected), "{text}");
        assert!(!temp.path().join("board.ses").exists());
    }
}
