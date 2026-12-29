# Dev Assistant (reference module)

**License:** MIT (community tree)  
**Version:** 0.5.1 - host API 5, DeclUI contract 2, ext-rt 1.1.0.

## Akasha Brain pilot

Configure the trusted Brain installation as `akasha_brain` in
`var/mcp/brain-pilot.yaml`, using absolute paths for your installation.
The configured project must exactly match the bound workspace. Use this file
for the scoped profile so its tools are available through Dev Assistant only.

```yaml
servers:
  akasha_brain:
    command: C:/apps/akasha-brain/.venv/Scripts/python.exe
    args:
      - C:/apps/akasha-brain/scripts/akasha-mcp.py
      - --host-pilot
      - --project
      - C:/pilot/project
      - --runs
      - C:/pilot/proposals
      - --python-runtime
      - C:/apps/akasha-brain/python-portable
```

See the [shared Windows pilot](https://github.com/azerothl/akasha-brain/blob/main/docs/mcp-host-pilot.md)
for Windows Sandbox prerequisites and the disposable project.

Add `mcp.use:akasha_brain` and the workspace's exact `fs.read:/host/<id>/**`
capability to the locally packaged module and approve them through the ordinary
capability review. Follow the existing host MCP network mode policy. Remove
the profile or revoke the capability to disable the connector.

In Dev Assistant, enter relative target and test paths. Put each extra test
input on its own line. Keep the proposal ID from **Test in Brain**, then use
**Refresh the Brain proposal** with the same workspace to review the verdict
and diff. Refresh after reconnecting, never resubmit to check the outcome.
`current_status` shows the latest application state when available; the raw
preparation `status` can stay `awaiting_approval` even after application.

On Windows, **Review in Brain desktop** opens the selected proposal for human
review. Keep the trusted Brain checkout separate from both the target
project and the proposal store. The button derives the working directory
from the configured `scripts/akasha-mcp.py`. From that checkout, check the
configured interpreter with `python.exe -E -s -B -m akasha_brain.desktop --help`.
The host passes only the
configured project, portable runtime and the matching
`<runs>/projects/<proposal_id>/proposal` directory. No shell, decision or
approval credential is passed. If the desktop does not open, start it
manually and select the displayed folder. Refresh after any disconnect.

Only for `current_status: awaiting_approval`, compare the workspace, target,
test, expiry and diff with **Project Proposal** in the standalone Brain
desktop using the reported proposal path. Only a human there can approve.
The SHA-256 covers the exact UTF-8 diff, not an approval token. Stop on
any error, `expired`, `stale_target` or `application_in_doubt`. After a
manual application, refresh the same ID and verify `applied` and the file
contents on the disposable project. Never reapply on reconnect.

Optional script module for bound host projects. It is not installed by default.
Copy to `var/modules/src/dev-assistant/`, package with the rebuilt host/runtime,
and install with capability review. Existing installed copies require a package update.

1. Bind an absolute host folder. Add only that workspace's required capabilities
   to the local source manifest, repackage/update and approve the declared grants.
   The generic reference requests no host access; actor grants alone do not grant
   permissions to the installed module.
2. Inspect and continue the policy-filtered source map, read eligible source files, search,
   propose replacements with undo, and inspect Git status/diff.
3. Configure named host tasks, staged-only commits or DAP launches in the host
   session policies. Review scoped grants and confirm each launch/mutation.
4. Map the same directory to an existing Code Studio project for persistent
   project memory, indexing and read-only LSP navigation.
5. Existing agents can submit separate subtree proposals; review their exact
   fingerprint before confirmed application or recovery/undo.

Native forms expose commands, memory, debugging and refactor review. Code Studio
retains the full editor UX. MCP host clients require online mode; host tools
have account rights and are not network-sandboxed.

[Configuration, capabilities and limits](../../../docs/dev-assistant-studio.md) ·
[Project context policy and new evidence](../../../docs/dev-assistant-project-policy.md) ·
[Previous DAP/Studio evidence](../../../docs/tickets/dev-assistant-follow-up-2026-10-18.md).

[Resumable inspection and new evidence](../../../docs/dev-assistant-inspection-pages.md).
