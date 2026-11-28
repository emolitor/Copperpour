### New `plan_zone_stitching` proposes stitching for cut-off pour islands (minor release)

Load `pcb_copper` for the new read-only `plan_zone_stitching` tool. Give
`board` and optionally `net` (default `GND`), `via_diameter_mm` and
`via_drill_mm` (default: the net's net class, or KiCad's Default class when the
board has no `.kicad_pro`) and `board_source` (`auto`, `live` or `saved`).

It reads the net's zone fills on every copper layer and joins the pieces
through the net's pads, vias and tracks, so `group_count` counts conductors,
not polygons. The main group has the largest total fill area; every other
group holding fill is reported in `islands`, each with its layers, area,
bounding box, pieces, pads, vias, `isolation` and a `proposal` of kind `via`,
`track_and_via` or `unresolved` (with `reason`). `status` is `connected`,
`islands_found`, `no_zones`, `zones_unfilled` or `no_fill`. A net the board
does not have is refused as `invalid_argument` on `net`.

`plan` holds `tracks` and `vias` in `apply_copper`'s argument shape. Nothing
is written: dry-run and apply the plan with `apply_copper`, then run
`refill_zones` and `run_drc` to verify that the islands joined. Other nets'
zone fills and `.kicad_dru` custom rules are not evaluated, and `not_checked`
lists what else the proposal did not check.
