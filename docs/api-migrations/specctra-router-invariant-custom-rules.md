### The Specctra round trip accepts custom rules that routing cannot break (minor release)

`export_specctra_dsn` used to refuse any board whose project had a
`.kicad_dru`. It now accepts a rules file when every rule meets all three of
these conditions:

- its constraints are only `annular_width`, `hole_size` or `silk_clearance`;
- it has no layer clause;
- its condition is made only of `A.Type == 'Pad'` and `A.Pad_Type == '<type>'`
  tests joined by `&&`.

Such a rule constrains a pad, its hole or the silkscreen near it. A route adds
tracks and vias and never creates or changes those items, so the router doesn't
need the rule. The typical case is a fab's capability floors limited to pads,
such as a minimum ring on plated pads, a minimum non-plated hole, or silkscreen
clearance from pads. The condition is matched as text, not evaluated.

Any other file is still refused, now with the reason after the message:
- a constraint a route can break;
- an unconditional rule, which also binds vias;
- a condition that names `B` or uses `||`;
- a layer clause;
- a file that does not parse.

An accepted export lists the rules in the new `custom_rules_not_carried` array
of its response. Its reverse manifest gains `router_invariant_rules`
(`{"rules_sha256", "rules"}`). `apply_specctra_ses` and
`plan_specctra_ses_import` refuse the session if the project's rules file no
longer has that hash, or is gone. The candidate DRC of `apply_specctra_ses`
still runs every rule.

This goes past the scope recorded on
[#75](https://github.com/Copperpour/Copperpour/issues/75), which accepts only
unconditional minimum constraints proven against the DSN. It is offered as a
separate, narrower increment, for rules that bind items a route never touches.
