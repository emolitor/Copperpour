### `rename_project` follows board sheetfiles, custom rules and project-named titles (minor release)

`rename_project` used to leave three things on the old name:

- The board's footprints keep `(sheetfile "OLD.kicad_sch")`. These are now
  rewritten to the renamed root schematic, as is KiCad 7's
  `(property "Sheetfile" "OLD.kicad_sch"` form. Child-sheet names and
  sheetfiles in subdirectories are left alone.
- `OLD.kicad_dru`, which KiCad loads by the project's name. It is now renamed
  to `NEW.kicad_dru` with its contents unchanged. An existing `NEW.kicad_dru`
  refuses the rename before anything moves, as the other files do.
- A title block whose title is exactly the old name, in the root sheet, a child
  sheet or the board. It now becomes the new name. A title that only contains
  the name, or uses `${PROJECTNAME}`, is left alone. Pass the new
  `rewrite_title_blocks: false` to keep every title. A malformed value is
  refused as `invalid_argument`.

Each `content_rewrites` entry, in the dry run and the result, keeps
`references_updated` as the file's total. It gains `project_references`,
`sheetfile_references` and `title_blocks` counts. The response gains
`custom_rules`: `{from, to}` for the rules file, or `null` without one. The
rules file also appears in `files`.
