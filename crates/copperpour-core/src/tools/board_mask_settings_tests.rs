use super::*;
use crate::mcp::error::extract_error_kind;
use crate::tools::cli::test_support::{noop_cli, write_script};
use crate::tools::pcb_board::board_mock::{ctx_talking_to, spawn_kicad_holding_board};
use std::path::PathBuf;

/// pcbnew-saved: expansion 0.05, minimum web 0.1, bridges allowed.
const SET: &str = include_str!("../../tests/fixtures/solder_mask_settings_kicad10.kicad_pcb");
/// pcbnew-saved: expansion 0, minimum web 0 (left out), bridges not allowed.
const ZERO: &str = include_str!("../../tests/fixtures/solder_mask_settings_zero_kicad10.kicad_pcb");

fn board_from(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, text).unwrap();
    (dir, board)
}

/// The lines of `(setup …)` before `(tenting`, which follows the three values.
fn mask_lines(text: &str) -> String {
    let start = text.find("\t(setup").unwrap();
    let end = start + text[start..].find("(tenting").unwrap();
    text[start..end].to_string()
}

fn body(result: &CallToolResult) -> Value {
    match result.content.first() {
        Some(crate::mcp::protocol::ToolContent::Text { text }) => {
            serde_json::from_str(text).unwrap_or_else(|_| json!({ "text": text }))
        }
        other => panic!("expected text content, got {other:?}"),
    }
}

fn ctx_with_cli(cli: &Path) -> ToolContext {
    let mut ctx = ctx_talking_to(String::new());
    ctx.config.kicad_cli = cli.display().to_string();
    ctx
}

async fn set(args: Value, ctx: &ToolContext) -> CallToolResult {
    handle_set(&args, ctx).await.unwrap()
}

/// Dry run, then apply with its revision.
async fn apply(mut args: Value, ctx: &ToolContext) -> (Value, CallToolResult) {
    let plan = body(&set(args.clone(), ctx).await);
    args["dry_run"] = json!(false);
    args["expected_plan_revision"] = plan["plan_revision"].clone();
    (plan, set(args, ctx).await)
}

fn to_zero(board: &Path) -> Value {
    json!({
        "board": board,
        "expansion_mm": 0,
        "min_web_width_mm": 0,
        "allow_bridges_in_footprints": false
    })
}

/// A kicad-cli that saves `replacement` over the copy it is asked to save.
fn cli_saving(dir: &Path, replacement: &Path) -> PathBuf {
    write_script(
        dir,
        "kicad-cli",
        &format!(
            "#!/bin/sh\ncp \"{}\" \"$4\" || exit 1\nexit 0\n",
            replacement.display()
        ),
        &format!(
            "@echo off\r\ncopy /y \"{}\" \"%~4\" >nul || exit /b 1\r\nexit /b 0\r\n",
            replacement.display()
        ),
    )
}

#[test]
fn the_values_are_read_as_pcbnew_set_them() {
    let set = read_settings(SET).unwrap();
    assert_eq!(set.expansion_nm, 50_000);
    assert_eq!(set.min_width_nm, 100_000);
    assert!(set.bridges);
    let zero = read_settings(ZERO).unwrap();
    assert_eq!(
        (zero.expansion_nm, zero.min_width_nm, zero.bridges),
        (0, 0, false)
    );
}

#[test]
fn the_edit_writes_the_values_as_kicad_does() {
    let zero = read_settings(ZERO).unwrap();
    let set = read_settings(SET).unwrap();
    assert_eq!(mask_lines(&edited(SET, zero).unwrap()), mask_lines(ZERO));
    assert_eq!(mask_lines(&edited(ZERO, set).unwrap()), mask_lines(SET));
    // Missing nodes go where KiCad puts them.
    let bare = ZERO
        .replace("\t\t(pad_to_mask_clearance 0)\n", "")
        .replace("\t\t(allow_soldermask_bridges_in_footprints no)\n", "");
    assert_ne!(bare, ZERO);
    assert_eq!(mask_lines(&edited(&bare, set).unwrap()), mask_lines(SET));
}

#[tokio::test]
async fn a_read_reports_the_saved_values_and_overrides() {
    let (_dir, board) = board_from(SET);
    let result = handle_get(&json!({"board": board}), &ctx_talking_to(String::new()))
        .await
        .unwrap();
    let answer = body(&result);
    assert_eq!(answer["solder_mask"]["expansion_mm"], 0.05);
    assert_eq!(answer["solder_mask"]["min_web_width_mm"], 0.1);
    assert_eq!(answer["solder_mask"]["allow_bridges_in_footprints"], true);
    assert_eq!(answer["overrides"]["pads_with_own_margin"], 0);
}

#[tokio::test]
async fn a_dry_run_plans_and_writes_nothing() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let plan = body(&set(to_zero(&board), &ctx).await);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["before"]["expansion_mm"], 0.05);
    assert_eq!(plan["after"]["expansion_mm"], 0.0);
    assert!(plan["plan_revision"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert_eq!(std::fs::read_to_string(&board).unwrap(), SET);
}

#[tokio::test]
async fn an_apply_writes_reads_back_and_keeps_the_rest() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let (_, applied) = apply(to_zero(&board), &ctx).await;
    assert!(!applied.is_error, "{}", body(&applied));
    let answer = body(&applied);
    assert_eq!(answer["readback_verified"], true);
    assert_eq!(answer["warning"], FILE_ONLY_EDIT_WARNING);
    let written = std::fs::read_to_string(&board).unwrap();
    assert_eq!(mask_lines(&written), mask_lines(ZERO));
    let rest = |text: &str| text.replace(&mask_lines(text), "");
    assert_eq!(rest(&written), rest(SET));
}

#[tokio::test]
async fn a_value_left_out_is_kept() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let (_, applied) = apply(json!({"board": board, "expansion_mm": 0}), &ctx).await;
    assert!(!applied.is_error, "{}", body(&applied));
    let read = read_settings(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert_eq!(
        (read.expansion_nm, read.min_width_nm, read.bridges),
        (0, 100_000, true)
    );
}

#[tokio::test]
async fn a_stale_revision_writes_nothing() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let plan = body(&set(to_zero(&board), &ctx).await);
    let touched = SET.replace("(at 10 5)", "(at 10 6)");
    assert_ne!(touched, SET);
    std::fs::write(&board, &touched).unwrap();
    let mut args = to_zero(&board);
    args["dry_run"] = json!(false);
    args["expected_plan_revision"] = plan["plan_revision"].clone();
    let result = set(args, &ctx).await;
    assert_eq!(extract_error_kind(&result).as_deref(), Some("stale_target"));
    assert_eq!(std::fs::read_to_string(&board).unwrap(), touched);
}

#[tokio::test]
async fn an_apply_needs_the_dry_runs_revision() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let mut args = to_zero(&board);
    args["dry_run"] = json!(false);
    let result = set(args, &ctx).await;
    assert_eq!(
        extract_error_kind(&result).as_deref(),
        Some("invalid_argument")
    );
    assert_eq!(std::fs::read_to_string(&board).unwrap(), SET);
}

#[tokio::test]
async fn a_request_with_no_value_or_a_value_out_of_range_is_refused() {
    let (dir, board) = board_from(SET);
    let ctx = ctx_with_cli(&noop_cli(dir.path()));
    let none = set(json!({"board": board}), &ctx).await;
    assert_eq!(
        extract_error_kind(&none).as_deref(),
        Some("invalid_argument")
    );
    let wide = set(json!({"board": board, "expansion_mm": 1.5}), &ctx).await;
    assert_eq!(
        extract_error_kind(&wide).as_deref(),
        Some("invalid_argument")
    );
    let negative = set(json!({"board": board, "min_web_width_mm": -0.1}), &ctx).await;
    assert_eq!(
        extract_error_kind(&negative).as_deref(),
        Some("invalid_argument")
    );
}

#[tokio::test]
async fn kicad_reading_the_values_otherwise_blocks_the_write() {
    let (dir, board) = board_from(SET);
    // KiCad "saves" the copy with the old values.
    let unchanged = dir.path().join("unchanged.kicad_pcb");
    std::fs::write(&unchanged, SET).unwrap();
    let ctx = ctx_with_cli(&cli_saving(dir.path(), &unchanged));
    let (_, result) = apply(to_zero(&board), &ctx).await;
    assert_eq!(extract_error_kind(&result).as_deref(), Some("plan_blocked"));
    assert!(body(&result).to_string().contains("KiCad reads"));
    assert_eq!(std::fs::read_to_string(&board).unwrap(), SET);
}

#[tokio::test]
async fn without_a_working_kicad_cli_nothing_is_written() {
    let (dir, board) = board_from(SET);
    let failing = write_script(
        dir.path(),
        "kicad-cli",
        "#!/bin/sh\nexit 3\n",
        "@exit /b 3\r\n",
    );
    let (_, result) = apply(to_zero(&board), &ctx_with_cli(&failing)).await;
    assert_eq!(extract_error_kind(&result).as_deref(), Some("plan_blocked"));
    assert_eq!(std::fs::read_to_string(&board).unwrap(), SET);
}

#[tokio::test]
async fn a_board_held_open_in_kicad_is_refused() {
    let (dir, board) = board_from(SET);
    let server = spawn_kicad_holding_board(&board.canonicalize().unwrap(), |_| None);
    let mut ctx = ctx_talking_to(server.address().to_string());
    ctx.config.kicad_cli = noop_cli(dir.path()).display().to_string();
    let result = set(to_zero(&board), &ctx).await;
    assert_eq!(extract_error_kind(&result).as_deref(), Some("conflict"));
    assert_eq!(std::fs::read_to_string(&board).unwrap(), SET);
}

#[test]
fn a_misspelt_argument_is_refused_by_the_served_schema() {
    let tool = set_tool();
    assert!(tool
        .input_validator
        .is_valid(&json!({"board": "b.kicad_pcb", "expansion_mm": 0})));
    assert!(!tool
        .input_validator
        .is_valid(&json!({"board": "b.kicad_pcb", "expansion": 0})));
}

/// Live, against a real kicad-cli: KiCad's own load and save of the written
/// board keeps the three values and writes them as they were written.
///
///     KICAD_CLI=… cargo test -p copperpour-core --lib board_mask_settings -- --ignored
#[tokio::test]
#[ignore = "needs a real kicad-cli"]
async fn live_kicad_keeps_the_written_values() {
    let cli = PathBuf::from(std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".into()));
    for (text, args) in [
        (
            SET,
            json!({"expansion_mm": 0, "min_web_width_mm": 0, "allow_bridges_in_footprints": false}),
        ),
        (
            ZERO,
            json!({"expansion_mm": -0.025, "min_web_width_mm": 0.127, "allow_bridges_in_footprints": true}),
        ),
    ] {
        let (_dir, board) = board_from(text);
        let mut args = args;
        args["board"] = json!(board);
        let (_, applied) = apply(args, &ctx_with_cli(&cli)).await;
        assert!(!applied.is_error, "{}", body(&applied));
        let ours = std::fs::read_to_string(&board).unwrap();
        crate::tools::cli::resave_board(&cli.display().to_string(), &board)
            .await
            .unwrap();
        let kicads = std::fs::read_to_string(&board).unwrap();
        assert_eq!(mask_lines(&kicads), mask_lines(&ours));
    }
}

#[test]
fn a_board_that_reads_back_otherwise_is_reported() {
    let zero = read_settings(ZERO).unwrap();
    assert_eq!(written_mismatch(ZERO, zero), None);
    assert!(written_mismatch(SET, zero).unwrap().contains("reads back"));
    assert!(written_mismatch("(kicad_pcb)", zero).is_some());
}
