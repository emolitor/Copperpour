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
    let none: &[String] = &[];
    let col1 = ["COL1".to_string()];
    assert!(judge(&accept, none, 0, &current, &(2, 104.0, layers(64.0, 40.0))).is_empty());

    let reasons = |open: &[String], arcs, trial| judge(&accept, open, arcs, &current, &trial);
    assert!(reasons(&col1, 0, (2, 90.0, layers(50.0, 40.0)))[0].contains("unjoined on COL1"));
    assert!(reasons(none, 1, (2, 90.0, layers(50.0, 40.0)))[0].contains("arc"));
    assert!(reasons(none, 0, (4, 90.0, layers(50.0, 40.0)))[0].contains("via count"));
    assert!(reasons(none, 0, (2, 121.0, layers(60.0, 61.0)))[0].contains("length 121"));
    assert!(reasons(none, 0, (2, 100.0, layers(71.0, 29.0)))[0].contains("F.Cu length grows"));

    let lenient = Accept {
        require_complete: false,
        ..accept.clone()
    };
    assert!(judge(&lenient, &col1, 0, &current, &(2, 90.0, layers(50.0, 40.0))).is_empty());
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

fn plan_with(
    tracks: Vec<crate::specctra_ses::SesTrack>,
    vias: Vec<crate::specctra_ses::SesVia>,
) -> crate::specctra_ses::SesImportPlan {
    crate::specctra_ses::SesImportPlan {
        board_path: String::new(),
        source_sha256: String::new(),
        session_id: String::new(),
        locked_track_count: 0,
        locked_via_count: 0,
        zones: Vec::new(),
        tracks,
        arcs: Vec::new(),
        vias,
    }
}

fn track(layer: &str, from: (f64, f64), to: (f64, f64)) -> crate::specctra_ses::SesTrack {
    crate::specctra_ses::SesTrack {
        net_name: "GND".to_string(),
        layer: layer.to_string(),
        width_mm: 0.25,
        x1_mm: from.0,
        y1_mm: from.1,
        x2_mm: to.0,
        y2_mm: to.1,
    }
}

/// A net is complete only when the trial's copper joins all its pads: the
/// two-resistor board's GND pads (R1-2 at (100.5, 50), R2-1 at (109.5, 50),
/// both F.Cu SMD) are joined by a front track and by a back track between
/// two vias, but not by a track that stops short, nor by a back track alone.
#[test]
fn completeness_counts_the_pad_groups_the_trial_copper_joins() {
    let tree = parse_sexp(include_str!(
        "../../tests/fixtures/specctra_two_resistors.kicad_pcb"
    ))
    .unwrap();
    let groups = |plan| pad_groups(&tree, "GND", &plan);
    assert_eq!(groups(plan_with(vec![], vec![])), (2, 2));
    let front = track("F.Cu", (100.6, 50.0), (109.4, 50.0));
    assert_eq!(groups(plan_with(vec![front], vec![])), (2, 1));
    let short = track("F.Cu", (100.6, 50.0), (105.0, 50.0));
    assert_eq!(groups(plan_with(vec![short], vec![])), (2, 2));
    let back = track("B.Cu", (100.6, 50.0), (109.4, 50.0));
    assert_eq!(groups(plan_with(vec![back], vec![])), (2, 2));
    let via = |x| crate::specctra_ses::SesVia {
        net_name: "GND".to_string(),
        padstack_name: String::new(),
        x_mm: x,
        y_mm: 51.0,
        drill_mm: 0.3,
        size_mm: 0.6,
    };
    let through_back = vec![
        track("F.Cu", (100.5, 50.0), (101.0, 51.0)),
        track("B.Cu", (101.0, 51.0), (109.0, 51.0)),
        track("F.Cu", (109.0, 51.0), (109.5, 50.0)),
    ];
    assert_eq!(
        groups(plan_with(
            through_back.clone(),
            vec![via(101.0), via(109.0)]
        )),
        (2, 1)
    );
    assert_eq!(groups(plan_with(through_back, vec![via(101.0)])), (2, 2));
}

#[test]
fn segment_distance_handles_crossing_touching_and_points() {
    assert_eq!(
        segment_distance((0.0, 0.0), (2.0, 2.0), (0.0, 2.0), (2.0, 0.0)),
        0.0
    );
    assert!((segment_distance((0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (3.0, 0.0)) - 1.0).abs() < 1e-9);
    assert!((segment_distance((0.0, 1.0), (0.0, 1.0), (-1.0, 0.0), (1.0, 0.0)) - 1.0).abs() < 1e-9);
}
