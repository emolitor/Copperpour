# Routed key matrices for `report_key_matrix`

`key_matrix_single_diodes_kicad10.kicad_pcb` and
`key_matrix_dual_diodes_kicad10.kicad_pcb` are KiCad's own saves of two small
keyboard matrices: a 4 × 4 matrix with one SOD-123 diode per key, and a 4 × 8
matrix with one BAV70-style SOT-23 package for every two keys of a row.

## Provenance

A Python script wrote each board from KiCad 10.0.8's stock footprints
`Button_Switch_Keyboard:SW_Cherry_MX_1.00u_PCB`, `Diode_SMD:D_SOD-123` and
`Package_TO_SOT_SMD:SOT-23`, with their graphics and 3D models left out, then
added the tracks and vias below with 0.25 mm tracks and 0.6/0.3 mm vias. The
header (layers, setup) is that of `board_outline_kicad10.kicad_pcb`. Each file was
then re-serialized by the installed KiCad with

```text
kicad-cli pcb upgrade --force <board>.kicad_pcb
```

so the committed bytes are pcbnew's output (`(generator "pcbnew")`,
`(generator_version "10.0")`, `(version 20260206)`). Nothing was edited after the
resave. Measured with **KiCad 10.0.8** on macOS.

## Geometry

Key stems (the 4 mm centre hole) are on a 19.05 mm grid from (100, 100), row r
at y = 100 + 19.05 r and column c at x = 100 + 19.05 c. Relative to a stem S,
the stock switch has pin 1 at S + (2.54, −5.08), pin 2 at S + (−3.81, −2.54) and
1.7 mm unplated holes at S ± (5.08, 0).

### Single diodes

- Columns `PB4`–`PB7` join pin 1 of each column on F.Cu, straight down one
  pitch per key. Between rows 1 and 2 of `PB7` the link detours: F.Cu from pin 1
  to a via at S + (2.54, 1.97), B.Cu to a via at S + (10.54, 7.97), F.Cu to the
  next pin 1.
- `D1`–`D16` sit at S + (−2.16, 7) turned 180°: anode at S + (−3.81, 7),
  cathode at S + (−0.51, 7). Key nets `Net-(Dk-A)` run on F.Cu straight down
  from pin 2 to the anode.
- Rows `GP17`–`GP20` drop 1.5 mm on F.Cu from each cathode to a via at
  S + (−0.51, 8.5) and run one pitch on B.Cu between those vias.

### Dual diodes

- Columns `C0`–`C7` join pin 1 of each column on B.Cu, straight.
- Package `Dn` serves columns 2p and 2p + 1 of its row, at L + (9.525, 7) for
  the left key's stem L: pin 3 (common cathode) on the row `R0`–`R3`, pin 2 on the
  left key's net, pin 1 on the right key's (`K1`–`K32`). Key nets run on F.Cu
  from pin 2 straight down, then across to the anode.
- Rows drop 2 mm on F.Cu from each cathode and run 2 × 19.05 mm on F.Cu between
  packages.

## Oracle

`kicad-cli pcb drc --severity-all --format json` on each file reports **0
unconnected items** and no clearance, short or hole-clearance violation, so
KiCad's own connectivity joins every pad of each matrix net through the copper
above. The only findings are `lib_footprint_mismatch` (the graphics left out)
and `invalid_outline` (no Edge.Cuts outline).

## Tests using these fixtures

`crates/copperpour-tools-design/src/tools/key_matrix_tests.rs`.
