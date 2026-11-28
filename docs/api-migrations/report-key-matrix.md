### Add `report_key_matrix` (minor release)

Load `design_review` and call `report_key_matrix` with `board` to measure a
keyboard switch matrix as routed in the saved `.kicad_pcb`. The response reports
`sources` and `source_evidence`; unsaved editor changes are excluded. The tool
does not write, contact KiCad or follow copper zones.

Switches are footprints whose reference is one of `switch_prefixes` followed by a
digit (default `["MX", "SW", "K"]`), and diodes likewise with `diode_prefixes`
(default `["D"]`). `switch_footprints` and `diode_footprints` take library id
patterns (`*`, `?`) and replace the prefixes for their class. Nets are classified
by the footprints they touch, never by name: four or more switches and more
switches than diodes is a switch-side backbone, four or more diodes a diode-side
backbone, and one diode with one switch a per-key link. Two or three switches on
a per-key link are alternate footprints of one key; `key_positions_served` counts
them once. A diode package on several per-key links, such as a BAV70, is counted
in `diodes_serving_several_keys`.

Each entry of `backbones` gives `copper_by_layer_mm`, `switches_served`,
`key_positions_served`, `copper_per_switch_mm`, `copper_per_key_position_mm`,
`bbox_diagonal_mm`, `detour_ratio` (copper length over the diagonal of the net's
own track bounding box) and `via_count`; `backbone_totals` sums them per class.

`local_links` takes pairs of switches served by one backbone whose stems are 0.75
to 1.5 `key_pitch_mm` apart (default 19.05), and follows the shortest copper path
between their terminals on that net through tracks, vias and plated pads. A path
through another switch's or diode's terminal, or longer than three times the
stems' distance, is not recovered. Per class it reports `attempted`, `recovered`,
the reasons for the rest, `skipped_shared_terminal` (two keys on one diode
pad), `copper_by_layer_mm`, `layer_share`, `vias_traversed` and `axis`.

`vias` lists matrix vias (up to `limit`, default 50) with counts per matrix switch
and per key link, and buckets each via by its square distance from the nearest
switch stem in that switch's frame: within 7 mm, within half a pitch, or outside
the key cell. The stem is the switch footprint's largest unplated hole, else its
origin. `switch_hole_clearance` gives the smallest edge-to-edge gap from matrix
copper to a plated hole of another net and to an unplated hole of a matrix switch.
`convention` names each class's dominant local-link layer and axis, and whether
the switch field keeps one direction per layer (different dominant layers, each
at 80% or more). `status` is `no_switches_matched` or `no_backbones_found` when
there is no matrix to measure; `convention` then carries a `reason`. A missing
file is `file_not_found` and an unreadable board `malformed_file`.
