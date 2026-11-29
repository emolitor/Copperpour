### New tool `plan_net_reroute` and `route_specctra_dsn` `router_preset` (minor release)

`plan_net_reroute` tries re-routing named nets on the board open in KiCad
without changing the board. It reads the live board with its effective routing
rules and leaves the named nets' tracks, arcs and vias out of a Specctra export
that routes only those nets. Every other net keeps its copper as fixed routing.
Freerouting routes it, and the session is planned as `plan_specctra_ses_import`
plans it.

The response compares the nets' copper now with the trial's, per net and in
total: via count, length and length per layer. It judges the trial against
`accept`:

- `require_complete` (default true): the trial's copper joins every pad of
  each named net. This is checked from the board's pads and the planned tracks
  and vias, since Freerouting's own count covers the whole board and is not
  always reported. `routing.completeness` gives each net's pad count and the
  number of groups they fall into.
- `max_via_change` (default 0): trial vias minus current vias.
- `max_length_ratio` (default 1.15) and `length_slack_mm` (default 5): the
  trial's length is at most the current length times the ratio plus the slack.
- `max_layer_increase_mm`: per copper layer, the most the trial's length there
  may exceed the current length.

`apply` holds the `delete_routing` arguments that remove the nets' current
copper and the `apply_copper` arguments that create the trial's. Run each dry
first and apply it with its own revision. `restore_plan` holds the current
copper in `apply_copper`'s shape. The DSN, manifest and SES are written to
`work_dir`, a new folder (a fresh temporary one by default).

Refused, with the board unchanged:
- when the board changes while it is read;
- for a net with no pad;
- when the nets' copper or the session has an arc, which `apply_copper` cannot
  create;
- when `export_specctra_dsn` would refuse the board's custom rules.

`route_specctra_dsn` takes `router_preset`. `keyboard_matrix` is for a
two-layer key matrix:
- the first copper layer prefers vertical traces and the second horizontal; a
  trace against its layer's direction costs three times as much;
- `scoring.via_costs` 300;
- no via in or touching a pad.

`router_settings` is merged onto the preset: objects key by key, other values
replaced whole. A DSN without exactly two copper layers is refused before
Freerouting starts.
