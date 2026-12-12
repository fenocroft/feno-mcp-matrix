# feno-mcp-matrix

Matrix ChatOps adapter for FenoCroft. It runs as a stdio MCP server and uses outbound Matrix Client-Server `/sync` long polling. No webhooks, listening ports, or reverse proxy are required. Use a Matrix Client-Server URL for Tuwunel, Synapse, Dendrite, Conduit, or another compatible homeserver.

## Setup

Build with Rust 1.96 or newer using `cargo build --release --locked`. Create a dedicated Matrix user and obtain a device access token through your homeserver's Client-Server login flow. Keep the token out of the command line and config files. Join the bot to each intended room using that account; the adapter does not accept invitations automatically. The bot needs permission to send room messages and reactions.

Set these variables in `fenod`'s environment, or map variables from a service environment as in the example below:

| Variable | Value |
| --- | --- |
| `MATRIX_HOMESERVER_URL` | Matrix Client-Server base URL, e.g. `https://matrix.example.org` |
| `MATRIX_USER_ID` | Bot's full Matrix ID, e.g. `@feno:example.org` |
| `MATRIX_ACCESS_TOKEN` | The bot device's access token |

```toml
[mcp_plugins.matrix_chat]
transport = "stdio"
command = "/usr/local/bin/feno-mcp-matrix"
chat_platform = "matrix"
supports_live_edits = true

[mcp_plugins.matrix_chat.env_from_host]
MATRIX_HOMESERVER_URL = "MATRIX_HOMESERVER_URL"
MATRIX_USER_ID = "MATRIX_USER_ID"
MATRIX_ACCESS_TOKEN = "MATRIX_ACCESS_TOKEN"

[chat.rbac]
approvers = ["matrix:@operator:example.org"]
steerers = ["matrix:@maintainer:example.org"]
viewers = ["*"]

# Add this to the agent that should announce runs in this room:
# [agents.chat]
# announce_channels = ["matrix_chat:!roomid:example.org"]
```

Use the immutable Matrix room ID (`!…`). `fenod` owns chat routing, run bindings, approval permissions, and the three-second live edit cadence. A room listed in an agent's `announce_channels` routes inbound triggers to that agent. Otherwise, `fenod` uses its default agent, if configured.

## Using the bot

- In the room timeline, mention the bot and give it a task, or send `/feno <task>` as message text. Clients that reserve `/` for local commands can use the mention form.
- Reply in the run's Matrix thread to steer it. `fenod` can also route a direct reply to a status or approval message.
- Tap ✅ or ❌ on an approval card. To attach a denial note, reply directly to the card or in its run thread with `deny: <note>`. `approve` is also supported as a text reply.
- Tap 🛑 on an active status card to request cancellation. Acknowledgements appear as 👀, ✅, or ⛔.

The adapter discards the first sync's timeline and resumes from its token. A process restart starts at a new baseline, so messages sent while the adapter was offline are not replayed. No chat mappings, messages, or sync cursors are stored on disk. There are no LLM-visible tools.

`fenod` calls `feno_chat.upsert_status`, `feno_chat.prompt_approval`, `feno_chat.finish_run`, and `feno_chat.ack_input` over MCP. The adapter uses native Matrix `m.thread` relations, `m.replace` edits, and `m.reaction` annotations.

## Encrypted rooms

Build with `cargo build --release --locked --features e2ee`. Use a separate device token for this process; do not reuse the access token of another running Matrix client. The homeserver's `whoami` endpoint must return that token's device ID. Configure Matrix device verification and key sharing so room participants can share keys with the bot.

The optional feature persists only the Matrix SDK's SQLite crypto store under `$XDG_DATA_HOME/feno/plugins/matrix-crypto` (defaults to `$HOME/.local/share/feno/plugins/matrix-crypto`), with a separate directory per homeserver/user/device. For `fenod` stdio execution, add `env_passthrough = ["XDG_DATA_HOME", "HOME"]` to `[mcp_plugins.matrix_chat]`. Optionally map `MATRIX_CRYPTO_PASSPHRASE` via `env_from_host` before creating the store to encrypt its private data. Keep the store and its passphrase across restarts and run only one bot process per device.

Without `e2ee`, sends to encrypted rooms fail closed. With it, room messages are encrypted by the SDK; standard Matrix reaction annotations remain visible to the homeserver.

## Verification

`cargo test --locked` runs the SDK stdio duplex harness against a local Matrix mock and verifies that the default build refuses to send plaintext to encrypted rooms. `cargo test --locked --features e2ee` verifies encrypted delivery and restores crypto keys across a restart. `feno-mcp-matrix --tools-json` prints the four orchestrator-only tool schemas as an offline JSON array.

## Container or native binary

Build locally with rootless Podman (or replace `podman` with `docker`). The first command after the build checks the schema without any credentials.

```sh
podman build -t localhost/feno-mcp-matrix:local .
podman run --rm --network=none localhost/feno-mcp-matrix:local --tools-json
# Export the variables described above before launching the connector.
podman run --rm -i --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  --env MATRIX_HOMESERVER_URL --env MATRIX_USER_ID --env MATRIX_ACCESS_TOKEN \
  localhost/feno-mcp-matrix:local
```

Use `-i` without a TTY: MCP JSON-RPC uses stdin and stdout. The image runs as UID 65532. Pass secrets by environment variable name at runtime, never as build arguments. The default image supports unencrypted rooms. For persistent E2EE, use the native `e2ee` build described above.

For a release with a published image, `feno plugin install matrix --method container` and `feno plugin enable matrix --agent <agent-id> --method container` select the catalog's pinned GHCR image. Use `--method binary` for a native archive. Both modes expose the same tools and require the same host policy. See the [catalog guide](https://github.com/fenocroft/feno-plugins#native-and-container-delivery).
