# Getting started with LibriSync Server

A step-by-step guide for people who have barely used Docker and never used git. It takes
about fifteen minutes.

**What you end up with:** a program running on a computer at home that keeps your
Audible, Libro.fm, Chirp and Audiobooks.com books downloaded as normal audio files, with a web page to
manage it and (optionally) the LibriSync phone app connected to it.

## What you need

- **A computer that stays on.** A home server, a NAS that runs Docker (Synology, Unraid,
  …), a Raspberry Pi 4 or 5 with a 64-bit system, or a normal Windows/Mac/Linux PC. It
  needs about **1 GB of free memory** and room for your audiobooks.
- **Your store logins** (Audible, Libro.fm, Chirp and/or Audiobooks.com).

You don't need git or any programming knowledge: the server comes ready-made, and Docker
downloads it for you.

## 1. Install Docker

Docker runs the server in a sealed box, so it can't interfere with anything else on the
computer.

- **Windows or Mac:** install **Docker Desktop** from <https://www.docker.com/products/docker-desktop/>
  and start it. Wait until it says it is running.
- **Linux:** open a terminal and run
  `curl -fsSL https://get.docker.com | sh`, then log out and back in.
- **NAS:** install Docker from your NAS's app store ("Container Manager" on Synology,
  built in on Unraid). You'll need its terminal (SSH) for the steps below.

Check that it works. Open a terminal (**Windows:** PowerShell, **Mac:** Terminal) and type:

```
docker --version
docker compose version
```

Both should print a version number. If the second one says "unknown command", update
Docker.

## 2. Make a folder for LibriSync

Make a folder that will hold LibriSync's settings file, for example `C:\librisync` on
Windows or `librisync` in your home folder on Mac/Linux. Inside it, make a folder called
`config`.

Decide where the finished **audiobooks** should go, for example `D:\Audiobooks` or
`/home/me/Audiobooks`. It can be a folder you already have.

| Folder | What's in it |
|---|---|
| **config** | its database, settings and **your store logins**. Keep it private and back it up. |
| **audiobooks** | the finished books. If you use Audiobookshelf or Plex, point them at this folder too. |

## 3. Save the settings file

In the `librisync` folder, create a text file called **`docker-compose.yml`** (Notepad is
fine; make sure it doesn't end up as `docker-compose.yml.txt`) and paste this into it:

```yaml
services:
  librisync:
    image: ghcr.io/promises/librisync-server:latest
    container_name: librisync
    environment:
      - PUID=1000
      - PGID=1000
      - TZ=Etc/UTC
    volumes:
      - ./config:/config
      - /path/to/audiobooks:/audiobooks
    ports:
      - "8383:8383"
    restart: unless-stopped
```

Then change three things:

1. **The audiobooks line.** Replace `/path/to/audiobooks` with your audiobooks folder.
   Only change the part **before** the colon, and use forward slashes `/` even on Windows:

   ```yaml
         - ./config:/config
         - D:/Audiobooks:/audiobooks
   ```

   or on Linux `- /home/me/Audiobooks:/audiobooks`. Leave `./config:/config` as it is: it
   means "the `config` folder next to this file". (You can also give a full path there,
   e.g. `- C:/librisync/config:/config`.)
2. **Your time zone.** Change `TZ=Etc/UTC` to yours, e.g. `TZ=Europe/Oslo` or
   `TZ=America/New_York`. It decides when night-time downloads happen.
3. **Linux/NAS only:** set `PUID` and `PGID` to your user's ids (run `id` in a terminal and
   use the `uid` and `gid` numbers), so the books are saved as you, not as some other user.
   On Windows and Mac, leave them at `1000`.

Leave everything else as it is. The indentation (spaces at the start of the lines)
matters: keep it exactly as above.

## 4. Start it

In the terminal, go to the `librisync` folder and start it:

```
cd C:\librisync          # Windows (use your own path)
cd ~/librisync           # Mac / Linux
docker compose up -d
```

The first time, Docker downloads the server (about 200 MB), which takes a minute or
two. When you get your prompt back, `docker ps` shows a container called `librisync`.

## 5. Open the web page and create your login

1. Open **<http://localhost:8383>** in a browser on the same computer, or
   `http://<the computer's IP address>:8383` from another device at home.
2. It asks for a **setup code**. That's a security measure, so nobody else on your network
   can claim the server first. Find it with:

   ```
   docker compose logs librisync | grep -i "setup code"
   ```

   (On Windows PowerShell: `docker compose logs librisync | Select-String "setup code"`.)
3. Enter the code, choose a username and a password, and you're in.

## 6. Add your stores

Go to **Accounts → Add account**:

- **Audible:** choose your country, then **Sign in with a code**. The page shows a short
  code. Open the link it shows on any device, sign in to Amazon as usual, and type the
  code. Your password never goes through LibriSync.
- **Libro.fm / Chirp / Audiobooks.com:** your email and password.

The server reads your library straight away. **New purchases are downloaded
automatically.** Your existing library is downloaded gradually: for Audible about 20 books
a day by default, because Audible blocks accounts that download too much at once. You can
follow it under **Activity**, and change the pace under **Settings → Audible pacing**.

## 7. Connect the phone app (optional)

In the LibriSync app on your phone:

1. In the server's web page: **Settings → Devices → Pair a phone**. A QR code appears.
2. In the app: **Settings → Connect to LibriSync Server → Scan QR code**.

Your phone can now browse the server's library, ask the server to fetch a book, and
download finished books onto the phone. This works on your home Wi-Fi. To reach it from
outside your home too, set up Tailscale (next step).

## 8. Use it away from home with Tailscale

Tailscale is a free private network ("tailnet") between your own devices. With it, your
phone reaches the server from anywhere — the office, a train, abroad — over an encrypted
connection, and you don't open anything on your router or put the server on the internet.
It takes about ten minutes. (The alternative is a reverse proxy with your own domain; see
"Behind nginx" in [README.md](README.md). That's more work.)

**1. Create a Tailscale account.** Go to <https://login.tailscale.com/start> and sign up
(Google, Microsoft, Apple or GitHub login). The free plan is enough.

**2. Switch on two things in the admin console.** Open <https://login.tailscale.com/admin/dns>:

- **MagicDNS:** click *Enable MagicDNS* (it may already be on).
- **HTTPS Certificates:** further down, click *Enable HTTPS*.

Note the **tailnet name** on that page (something like `tail1234.ts.net`); your server
will be `https://librisync.tail1234.ts.net`.

**3. Get the two Tailscale files.** In your `librisync` folder:

- Make a folder called `tailscale`, and in it a text file called **`serve.json`** with
  exactly this (it's [`tailscale/serve.json`](tailscale/serve.json) in this repository):

  ```json
  {
    "TCP": {
      "443": { "HTTPS": true }
    },
    "Web": {
      "${TS_CERT_DOMAIN}:443": {
        "Handlers": {
          "/": { "Proxy": "http://librisync:8383" }
        }
      }
    }
  }
  ```

  Leave `${TS_CERT_DOMAIN}` as it is: Tailscale fills in the address itself.
- Replace your `docker-compose.yml` with the contents of
  [`docker-compose.tailscale.yml`](docker-compose.tailscale.yml), and make the same three
  changes as in step 3 (audiobooks folder, time zone, `PUID`/`PGID`). Leave the
  `tailscale` part and the `172.16.83.x` addresses as they are.

**4. Start it again:**

```
docker compose up -d
```

**5. Sign the server in to Tailscale.** Run

```
docker compose logs tailscale
```

and look for a line `To authenticate, visit:` followed by a `https://login.tailscale.com/a/…`
link. Open that link in your browser and sign in with your Tailscale account. The server
now appears as **librisync** under *Machines* in the admin console.

**6. Check it in LibriSync.** In the web page, open **System → Status**. Next to
*Tailscale* it should say **Phones pair over Tailscale** with the `https://librisync.….ts.net`
address. If it says something else, the message under it (and under *Health*) tells you
what is missing. It can take up to a minute to update.

**7. Put Tailscale on your phone.** Install the **Tailscale** app (Play Store / App Store),
sign in with the **same account**, and switch it on.

**8. Pair the phone** as in step 7 above: **Settings → Devices → Pair a phone**, then scan
the QR code in the LibriSync app. The panel now says "Phones pair over Tailscale": the QR
code carries the Tailscale address by itself, whichever address your browser is on. A phone
you paired before setting up Tailscale keeps its old home address: remove it under
Settings → Devices and pair it again.

That's it. Whenever the Tailscale app on the phone is on, LibriSync works wherever you are.

**Optional: no login link.** Instead of step 5 you can create an *auth key* in the admin
console (Settings → Keys), and put it in `docker-compose.yml` on the
`# - TS_AUTHKEY=tskey-auth-...` line (remove the `#`).

## Everyday use

| You want to… | Run this in the `librisync` folder |
|---|---|
| see if it's running | `docker ps` |
| read what it's doing | `docker compose logs --tail 100 librisync` |
| stop it | `docker compose down` |
| start it again | `docker compose up -d` |

It starts by itself when the computer reboots.

## Updating

1. **Back up your `config` folder** (just copy it somewhere).
2. In the `librisync` folder:

   ```
   docker compose pull
   docker compose up -d
   ```

The first command downloads the newest version, the second restarts the server on it.
Your books, logins and settings live in your own `config` and audiobooks folders, so they
carry over untouched. What changed in each version is in the
[changelog](CHANGELOG.md).

## If something goes wrong

- **"no matching manifest" when starting:** your computer's system isn't one the image
  is made for. It needs 64-bit Intel/AMD or 64-bit ARM (on a Raspberry Pi, a 64-bit
  Raspberry Pi OS).
- **"port is already allocated":** something else uses port 8383. In `docker-compose.yml`
  change `"8383:8383"` to e.g. `"8390:8383"` and open `http://localhost:8390` instead.
- **"yaml: line …" or "did not find expected key":** the indentation in
  `docker-compose.yml` got mixed up. Paste the file again from step 3 and redo the changes.
- **Books don't appear in the audiobooks folder** and the log says "permission denied"
  or "not writable": fix `PUID`/`PGID` (step 3) or the folder's permissions, then
  `docker compose up -d`.
- **The web page asks for a setup code again after a restart:** a new code is printed at
  every start until you've created your login. Read it from the log again.
- **The phone can't connect over Tailscale:** is the Tailscale app on the phone switched
  on, and signed in to the same account as the server? Open
  `https://librisync.<your tailnet>.ts.net/ping` in the phone's browser: it should show
  `{"status":"OK"}`. The very first visit can take a few seconds while Tailscale gets the
  certificate.
- **System → Status says Tailscale "Needs sign-in":** open the login link from
  `docker compose logs tailscale` (step 8.5). An old link may have expired: run
  `docker compose restart tailscale` and use the new one.
- **"HTTPS certificates are off" or "MagicDNS is off":** switch them on in the admin console
  (step 8.2). LibriSync notices within a minute.
- **"Tailscale Serve isn't serving HTTPS":** `tailscale/serve.json` is missing or has a
  typo. Check it against step 8.3, then `docker compose restart tailscale`.
- **"Pool overlaps with other one" when starting:** another Docker network already uses
  `172.16.83.0/24`. In `docker-compose.yml` change all three `172.16.83.` addresses to
  another free range, e.g. `172.16.84.`.
- **Audible says "throttled":** Audible is limiting your account, usually after many
  downloads in a short time. The server pauses Audible for a day by itself. Don't retry
  by hand; it only makes the block last longer.

Still stuck? Open an issue at <https://github.com/Promises/librisync-server/issues> with
the output of `docker compose logs --tail 200 librisync` (check it first for anything
private).
