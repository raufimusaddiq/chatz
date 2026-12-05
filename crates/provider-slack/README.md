# provider-slack

Native Slack provider over [`slack-morphism`](https://crates.io/crates/slack-morphism):
Web API calls plus Socket Mode push events, mapped into the same `ProviderEvent`
stream every other provider uses. See `BLUEPRINT.md` and `spec/LAWS.bend`
(`slack_*` laws).

## Tokens

The token comes from the process environment and is never written to disk or
committed:

| Purpose | Variables (first non-empty wins) |
| --- | --- |
| Bot or user API token | `CHATMUX_SLACK_TOKEN`, `SLACK_BOT_TOKEN`, `SLACK_USER_TOKEN` |
| App-level token for Socket Mode | `CHATMUX_SLACK_APP_TOKEN`, `SLACK_APP_TOKEN` |

Without an app-level token the provider still authenticates and serves history
on demand, but live Socket Mode events are off. With both tokens it connects
Socket Mode, and a dropped socket reconnects through the law-gated backoff.

## Required scopes

Bot token scopes:

- `channels:read`
- `groups:read`
- `im:read`
- `mpim:read`
- `channels:history`
- `groups:history`
- `im:history`
- `mpim:history`
- `chat:write`

App-level token scope (Socket Mode):

- `connections:write`

## Example

```bash
export CHATMUX_SLACK_TOKEN="xoxb-..."
export CHATMUX_SLACK_APP_TOKEN="xapp-..."
cargo run -p app-ui
```

The offline runtime check uses a fake transport and needs no token or network:

```bash
cargo run -p provider-slack --example slack_smoke
```
