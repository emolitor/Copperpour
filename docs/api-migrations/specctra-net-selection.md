### The Specctra round trip can route a subset of nets (minor release)

`export_specctra_dsn` takes two new optional arguments, which can't be combined:

- `nets_to_route` routes only the named nets;
- `nets_not_to_route` routes every net except the named ones.

A net left out stays in the DSN with its pins, planes and locked copper, but in
a class of its own: `copperpour_unrouted_NNNN`, with the same rules as its rule
group's `copperpour_class_NNNN`. `route_specctra_dsn` finds those classes in the
DSN and adds them to Freerouting's `autorouter.ignore_net_classes`, alongside any
classes the caller lists there, and reports them in `ignored_net_classes`. The
pins stay because dropping them would leave a net's locked tracks as separate
fragments, joined only through its pads, and the router would reconnect them.
Manifest `class_name` values name the unrouted class for those nets. A selection that names a net no
pad is on, or that leaves no net to route, is refused. Net selection works with
the Rust writer only; with `native_bridge_mode` `prefer` or `require` it is
refused. The response lists the nets left out in `unrouted_nets`.

Typical uses:
- **Copper pours already connect GND.** Freerouting sees each pour as a plane
  outline rather than its fill, so it can add GND tracks and vias that KiCad's
  connectivity doesn't need. Leave GND out with `nets_not_to_route: ["GND"]`.
- **Re-routing named nets.** Combine `nets_to_route` with `delete_routing` and
  `set_routing_lock`.

The reverse manifest moves to schema 6 and gains `unrouted_nets`.
`plan_specctra_ses_import` and `apply_specctra_ses` refuse a session that routes
one of those nets. They still read schema 1 to 5 manifests, which route every
net.

`plan_specctra_ses_import` also reports the session's new copper per net in
`nets`: track, arc and via counts, and length in total and per layer. It uses
the same shape as `delete_routing`'s `nets`, so a re-route can be compared with
the copper it replaces before it is applied.
