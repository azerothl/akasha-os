# Share one brief with a coding client

[Instructions en français](fr/coding-mcp.md)

Use the **host** binary `aos-mcpd coding` for one explicitly selected brief and one untrusted plain-text proposal. This mode does not contact the Preview bus, expose memory, run code or route a provider login. It is not part of the seL4 guest. The full [bus façade](mcp-server.md) and [external CLI runtime](harness.md) are separate options.

Build this revision with `cargo build --locked -p aos-mcp`. Check that `aos-mcpd coding --help` lists the five coding commands; older versions might ignore arguments and start the full façade.

```sh
cli="$PWD/target/debug/aos-mcpd"
session=$(printf '%s' 'Suggest a concise label for the search button. No edits.' | "$cli" coding share "$HOME")
"$cli" coding config "$session" codex
```

Replace `codex` with `zcode`, `claude` or `mcp` for the JSON form. Use **one** client in an empty, trusted workspace with no sensitive files. Review the printed configuration and merge only the new entry. No settings are edited automatically.

- [Codex](https://learn.chatgpt.com/docs/extend/mcp?surface=cli): project `.codex/config.toml`, verify with `codex mcp get akasha_coding`.
- [ZCode](https://zcode.z.ai/en/docs/mcp-services): Settings → MCP Servers → Workspace → JSON; paste the `mcpServers` object.
- [Claude Code](https://code.claude.com/docs/en/mcp): local, uncommitted project `.mcp.json`, under `mcpServers`. Other compatible stdio clients may use the same JSON.

Verify the server exposes **only** `akasha_coding_read` and `akasha_coding_propose`. Ask the client to read the brief and submit a plain text `proposal` using only these tools. Review the result with `"$cli" coding review "$session"`, or cancel a pending request with `"$cli" coding revoke "$session"`. Nothing is applied automatically. Akasha desktop and OS Preview can review one another’s v1 handoffs.

One hour from creation, 24,000 UTF-8 bytes per text. A response requires reading the same pinned brief on that connection. A proposal or revocation closes the exchange across clients. This does **not** sandbox the client's other tools or revoke information already sent to a provider. Use only a trusted local private parent directory outside the project. Files are plaintext and remain after expiry. Remove the client entry after use and before replacing the binary. Never commit the configuration. Delete the exchange directory separately if no longer needed.
