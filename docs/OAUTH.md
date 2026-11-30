# OAuth2 sign-in (Microsoft, Google, Yahoo)

Needed for outlook.com / hotmail.com (the server accepts only OAuth2). Optional for Gmail (an app password also works).
Yahoo works with a per-account client id while our own Yahoo app registration is pending: the id in use belongs to
an existing registered Yahoo client (private use only, never committed to this repo; it lives in the account row).
When Yahoo approves our own app, set that client id and sign in again. AOL is not supported yet (same shape).

## How it works (code: `crates/sync/src/oauth.rs`)
- Authorization code flow with **PKCE** (S256) and a **loopback redirect** (`http://localhost:PORT/`, one-shot local server, `state` checked).
- No client secret for Microsoft (public client). Google's installed-app flow has one: stored in the Keychain only.
- The **refresh token** is stored in the Keychain (`oauth:<account id>`); access tokens live in memory and are refreshed when
  they have less than a minute left. Microsoft rotates refresh tokens: the new one is saved immediately.
- IMAP `AUTHENTICATE XOAUTH2` and SMTP `AUTH XOAUTH2`. A refused token is replaced once; a refused refresh token reports
  "sign in again" (no retry loop). An OAuth account never falls back to a password.
- The token endpoint is reached over our own TLS layer; plain HTTP is accepted only for 127.0.0.1 (tests).
- Yahoo registered only `https://127.0.0.1` as redirect for this client and accepts no loopback listener, so its
  sign-in is paste-back: `oauth_cli login` prints the authorize URL, the browser lands on a page that cannot load,
  and the user pastes the full redirected address back (hidden input). The pasted `state` is checked before the
  code is exchanged (`code_from_redirect`). Yahoo's refresh mirrors the registered client's request: no `scope`, no secret.

## Register your own app (the client id is public, not a secret)
**Microsoft** (portal.azure.com -> Microsoft Entra ID -> App registrations -> New registration; a free tenant is enough):
1. Supported account types: *Accounts in any organizational directory and personal Microsoft accounts* (or personal only).
2. Redirect URI: platform **Mobile and desktop applications**, value `http://localhost`.
3. Authentication -> *Allow public client flows* = Yes.
4. Copy the **Application (client) ID**. Scopes are requested at sign-in (`IMAP.AccessAsUser.All`, `SMTP.Send`, `offline_access`); consent is given in the browser.

**Google** (console.cloud.google.com): OAuth consent screen (External, Testing, add yourself as a test user) -> Credentials ->
OAuth client ID -> *Desktop app* -> client id + secret. In Testing mode refresh tokens expire after 7 days unless the app is
published, so an app password is usually the better choice for Gmail.

## Use it
```
oauth_cli STORE set-client "<account id>" microsoft <CLIENT_ID>      # or: put oauth_client_id in the settings file, then import-file
oauth_cli STORE login "<account id>"                                  # opens the browser; stores the refresh token in the Keychain
oauth_cli STORE status                                                # which OAuth accounts are signed in
oauth_cli STORE check "<account id>"                                  # refresh + IMAP sign-in over the network
oauth_cli STORE logout "<account id>"
```
`account_cli STORE import-file FILE --yes` creates OAuth accounts from `auth = oauth2` + `oauth_provider = microsoft|google|yahoo`
(+ `oauth_client_id`). Account ids are `username@host`.

## Verified live (2026-11-29)
Microsoft: both outlook.com and hotmail.com accounts signed in through one app registration ("Any Entra ID Tenant + Personal
Microsoft accounts", public client, redirect `http://localhost`, endpoint `/common`). The random loopback port is accepted, the
scopes work without adding an Exchange Online API permission (a fresh tenant does not list it), and `outlook.office365.com`
accepts XOAUTH2 over TLS 1.3. A personal Microsoft account has no tenant: the registration needs a free Azure account first
(portal.azure.com sign-up creates "Default Directory"; no subscription or card needed to register an app).
Not verified live: SMTP XOAUTH2 against smtp-mail.outlook.com, refresh-token rotation over time, Google OAuth.

## Verified live (2026-11-29, later)
Yahoo: signed in through the paste-back flow above (the registered client's id, scope `mail-w`, PKCE), refresh token in
the Keychain; `oauth_cli check` signed in to `imap.mail.yahoo.com:993` with XOAUTH2 (Secure, TLS 1.3). No other
client's profile or stored token was ever touched, so the two clients hold independent refresh tokens. The Yahoo
account row (IMAP + SMTP `smtp.mail.yahoo.com:465`) is in the real store. Not verified live: Yahoo SMTP XOAUTH2.
