# provider-slack

Native Slack provider over [`slack-morphism`](https://crates.io/crates/slack-morphism):
Web API calls plus Socket Mode push events, mapped into the same `ProviderEvent`
stream every other provider uses. See `BLUEPRINT.md` and `spec/LAWS.bend`
(`slack_*` and `oauth_*` laws).

## Sign in (end users)

Slack is one button: **Sign in with Slack**. No env vars and no Slack app
creation by the user.

1. The app opens `https://slack.com/oauth/v2/authorize` in the **system
   browser** (never a WebView) with the developer's baked client id, the bot
   scopes, a random `state`, and a PKCE `code_challenge` (`plain`).
2. Slack redirects to a one-shot loopback listener,
   `http://127.0.0.1:<random port>/callback`.
3. The listener accepts exactly one request (or times out after 120 s), checks
   the `state`, closes, and the app exchanges the code for a bot token and, when
   Slack returns one, the authed user token.
4. The tokens are stored **encrypted at rest** by `crates/session-crypto` under
   its own magic (`CHMXSLT1`) and keyring entry (`slack-tokens`): DPAPI on
   Windows, OS keychain + XChaCha20-Poly1305 on Linux/macOS. They are
   Debug-redacted and never logged.

**Sign out** (in the Slack room header) deletes the token file and returns to
the sign-in panel. A revoked or expired token is treated the same way: the
provider drops the stored tokens and asks you to sign in again.

The `oauth_*` laws in `spec/LAWS.bend` pin the state machine
(`Idle -> AwaitingBrowser -> Exchanging -> Connected | Error`), the state
mismatch/timeout errors, the one-shot listener, and the sign-out path.

## Developer one-time setup

Do this once per Slack app; end users never see it.

1. Create an app at <https://api.slack.com/apps>.
2. **OAuth & Permissions**: add the loopback redirect
   `http://127.0.0.1` (Slack allows local OAuth redirects; the app picks a
   random port at sign-in, so there is no fixed port to register). Add the bot
   scopes below.
3. **Socket Mode**: turn it on and generate an app-level token with the
   `connections:write` scope (`xapp-...`).
4. Bake the identity into release builds from the build environment (never
   committed):

   ```powershell
   $env:CHATZ_SLACK_CLIENT_ID     = "<client id>"
   $env:CHATZ_SLACK_CLIENT_SECRET = "<client secret>"
   $env:CHATZ_SLACK_APP_TOKEN     = "<xapp-...>"
   cargo build --release -p app-ui
   ```

   Add the same three names as GitHub Actions secrets for release builds. A
   developer build can instead use runtime overrides `SLACK_CLIENT_ID`,
   `SLACK_CLIENT_SECRET`, `SLACK_APP_TOKEN`, or a `slack.json` file in the app
   data dir (`%LOCALAPPDATA%\ChatMux\slack.json` on Windows,
   `~/.local/share/ChatMux/slack.json` on Linux,
   `~/Library/Application Support/ChatMux/slack.json` on macOS):

   ```json
   {
     "client_id": "…",
     "client_secret": "…",
     "app_token": "xapp-…"
   }
   ```

   Resolution order is runtime env > `slack.json` > baked values. `slack.json`
   is gitignored. `CHATMUX_SLACK_TOKEN` / `SLACK_BOT_TOKEN` / `SLACK_USER_TOKEN`
   remain developer-only token overrides; end users should use sign-in.

## Socket errors: ignore unknown events, reconnect real failures

slack-morphism routes two very different things through the same error
handler, so the provider classifies by error type (laws
`slack_unknown_event_ignored` and `slack_socket_error_reconnects`):

- **Unparseable / unknown event** (`SlackClientProtocolError`): Slack adds
  event and envelope types all the time. The frame is ignored — counted and
  logged once per type — with no `AuthChanged` and no reconnect.
- **Everything else** (Socket Mode / WSS / transport errors): a real failure.
  The slot goes `Disconnected` and reconnects through the capped backoff.

**Known gap:** slack-morphism 2.34 also self-heals silently on a clean
WebSocket `Close` and on a ping timeout (`on_disconnect -> restart_client`).
Its public listener callbacks (`hello`, `command`, `interaction`,
`push_events`) expose no disconnect hook, so chatmux cannot observe those
restarts and does not emit `Disconnected`/`Connected` around them — the UI
simply keeps the current state while the library swaps the socket. If a future
release adds a disconnect callback, wire it through
`slack_socket_disconnect_state` and `slack_auth_transition`.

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

```powershell
# developer override only; end users click "Sign in with Slack"
$env:CHATMUX_SLACK_TOKEN = "xoxb-..."
$env:CHATMUX_SLACK_APP_TOKEN = "xapp-..."
cargo run -p app-ui
```

The offline runtime check needs no Slack workspace and no network: it runs a
fake OAuth server and fake transport on loopback, proves the `oauth_*` laws,
stores the tokens encrypted, and checks the state-mismatch path writes nothing.

```bash
cargo run -p provider-slack --example slack_smoke
```
