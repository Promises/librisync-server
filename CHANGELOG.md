# Changelog

Each release is a git tag `vX.Y.Z`. Its section here becomes the GitHub release notes,
and the image is published as `ghcr.io/promises/librisync-server:X.Y.Z`.

## v0.2.0

Unreleased.

- **Tailscale support.** Run the official `tailscale/tailscale` container next to LibriSync
  (see `docker-compose.tailscale.yml` and README "Away from home with Tailscale") and phones
  pair over the server's private `https://<name>.<tailnet>.ts.net` address, reachable from
  anywhere without opening a port. LibriSync finds Tailscale through its socket
  (`LIBRISYNC_TAILSCALE_SOCKET`) and puts that address into the pairing QR code by itself;
  only `LIBRISYNC_APPLICATION_URL` takes precedence. Notification links keep using the
  External URL.
- System → Status shows Tailscale's state and address, and health explains what is missing
  (sign-in, HTTPS certificates, Tailscale Serve).
- The pairing panel says when phones pair over Tailscale, and the pairing response has a
  new `urlSource` field saying where its address comes from.
- A step-by-step "Use it away from home with Tailscale" chapter in the getting started
  guide.

## v0.1.0

The first standalone release of LibriSync Server, the self-hosted companion to the
[LibriSync](https://github.com/Promises/LibriSync) app.

- **Audible, Libro.fm and Chirp** accounts in one place. Each library is synced daily and
  new purchases are downloaded automatically. Audible signs in with a code on Amazon's own
  page, so the server never sees your password.
- **Gentle Audible back-fill.** Books you already own are downloaded slowly (by default at
  most 20 licence requests per account a day, 20–60 minutes apart, optionally only at
  night), with an automatic pause when Audible throttles the account. Every limit can be
  changed under Settings → Audible pacing.
- **One chaptered M4B per book, or one MP3 per chapter**, in an Audiobookshelf-friendly
  folder layout with cover and metadata sidecars. Audible Plus titles can be left out of
  automatic downloads.
- **Web UI** for the library, the download queue and history, missing books, accounts,
  settings, notifications and system status, plus a REST API with an API key.
- **Notifications** by webhook or Apprise, and an Audiobookshelf library scan when a book
  is ready.
- **Connected mode for the phone app.** Pair a phone by scanning a QR code (or with the
  API key); it browses the server's library, asks the server to fetch books and downloads
  finished books onto the phone. Every phone gets its own revocable token.
- **LibriVox shelf**: search the catalogue or paste ids and links to add public-domain
  books, which then download in the background.
- **Ready for the internet**: runs under a URL base behind a reverse proxy, trusts
  forwarded headers only from the proxies you name, limits failed sign-ins per address
  and logs them in a fail2ban-friendly form. A one-time setup code protects a fresh server.
- **Lockdown mode** (`LIBRISYNC_LOCKDOWN=true`) and LibriVox seeding for a separate demo or
  review instance.
- Multi-arch Docker image (linux/amd64, linux/arm64) with `PUID`/`PGID`/`UMASK` and a
  health check.
