# MAWV Herdr plugin

Thin, manifest-only Herdr integration. All state changes are delegated to the
`mawv` CLI; the plugin never edits project content. Install with:

```sh
mawv herdr install
```

Agent panes require `MAWV_AGENT_CAPABILITY`. Coordinator and Ops panes should
only receive their respective control-plane credentials.

Actions use Herdr's out-of-process environment and the following variables:
`MAWV_PROJECT`, `MAWV_MISSION`, `MAWV_AGENT`, `MAWV_SCOPE`, `MAWV_VIEW`,
optional `MAWV_PARENT_VIEW`, and `MAWV_AGENT_CAPABILITY` for agent actions.

`mawv herdr sync --mission ...` reports the `mawv_view`, `mawv_gate`, and
`mawv_mission` workspace tokens through Herdr's socket-backed CLI. Pane
entrypoints report `mawv_role`; agent panes additionally report `mawv_branch`,
`mawv_scope`, and `mawv_checkpoint`.
