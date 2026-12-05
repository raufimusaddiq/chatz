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
   scopes, a random `state` of the form `<port>.<random>`, and a PKCE S256
   `code_challenge` (`base64url(sha256(verifier))`).
2. Slack redirects to the static HTTPS relay page
   `https://raufimusaddiq.github.io/chatz/slack-callback/`. Its inline JS (no
   third-party code, strict CSP, `referrer` `no-referrer`) reads `code|error`
   and `state`, and forwards the query to `http://127.0.0.1:<port>/callback`
   **only** when the state port is exactly one of 53682-53686. Any other port
   shows an error and never redirects, so the page cannot be used as an open
   redirect. Nothing is stored or logged.
3. Only a `GET /callback` carrying `code` or `error` counts. Favicons, probes
   and silent connections get a 404 or a 5 s read timeout and the listener
   keeps waiting until the 120 s deadline. The browser page is a neutral
   "You can return to ChatMux", never reflected input.
4. The listener checks the `state`, closes, and the app exchanges the code
   (with the PKCE verifier) for a bot token and, when Slack returns one, the
   authed user token.
5. The tokens are stored **encrypted at rest** by `crates/session-crypto` under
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
2. **OAuth & Permissions**: register **only** the HTTPS relay as the redirect
   URL:

   ```
   https://raufimusaddiq.github.io/chatz/slack-callback/
   ```

   The public app (`A0CPNPTU59T`) has public distribution active and **no**
   loopback redirect URLs registered — Slack removed the `http://127.0.0.1`
   exception for it. Every build, debug included, sends the relay URL to both
   authorize and exchange; the same computed value is used, so Slack's
   byte-for-byte match cannot drift (law `redirect_default_relay`). PKCE S256 is
   enabled on the Slack app permanently, so leave it on.

   The app tries the loopback ports in order on `127.0.0.1` only and uses the
   first free one. If all five are busy it shows an error; close the other app
   and retry.

   **Direct loopback (dev only):** if you really want the local redirect, make a
   **separate** dev Slack app, enable PKCE, and register the five loopback
   redirects there (Slack matches byte-for-byte, including the port):

   ```
   http://127.0.0.1:53682/callback
   http://127.0.0.1:53683/callback
   http://127.0.0.1:53684/callback
   http://127.0.0.1:53685/callback
   http://127.0.0.1:53686/callback
   ```

   Then build with `RedirectMode::Loopback` via
   `SlackAppConfig::with_redirect_mode`. This is not a supported production
   path and is off by default.

   The relay page is `docs/slack-callback/index.html`, served by GitHub Pages
   from `main:/docs`. It is pure static HTML with an inline script, a strict CSP
   and no third-party requests. Its only outbound action is a redirect to an
   allow-listed `127.0.0.1:53682..53686` port read from the OAuth state; it
   stores and logs nothing. PKCE S256 still protects the code in transit, and
   the loopback listener still compares the full state (port + random) before
   exchanging anything. `cargo xtask check` fails if the page's port list
   drifts from `LOOPBACK_PORTS`.

   Add the bot scopes below.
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
   **debug** developer build can instead use runtime overrides
   `SLACK_CLIENT_ID`, `SLACK_CLIENT_SECRET`, `SLACK_APP_TOKEN`, or a
   `slack.json` file in the app data dir
   (`%LOCALAPPDATA%\ChatMux\slack.json` on Windows,
   `~/.local/share/ChatMux/slack.json` on Linux,
   `~/Library/Application Support/ChatMux/slack.json` on macOS):

   ```json
   {
     "client_id": "…",
     "client_secret": "…",
     "app_token": "xapp-…"
   }
   ```

   In debug builds the resolution order is runtime env > `slack.json` > baked
   values. A release build ignores env and `slack.json` entirely: only the baked
   identity is used. `slack.json` is gitignored.
   `CHATMUX_SLACK_TOKEN` / `SLACK_BOT_TOKEN` / `SLACK_USER_TOKEN` are debug-only
   token overrides; a release uses only the stored OAuth token, so sign-out
   sticks and a stray env var cannot replace the signed-in account.

   **Known limit:** a `client_secret` baked into a distributed binary is
   extractable by anyone who has the binary; treat it as public. PKCE S256
   protects the code exchange but does not hide the secret. Rotate the secret
   if it is abused, and use Slack's public-client/PKCE-only mode instead if a
   future Slack app supports it.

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
# debug-only developer override; end users click "Sign in with Slack"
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
