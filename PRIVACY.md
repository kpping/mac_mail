# mMail privacy policy

mMail is a personal, open-source email client for macOS. It is used by its developer for the developer's own mail accounts.

**What it does with your data**
- It connects directly from your Mac to your own mail providers over IMAP and SMTP (TLS) and, for providers that need it, signs in with OAuth 2.0 (PKCE).
- Messages are stored only in a local database on your Mac. Search runs locally.
- Passwords and OAuth refresh tokens are stored only in the macOS Keychain. Access tokens are kept in memory only.
- mMail reads mailboxes without changing message state (IMAP EXAMINE and BODY.PEEK).

**What it does not do**
- There is no mMail server. No mail, contact, calendar or account data is sent to the developer or to anyone else.
- No telemetry, analytics, advertising, profiling, or third-party SDKs.
- No sale or sharing of data. It does not access contacts or calendars.
- It does not scan or extract message content, other than local search indexing on your own Mac.

**Your control**
Delete the data folder (`~/Library/Application Support/mMail`) and the `mMail` Keychain items to remove everything. Revoking mMail in your mail provider's account security settings invalidates its tokens.

**Contact**
Open an issue at https://github.com/kpping/mac_mail.

Last updated: 2026-11-29
