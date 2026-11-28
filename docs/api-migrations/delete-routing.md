### New tool `delete_routing` (minor release)

`delete_routing` deletes existing tracks, arcs and vias on the board open in
KiCad, selected the same way as `set_routing_lock`: by `uuids`, by `nets` or
with `all: true`, narrowed by `item_types`. A locked item refuses the request
unless `include_locked` is true. It runs as a dry run by default, applying needs
that dry run's `plan_revision`, and every UUID is read back as absent after the
one commit.

The response reports the deleted copper per net: track count, length in total
and per layer, arc count and via count. It also returns `restore_plan`, the
deleted tracks and vias in `apply_copper`'s argument shape, so a caller can put
them back. Arcs, which `apply_copper` cannot create, are listed in
`not_restorable`.

With `set_routing_lock` and the Specctra round trip, this re-routes named nets
from Copperpour:

1. Delete their copper.
2. Lock the rest.
3. Export, then route.
4. Compare the import plan with the deleted figures.
5. Apply the session, or restore the old copper with `apply_copper`.

Before this, copper could be deleted only one item at a time with
`delete_trace` and `delete_via`.
