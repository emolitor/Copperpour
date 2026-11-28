### `edit_zone` changes a zone's outline, priority or name in place (minor release)

Load `pcb_copper` for the new live-only `edit_zone` tool. Before it, changing a
zone's outline or priority meant `delete_zone` then `add_zone`, which takes a
single polygon without holes and drops every setting `add_zone` does not expose.

Call `list_zones` with `board_source: "live"` (its result then reads
`source: "ipc"`) and pass `board`, the zone's `uuid` and that `revision`, with
at least one of:

- `outline`: `{outer: [{x, y}, ...], holes: [[{x, y}, ...], ...]}` in mm. It
  replaces the whole outline, so list existing holes again to keep them.
- `priority`: a whole number, copper zones only. A rule area has no fill
  priority and is refused.
- `name`: a string; `""` clears it.

Copper zones and rule areas are both supported. Every other setting is kept:
net, layers, clearance, minimum width, thermal relief, island removal, fill
mode, hatch and keep-out flags.

Refused before anything is written, with `outcome.status: "failed"`:

- `stale_target`: the board changed since `list_zones`, or the revision is not
  the live one. This is checked again once the KiCad commit opens.
- `invalid_argument`:
  - `uuid` names no zone on the board or a teardrop or graphical zone.
  - A polygon has fewer than 3 vertices, zero area or self-intersections.
  - A hole is not strictly inside the outer polygon or overlaps another hole.
  - `priority` is given for a rule area.
- `plan_blocked`: the zone is locked, since KiCad's zone message carries no
  lock state, or it uses hatch smoothing KiCad's API would drop.
- `editor_unavailable`: KiCad does not hold the board. The file is never edited.

One KiCad commit and undo step. The zone is then read back by UUID: the
requested fields must hold the requested values and every other field of the
zone message must be unchanged. The board text is also compared, because the
API resets what its message does not carry. Any difference is
`mutation_outcome_uncertain` (`outcome.status: "uncertain"`), with the observed
`zone`. Zones are then refilled. A refill that fails or does not settle leaves
`outcome.status: "partial"` with the edit applied.

The response has `changed` (the fields that differed and were sent), the
read-back `zone` (`uuid`, `name`, `kind`, `layers`, `net`, `priority`,
`outline`), `previous`, and the post-refill `revision` to pass to a further
`edit_zone`. A request that changes nothing returns `unchanged: true` without
a commit. The board is not saved.
