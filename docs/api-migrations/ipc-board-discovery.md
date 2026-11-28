### Opt-in `ipc_board_discovery` finds the KiCad that has the requested board (minor release)

A configured `ipc_address` or `KICAD_API_SOCKET` stays the only KiCad endpoint
a call talks to by default. A board open only in a second KiCad, which serves
its own `api-<pid>.sock`, is reported as not open. Such a refusal now carries
`ipc_board_discovery_hint` when other KiCad sockets exist. They are listed from
file metadata only and are never contacted.

Set `ipc_board_discovery = true` in the server configuration to let board-bound
calls look further. The configured endpoint is asked first. Its answer stands
unless it proves the board is not open there: another board open, no PCB
editor, or nothing listening. Only then are the other candidate sockets asked:

- When exactly one reports the requested board, it is used. The result body
  gains `ipc_endpoint` with `address`, `configured_address`,
  `selected_by: "ipc_board_discovery"` and `reason`.
- When two report it, the call is refused as `ambiguous_target` with both
  endpoints in `candidates`.
- When none reports it, the configured endpoint's refusal stands.

A busy or refusing configured endpoint is never bypassed. Nothing changes when
`ipc_address` is unset, since discovery already asks every socket.
