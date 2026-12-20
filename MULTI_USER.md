# Multi-user (fork prototype)

This fork adds family/friends users to LibriSync Server. Everyone connects their own store
accounts, and all purchases sync into **one shared library**. It is a prototype and has not
been reviewed upstream.

## How it works

- **First user = admin.** Setup is the same as upstream. When upgrading, the existing user
  becomes admin and owns every existing store account.
- **Invite people:** Settings → Users → *Create invite link*. The link works once and
  expires after 7 days. Send it however you like. The person picks a username and
  password, then lands on Accounts to connect their own Audible/Libro.fm/etc.
- **Roles.**
  - *Admin*: everything, as upstream.
  - *Member*: browses the shared library, wanted list, queue and history. Queues
    downloads. Connects, syncs, pauses and disconnects **their own** accounts. Pairs their
    own phones. Edits their profile and password. A member cannot change settings, users,
    notifications, logs or tasks, edit the queue, skip/forget books, or touch other
    people's accounts.
    Upstream's Audible marketplaces (`PUT /accounts/{id}/marketplaces`, `…/probe`) and
    PDF supplements (`GET /supplements`, the settings) are admin-only too, as upstream has them.
- **Ownership.** Each store account belongs to the person who connected it. Everyone can
  see every account and its health, but only the owner or an admin can change it.
  Signing in to an account someone else already connected is refused, so tokens can't be
  taken over. For Audible, the new device registration is deregistered again.
- **Licence budget.** When a book is owned by several people, a manual download uses the
  requester's own account where possible. Forcing past a cooldown is allowed only on your
  own account.
- **Attribution.**
  - Books show who owns them.
  - Downloaded books record whose library they came from (`downloads.contributor_*`). This
    survives disconnects and user deletion.
  - Library has a *Whose books* filter (`GET /books?owner=me|<id>`).
  - History shows who did what.
- **Disconnect** deletes the account's sign-in. Downloaded books stay in the pool,
  still credited.
- **Disable a user:** they are signed out everywhere, their phones stop working, and their
  accounts pause. **Delete a user:** their accounts move to the admin who deleted them.
- **Password reset:** Settings → Users → *Reset link*. The link is valid for 1 day. No
  email is needed.

## API additions

| Endpoint | Who |
|---|---|
| `GET /auth/state` now also returns `userId`, `displayName`, `role` | anyone |
| `PATCH /auth/profile` `{displayName}` | signed-in user |
| `POST /auth/invite/check` `{token}` / `POST /auth/invite/accept` `{token, username, displayName, password}` | anonymous, rate-limited |
| `GET /users` | admin: full; member: `{id, name}` only |
| `PATCH /users/{id}` `{role, disabled, displayName}`, `DELETE /users/{id}`, `POST /users/{id}/reset-link` | admin |
| `GET/POST /invites`, `DELETE /invites/{id}` | admin |

The response types also gain fields:

- `AccountView.owner`
- `BookView.owners` and `BookView.contributor`
- `HistoryItem.actor`
- `DeviceView.userId`

The API key is still admin-equivalent.

All state lives in `server.db` (migration `0008_multi_user.sql`; numbered 0006 before upstream took 0006 and 0007, and renumbered in place at startup), and the core schema is
untouched. **Don't downgrade to an upstream image after inviting people.**

## Not done yet

- Per-user notifications: `authExpired` still goes to the global webhooks only.
- OIDC/PocketID.
- Email delivery of invites.
- Per-user caps on manual downloads.
- Tagging the contributor into the ABS `metadata.opf`.
- The SSE stream is still broadcast to everyone (fine for a trusted household).
