# A key matrix wired to an ESP32-S3 for `suggest_matrix_pin_assignment`

`matrix_pins_esp32s3_kicad10.kicad_pcb` and
`matrix_pins_esp32s3_no_pin_names_kicad10.kicad_pcb` are KiCad's own saves of the
4 × 4 matrix in `key_matrix_single_diodes_kicad10.kicad_pcb` with an ESP32-S3
controller added beside it. The two boards are identical except that the first
carries each controller pad's schematic pin name and electrical type
(`pinfunction`, `pintype`) and the second carries none, as a board updated by a
tool that does not copy them. `matrix_pins_esp32s3_kicad10.kicad_sch` is KiCad's
save of a sheet that places the same controller.

## Provenance

The schematic was created with Copperpour's `create_schematic` and
`add_schematic_component` (`MCU_Espressif:ESP32-S3` from KiCad 10.0.8's stock
library as `U1`, nothing else on the sheet), then re-serialized with

```text
kicad-cli sch upgrade --force matrix_pins_esp32s3_kicad10.kicad_sch
```

so its bytes are eeschema's output (`(generator "eeschema")`,
`(version 20260306)`).

A Python script using KiCad 10.0.8's `pcbnew` module loaded
`key_matrix_single_diodes_kicad10.kicad_pcb` and added:

- `U1`, the stock footprint `Package_DFN_QFN:QFN-56-1EP_7x7mm_P0.4mm_EP4x4mm`
  (the symbol's default), at (200, 130), unrotated, on F.Cu;
- `R1`, `Resistor_SMD:R_0603_1608Metric`, at (200, 120), pad 1 on net `LED`;
- the pad nets and escape tracks below;
- on the first board only, each `U1` pad's `pinfunction` and `pintype` set
  with `SetPinFunction` / `SetPinType` from the `libpart` pins of
  `kicad-cli sch export netlist --format kicadxml` run on the schematic.

Each board was saved with `pcbnew.SaveBoard` and then re-serialized with
`kicad-cli pcb upgrade --force <board>.kicad_pcb`, so the committed bytes are
pcbnew's output (`(generator "pcbnew")`, `(version 20260206)`). Nothing was edited
after the resave. Measured with **KiCad 10.0.8** on macOS.

## Geometry

The matrix is as `key_matrix_kicad10.README.md` describes: stems at
(100 + 19.05 c, 100 + 19.05 r), columns `PB4`–`PB7` on each switch's pin 1 at
S + (2.54, −5.08), rows `GP17`–`GP20` on each diode's cathode at S + (−0.51, 7).

`U1`'s centre and the centre of its numbered pads' bounding box is (200, 130).
Its left pads are at x = 196.55, pins 1–14 at y = 127.4 + 0.4 (n − 1); its bottom
pads at y = 133.45, pins 15–28 at x = 197.4 + 0.4 (n − 15). Side pads are
0.8 × 0.2 mm and the exposed pad 57 is 4 × 4 mm at the centre. The farthest pin
centre (a corner pin) is √(3.45² + 2.6²) = 4.320 mm from the centre, so the
farthest pad edge is 4.720 mm out, and neighbouring pins are 0.4 mm apart.

Angles below are counter-clockwise from east as seen from the front,
atan2(−(y − 130), x − 200):

| Pin | Name | Net | Pad angle |
|---|---|---|---|
| 5 | GPIO0 | GP17 | 163.836° |
| 7 | GPIO2 | GP18 | 176.682° |
| 9 | GPIO4 | PB4 | 189.866° |
| 10 | GPIO5 | — | 196.164° |
| 11 | GPIO6 | PB5 | 202.087° |
| 13 | GPIO8 | PB6 | 212.525° |
| 15 | GPIO10 | PB7 | 232.998° |
| 17 | GPIO12 | GP19 | 242.447° |
| 19 | GPIO14 | GP20 | 253.836° |
| 27 | GPIO21 | LED | — |

### Escapes

Each matrix net leaves its pad with a 1 mm F.Cu stub (left pads west, bottom
pads south). From the stub end a straight track runs through the point 10 mm from
the centre at an arrival pin's pad angle and stops 2.2 times as far from the stub
end. Every net passes 10 mm at its own pad's angle except `PB5`, which passes at
pin 13's angle (212.525°), and `PB6`, which passes at pin 11's (202.087°): the two
are swapped. `PB5` changes to B.Cu through a 0.6/0.3 mm via at its stub end
(195.55, 131.4) and runs under `PB6`. Tracks are 0.2 mm. Every stub end is
4.45–5.16 mm from the centre, every track end more than 14 mm, so each net's
copper from the pad crosses the 10 mm circle exactly once, at the angle above.

## Oracle

- **Pin names and types.** `kicad-cli sch export netlist --format kicadxml` on
  the schematic lists 57 pins for `ESP32-S3`. The `bidirectional` pins whose
  names are GPIO port names are 5–19 (GPIO0–GPIO14), 23–27 (GPIO17,
  GPIO18, GPIO19/USB_D-, GPIO20/USB_D+, GPIO21), 38–43 (GPIO33–GPIO38) and
  51–52 (GPIO45, GPIO46). Pins 25 and 26 also name USB, and pin 27 is on net
  `LED`, so 25 pins remain. Pins 1, 28, 30–37, 44, 45 and 47–50 are
  `bidirectional` without a GPIO name (LNA_IN, SPI*, MTCK, MTDO, MTDI, MTMS,
  U0TXD, U0RXD); the rest are power, `passive`, `input` or `output`.
- **Connectivity.** `kicad-cli pcb drc --severity-all --format json` on each
  board reports no clearance, short or hole violation. It reports 9 unconnected
  items, one for each matrix net (the controller pad and escape to the matrix)
  and one for `LED` (`U1` pin 27 to `R1`), 8 `track_dangling` (the escape ends),
  32 `lib_footprint_mismatch` (the matrix footprints without graphics) and
  `invalid_outline` (no Edge.Cuts outline).

## Tests using these fixtures

`crates/copperpour-core/src/tools/matrix_pin_assignment_tests.rs`.
