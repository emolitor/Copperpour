### Add `suggest_matrix_pin_assignment` (minor release)

Load `design_review` and call `suggest_matrix_pin_assignment` with `board` and
`mcu` (the controller's reference) to get a matrix pinout that keeps nets arriving
from different directions from crossing. The tool reads the saved `.kicad_pcb`
and, when `schematic` is given, the saved sheet that places the controller. It
does not write, contact KiCad or follow copper zones. The response reports
`sources` (`pins` is `saved_schematic` or `saved_board`) and `source_evidence`.

Matrix nets are `report_key_matrix`'s switch-side and diode-side backbones, found
by the footprints they touch with the same `switch_prefixes`, `diode_prefixes`,
`switch_footprints` and `diode_footprints` options. A controller pad may carry a
matrix net when its pin is `bidirectional` or `tri_state`, a `/`-separated part
of its name is a GPIO port name (`GPIO12`, `GP3`, `IO21`, `PA7`, `P0.13`), no part
or `_`-separated piece names USB, SWD/JTAG, a crystal or oscillator, QSPI, reset or
boot, and on the board it has no net, an `unconnected-…` net or a matrix net.
`exclude_pins` holds further pad numbers back. Pin names and electrical types come
from the schematic symbol placed with that saved `Reference` (a selected
alternate's type, the library pin's name), else from the pads'
`pinfunction` and `pintype`. When neither names the pins the call is refused as
`invalid_argument` on `schematic`. `allowed_pins` and `pad_order` list the
allowed pads counter-clockwise as seen from the front; `excluded_pins` gives each
other pad's `reason`.

Each net's arrival angle (`nets[].arrival_deg`) is where its copper, walked from
the controller pad, first crosses a circle of `arrival_radius_mm` around the
package (default: the farthest pad edge plus 3 mm), or, without such copper, the
direction of the centroid of its other pads. `arrival: "centroid"` or
`"nearest_pad"` ignores copper. `current` and `proposed` give `crossings` (nets
modelled as paths turning the short way from pad to arrival angle, counted where
two meet; arrivals within half a pad pitch, `arrival.tie_mm`, are one place),
`crossing_pairs` (up to `limit`, default 50) and `total_turn_deg`. The proposal
has the fewest crossings, then the least total turn plus `move_cost_deg` (one pad
step) per net moved; it keeps arrival order and pad order the same. `status` is
`suggested`, `current_matches_proposal`, `not_enough_pins`,
`no_switches_matched` or `no_backbones_found`. A missing file is
`file_not_found`, an unreadable one `malformed_file`, and an `mcu` the board or
sheet does not place `invalid_argument`.
