### New tool `set_routing_lock` (minor release)

`set_routing_lock` locks or unlocks existing tracks, arcs and vias on the board
open in KiCad. Select them with `uuids`, with `nets` (every routing item on
those nets) or with `all: true`, and optionally narrow the selection with
`item_types` (`track`, `arc`, `via`). Like `set_via_positions`, it runs as a
dry run by default, and applying needs that dry run's `plan_revision` as
`expected_plan_revision`. The result is one KiCad commit, and every changed
item is read back.

`export_specctra_dsn` refuses unlocked tracks and vias and keeps locked ones as
fixed routing. Callers can now prepare a board for the round trip from
Copperpour: lock what must stay, and delete the copper that is to be re-routed.
Before this, locking needed KiCad's GUI.
