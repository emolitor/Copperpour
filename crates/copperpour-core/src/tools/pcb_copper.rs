//! The `pcb_copper` toolset: copper edits on the board open in KiCad (#95).
//! `apply_copper` creates a planned batch of tracks and through vias in one
//! KiCad commit; deleting and re-netting by UUID list are to follow here.
//! `get_teardrop_settings` and `set_teardrop_settings` read and change native
//! pad and via teardrops (#555). `set_via_positions` batch-moves existing vias (#651).
//! `transform_pcb_items` moves or turns board items as one rigid block (#652).
//! `set_routing_lock` locks or unlocks tracks, arcs and vias by UUID, net or all;
//! `delete_routing` deletes them and returns a restore plan for `apply_copper`.
//! `plan_zone_stitching` finds cut-off pieces of a net's pours and proposes
//! stitching in `apply_copper`'s shape, without writing.
//! `plan_net_reroute` tries re-routing named nets with Freerouting without
//! changing the board, and judges the trial against the nets' copper now.

use crate::tools::ToolDef;

pub fn tools() -> Vec<ToolDef> {
    let mut tools = vec![
        super::pcb_copper_apply::tool(),
        super::pcb_via_positions::tool(),
        super::pcb_routing_lock::tool(),
        super::pcb_routing_delete::tool(),
        super::pcb_item_transform::tool(),
        super::pcb_zone_stitching::tool(),
        super::pcb_board_zone_edit::tool(),
    ];
    tools.extend(super::pcb_teardrops::tools());
    #[cfg(feature = "freerouting")]
    tools.push(super::pcb_net_reroute::tool());
    tools
}
