//! Served-dispatch checks of `delete_routing`, on the fake KiCad the lock
//! tests use (two GND tracks, a ROW1 track and arc, a GND via, a locked ROW1 via).
use super::super::pcb_routing_lock::tests::{fixture, Scene};
use serde_json::json;

const GND_TRACK_1: &str = "10000000-0000-4000-8000-000000000001";
const ROW1_VIA: &str = "10000000-0000-4000-8000-000000000006";

/// Deleting a net's routing reports its copper per net and a restore plan in
/// `apply_copper`'s shape, then removes exactly those items in one commit.
#[tokio::test]
async fn deleting_a_net_reports_its_copper_and_removes_only_it() {
    let scene = Scene::new(fixture()).await;
    let (error, plan) = scene
        .call_tool("delete_routing", json!({"nets": ["GND"]}))
        .await;
    assert!(!error, "{plan}");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["changed_count"], 3, "{plan}");
    let gnd = &plan["nets"]["GND"];
    assert_eq!(gnd["track_count"], 2, "{plan}");
    assert_eq!(gnd["via_count"], 1, "{plan}");
    assert_eq!(gnd["length_mm"], 20.0, "{plan}");
    let restore = &plan["restore_plan"];
    assert_eq!(restore["tracks"].as_array().unwrap().len(), 2, "{restore}");
    assert_eq!(restore["vias"].as_array().unwrap().len(), 1, "{restore}");
    assert_eq!(restore["tracks"][0]["net"], "GND");
    assert_eq!(
        restore["vias"][0]["position"],
        json!({"x": 20.0, "y": 20.0})
    );
    assert_eq!(plan["not_restorable"], json!([]));
    assert_eq!(scene.state.lock().unwrap().deletes, 0);

    let (error, done) = scene
        .call_tool(
            "delete_routing",
            json!({"nets": ["GND"], "dry_run": false,
                "expected_plan_revision": plan["plan_revision"]}),
        )
        .await;
    assert!(!error, "{done}");
    assert_eq!(done["source"], "ipc_readback");
    let state = scene.state.lock().unwrap();
    assert_eq!(state.deletes, 1);
    assert_eq!(state.items.len(), 3);
    assert!(state.items.values().all(|item| item.net() == "ROW1"));
}

/// A locked item refuses the request unless include_locked is set; an arc
/// is deleted but listed as not restorable by apply_copper.
#[tokio::test]
async fn locked_items_need_include_locked_and_arcs_are_not_restorable() {
    let scene = Scene::new(fixture()).await;
    let (error, body) = scene
        .call_tool("delete_routing", json!({"nets": ["ROW1"]}))
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "plan_blocked", "{body}");
    assert!(body.to_string().contains(ROW1_VIA), "{body}");

    let (error, plan) = scene
        .call_tool(
            "delete_routing",
            json!({"nets": ["ROW1"], "include_locked": true}),
        )
        .await;
    assert!(!error, "{plan}");
    assert_eq!(plan["locked_deleted_count"], 1);
    assert_eq!(plan["nets"]["ROW1"]["arc_count"], 1);
    assert_eq!(plan["not_restorable"].as_array().unwrap().len(), 1);
    // A 10 mm chord with a 2 mm sagitta: the arc is longer than its chord.
    let length = plan["nets"]["ROW1"]["length_mm"].as_f64().unwrap();
    assert!(length > 20.0 && length < 21.5, "{length}");
}

/// Apply needs the dry run's revision and refuses once the board changed,
/// deleting nothing.
#[tokio::test]
async fn a_stale_revision_deletes_nothing() {
    let scene = Scene::new(fixture()).await;
    let (_, plan) = scene
        .call_tool("delete_routing", json!({"uuids": [GND_TRACK_1]}))
        .await;
    scene.state.lock().unwrap().generation += 1;
    let (error, body) = scene
        .call_tool(
            "delete_routing",
            json!({"uuids": [GND_TRACK_1], "dry_run": false,
                "expected_plan_revision": plan["plan_revision"]}),
        )
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "stale_target", "{body}");
    let state = scene.state.lock().unwrap();
    assert_eq!(state.deletes, 0);
    assert_eq!(state.items.len(), 6);
}

/// A change between the plan and the commit is caught inside the commit.
#[tokio::test]
async fn a_change_inside_the_commit_deletes_nothing() {
    let scene = Scene::new(fixture()).await;
    let (_, plan) = scene
        .call_tool("delete_routing", json!({"uuids": [GND_TRACK_1]}))
        .await;
    scene.state.lock().unwrap().race = true;
    let (error, body) = scene
        .call_tool(
            "delete_routing",
            json!({"uuids": [GND_TRACK_1], "dry_run": false,
                "expected_plan_revision": plan["plan_revision"]}),
        )
        .await;
    assert!(error, "{body}");
    assert_eq!(body["error"]["kind"], "stale_target", "{body}");
    assert_eq!(scene.state.lock().unwrap().deletes, 0);
}
