### `get_solder_mask_settings` and `set_solder_mask_settings` read and set the board's solder mask settings (minor release)

Two new tools in `verification` cover Board Setup > Solder Mask/Paste, which KiCad
keeps in the board file's `(setup …)` rather than the project file.

`get_solder_mask_settings` takes `board` and reads the saved file. It returns
`solder_mask` with `expansion_mm` (`pad_to_mask_clearance`), `min_web_width_mm`
(`solder_mask_min_width`) and `allow_bridges_in_footprints`. It also returns
`overrides`: how many pads and footprints set their own mask margin, which the
board's expansion does not reach, and the stackup's mask colours.

`set_solder_mask_settings` takes `board` and any of `expansion_mm` (-1 to 1),
`min_web_width_mm` (0 to 10) and `allow_bridges_in_footprints`; a value left out
is kept. The default `dry_run` returns `before`, `after`, `changed` and a
`plan_revision` covering the whole board file. Apply with `dry_run: false` and that
revision as `expected_plan_revision`; a board changed since the dry run refuses as
`stale_target`. Before writing, kicad-cli loads and saves a copy, and the write
refuses as `plan_blocked` unless KiCad reads back every value. The written board is
then read back. KiCad 10's IPC API has no command for these settings, so a board
open in KiCad is refused as `conflict`; close it, or set the values in Board Setup.
