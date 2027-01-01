# Changelog

Each release is a git tag `vX.Y.Z`. Its section here becomes the GitHub release notes,
and the image is published as `ghcr.io/promises/librisync-server:X.Y.Z`.

## v0.5.0

- **Rename accounts.** The pencil on an account's card gives it a name of your own, handy
  with several Audible accounts. Signing in again keeps it; leaving it blank goes back to
  the sign-in name.
- **Name your book files.** **Settings → Media management → File name** takes the same
  tokens as the folder templates (default `{title}`, as before). It applies to new
  downloads; existing files aren't renamed, and downloading a book again keeps the name
  it has. MP3-per-chapter books keep their chapter
  names.

## v0.4.1

- **Very long books now download.** Box sets of roughly 190 hours or more failed while
  joining or converting (`Cannot allocate memory`), even with plenty of free RAM. Expect
  such a book to need about 4 GB of memory and free disk of several times its size, and to
  spend a long while validating.
- Those books also get the LibriSync identity tags; their index was over the tag
  writer's size limit.

## v0.4.0

Brings the server up to the LibriSync core's port of Libation 14.x.

- **More than one Audible marketplace per account.** Audible keeps a separate library per
  country; a title bought while your Amazon address was set to another country lives in
  that store. **Accounts → Marketplaces** checks the other marketplaces (only when you ask)
  and lets you tick the ones to sync with the same sign-in. Licences are requested from
  the store a book was found in. A marketplace another account of the same login already
  syncs can't be ticked twice. New API: `PUT /accounts/{id}/marketplaces`,
  `POST /accounts/{id}/marketplaces/probe`, and `AccountView.additionalMarketplaces`.
- **Books that left your library are noticed.** After a sync that read every store to its
  last page with nothing skipped, books it no longer saw (returns, lapsed Plus titles,
  pre-orders the store stopped listing) are flagged as no longer in the library; the next
  sync that sees one clears it. Back-fill and new-purchase downloads skip those and books
  the store marks as not downloadable, instead of spending a refused licence on each.
- **Signing in to Audible again starts clean.** Signing in again to an account with a new
  device registration clears its per-title licence denials and lifts its licence cooldown
  (the next request is a single careful probe). Removing and re-adding an account doesn't.
- **A newly ticked marketplace's titles are your existing library**, downloaded by
  back-fill at its usual pace, not a flood of "new purchase" notifications.
- **Audiobookshelf addresses are forgiving.** A newly entered `…/api`, a browser URL such as
  `…/library/<id>/bookshelf`, or a bare `host:port` now resolves to the server's base
  address (a reverse-proxy path prefix is kept) instead of a 404. Saved addresses keep
  working as they are. Connection errors say
  which address failed and what to check.
- **Audible PDF supplements (opt-in).** Turn on **Settings → Media → Download PDF
  supplements** and an Audible book that comes with a companion PDF gets it saved in its
  folder, named like the book (`Title.pdf`). The link comes from the licence the download
  already requested, so it costs no extra licence. Only a real PDF is kept (an error page
  is discarded), and a PDF that can't be fetched never fails the book. Audiobookshelf
  picks it up with the book as its ebook. For books downloaded earlier, also turn on
  **Settings → Back-fill → Fetch the PDFs of books already downloaded**: once an account
  has no books left to back-fill, its missing PDFs are fetched one at a time. Each of those
  needs its own licence request (the link is only ever in a licence), so they are paced,
  capped and cooled down exactly like book downloads, and titles Audible refused are left
  alone; a PDF already in the folder costs no request, and a PDF that fails is retried
  at most three times, a day apart, without ever failing or retrying the book. Turning
  the switches off takes queued PDF fetches out of the queue. A book's PDF state is on its
  page; new API: `GET /supplements`, `BookView.pdfStatus`, `QueueItem.kind`,
  `SystemStatus.queuedSupplements`, the `supplement` history event (sent to "every
  event" notifications only when a PDF is newly saved or fails).
- **Account ids and emails are masked in the log** (`m…m #3f9a1c`), so a log can be shared
  in a bug report.
- **Core fixes from the Libation 14.x port**, including: a download from a host that ignores
  ranges and drops the connection no longer retries forever; HTML error pages from Audible
  are reported as errors; token refreshes are single-flight; the store's copyright line is
  written into M4B files; chapter timings from the licensed version's metadata.
- **Upgrading:** back up `/config` first. The core database migrates on the first start
  (copyright, sync generations, per-account Plus and marketplace columns). Accounts whose
  ids differed only in letter case (a Libro.fm email typed two ways) are merged into one,
  and the server's own records of the merged-away spelling (history, downloads, queue,
  licence log and backoffs, settings) move with it. The server database gains columns
  for PDF supplements; both PDF switches start off.

## v0.3.0

- **Audiobooks.com.** Add an Audiobooks.com account with its email and password (Google,
  Apple and Amazon sign-in accounts have no password and can't be added). LibriSync keeps
  a session token, not the password. Books are synced daily and download as one file with
  the store's chapters, as M4B or MP3 per chapter. First contributed by
  [@wtanksleyjr](https://github.com/wtanksleyjr).
- **Every book says where it came from.** Downloaded files now carry the store and the
  book's ids: the real ASIN or ISBN (which Audiobookshelf reads) and LibriSync's own
  `LIBRISYNC_SOURCE` / `LIBRISYNC_ID` tags. `metadata.opf` names the store as an
  Audiobookshelf tag (e.g. "Audiobooks.com") and uses the real ISBN as the book's
  identifier. Answers #4.
- **Real genres.** Audible books get their categories (e.g. "Science Fiction & Fantasy",
  "Science Fiction") instead of the fixed "Audiobook", which Audiobookshelf listed as a
  genre on every book.
- **Books downloaded earlier are updated too.** A new task, *Update tags* (System → Tasks),
  runs after start-up and daily and adds the tags to existing downloads. Only the tags
  and `metadata.opf` change: an M4B's metadata is rewritten in place without touching the
  audio, an MP3 is stream-copied, never re-encoded. Expect Audiobookshelf to rescan
  changed books once. Turn it off under **Settings → Media → Update tags of books already
  downloaded** to leave existing files as they are.
- **Upgrading:** back up `/config` first, as always. The first start after upgrading runs
  the tag update over the whole library; large libraries with many MP3 books take a while
  (each MP3 is copied once).
- Health messages about an expired sign-in now name the store.

## v0.2.0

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
