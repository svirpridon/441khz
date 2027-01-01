# Running 441khz

One container, started with podman-compose: built from this repo (`localhost/441khz:dev`)
or pulled from GitHub (`ghcr.io/svirpridon/441khz`). It runs the web server by default and
every CLI command on demand.

## Start, stop, update

```sh
podman-compose build            # after pulling new code
podman-compose up -d            # web server on KHZ_LISTEN (default 0.0.0.0:4410)
podman-compose down             # stop it
podman logs -f 441khz_khz_1     # its log
```

### Published images

CI publishes multi-arch (amd64, arm64) images to GHCR after every check passes:

| Tag | What |
|---|---|
| `latest`, `1.2.3`, `1.2` | releases: a `v1.2.3` git tag |
| `edge`, `sha-<commit>` | every push to `main` |

To run one instead of building, set `KHZ_IMAGE` (in `.env`), then pull and start:

```sh
echo 'KHZ_IMAGE=ghcr.io/svirpridon/441khz:latest' >> .env
podman-compose pull && podman-compose up -d
```

`khz --version`, `/healthz` and the logo's tooltip show the version and commit. A release is
just a tag (`git tag v0.2.0 && git push origin v0.2.0`); Cargo.toml's version needn't change.

`restart: unless-stopped` restarts it if it crashes. With rootless podman it only comes
back **after a reboot** when the user's podman restart service runs at boot:

```sh
loginctl enable-linger $USER                     # user services run without a login
systemctl --user enable --now podman-restart.service
```

## Settings

Settings live in **`khz.toml`** in the data folder (`$KHZ_DATA_DIR/khz.toml`, which the
container sees as `/data/khz.toml`); or set `KHZ_CONFIG` to another path. Start from
[`khz.example.toml`](../khz.example.toml): every key is optional, and a misspelled one
stops the server with an error rather than being ignored. The log names the file it read.

Environment variables (or a `.env` next to `compose.yaml`) still work, and a non-blank one
overrides the matching key: `KHZ_LISTEN` → `listen`, `KHZ_SPEAKER_URL` → `speaker_url`,
`KHZ_MB_CONTACT` → `musicbrainz_contact`, `KHZ_GATEWAY_URL` → `gateway`. Two only make sense as variables, because compose uses them to mount folders:

| Variable | Default | Meaning |
|---|---|---|
| `KHZ_MUSIC` | `/srv/music` | Host folder holding the rips and `library/`; mounted at `/music`. Rips and library must be on one btrfs filesystem (reflinks). |
| `KHZ_DATA_DIR` | `./data` | Host folder for the database and the thumbnail cache; mounted at `/data`. Back it up: it holds users, this server's key for the gateway, collections, decisions and (from Phase 3) listening history. |

The keys (see the example for each):

| Key | Default | Meaning |
|---|---|---|
| `listen` | `0.0.0.0:4410` | Where the server listens. Use `127.0.0.1:4410` if Traefik runs on this host, so nothing reaches it except through Traefik. |
| `musicbrainz_contact` | project URL | MusicBrainz contact (email or URL) in the User-Agent. |
| `speaker_url` | (none) | Sonos: this server's LAN address, which speakers stream audio and covers from (e.g. `http://192.168.1.10:4410`). Unset = no Sonos. |
| `gateway` | `https://gateway.441khz.net` | Where people sign in, and where Sonos reaches this server; see below. |

The database stores paths relative to the music folder and the library, so the same
`data/` works from the container (`/music`) and from a host binary (`/srv/music`).

## Signing in

People sign in with Google, at the gateway (`gateway.441khz.net`); there are no passwords
here. The same account signs them in to your server and links Sonos to it. Your music,
ratings and history stay on your server.

**Setting up, once.** A server that isn't connected yet prints a setup link in its log:

```sh
podman logs 441khz_khz_1 2>&1 | grep setup
```

Open it, give the server a name, and check the gateway shows the same code. Whoever
approves it becomes the admin they picked (or the first admin, on a new server). An admin
already signed in can use the gear → Signing in → Connect it instead. The link works until
the server is connected, and a restart makes a new one.

**Adding someone.** The gear → Users → their name → Make an invite link. It's good for a
week, for one person. "New invite" on someone who already signs in hands their user to
whoever opens the new link, and signs them out.

**Addresses.** The gateway only sends people back to addresses an admin has set (the gear
→ Signing in). The one used for setup and `speaker_url` are there from the start; add any
other you open 441khz at, such as the name Traefik serves it on.

**If the gateway is down,** whoever is signed in stays signed in (for a year), and playing
in the browser carries on; signing in and Sonos wait for it. To get in meanwhile:

```sh
podman-compose run --rm khz user signin-link <name>   # a link, once, within 15 minutes
```

**If the server is disconnected** (by an admin, at the gateway), its log has a new setup
link. Connecting it again makes it a new server there: other people need new invites, and
Sonos systems are linked again.

## MCP (an assistant working through the library)

`/mcp` is a Model Context Protocol endpoint for an assistant such as Claude Code. It can
read the library and its flags, and propose fixes: a MusicBrainz match, keeping a disc's
own tags, covers to pick from, or a note. Each waits on Review (on the gear's page), a card per album, for you
to approve or reject; nothing changes until then. It needs an admin's API token, and the gateway never
passes it, so it's reachable only on your network (or tailnet).

```sh
podman-compose run --rm khz user token <admin>    # prints the token once
podman-compose run --rm khz user tokens           # list them
podman-compose run --rm khz user revoke <id>
claude mcp add --transport http khz http://<server>:4410/mcp \
  --header "Authorization: Bearer <token>"
```

## CLI commands next to the running server

```sh
podman-compose run --rm khz status
podman-compose run --rm khz inventory        # after adding rips
podman-compose run --rm khz identify
podman-compose run --rm khz import
podman-compose run --rm khz scan             # after changing library files by hand
podman-compose run --rm khz flags --code weak_match
```

They share the database with the server (SQLite WAL; a 10 s busy timeout) and one
MusicBrainz request clock. Avoid running `import` while you're also acting on the
Review page: both write library folders, and only the server's own actions are
serialized with each other.

## Traefik (production)

Plain HTTP between Traefik and 441khz; Traefik terminates TLS (D10). The server reads
`X-Forwarded-Proto` to mark the session cookie `Secure`. A file-provider snippet for
Traefik v3 (adjust the entry point, cert resolver and LAN ranges):

```yaml
http:
  routers:
    khz:
      rule: Host(`music.example.com`)
      entryPoints: [websecure]
      service: khz
      middlewares: [khz-lan-only]
      tls:
        certResolver: letsencrypt
  middlewares:
    khz-lan-only:
      ipAllowList:
        sourceRange: ["192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12"]  # + the VPN's range
  services:
    khz:
      loadBalancer:
        servers:
          - url: http://127.0.0.1:4410        # or the host's LAN address
        healthCheck:
          path: /healthz
          interval: 30s
```

Everything is LAN/VPN-only. Sonos, which calls from its cloud, reaches the server
through the gateway instead (next section), so nothing needs to be open to the internet.

## The gateway (Sonos from the internet)

Sonos speakers and the Sonos app call the music service from Sonos's cloud. Rather than
opening a port, the server keeps a WebSocket open *out* to a small Cloudflare Worker
(the separate `441khz-cloudflare` repo), and the Worker passes Sonos's requests (`/smapi`)
and signed cover thumbnails (`/thumb`) down it. Nothing else is reachable that way, pages
included. Audio still goes straight from the server to the speakers on the LAN; covers go
through the gateway because the Sonos app only loads them over HTTPS.

The web UI's Sonos tab (`/speakers`: grouping speakers, play/pause, starting a station)
works only on your network.
The Sonos tab doesn't ask the speakers each time: the server subscribes to their UPnP
events and keeps what they report in memory. Speakers send those events to
`speaker_url` (`/upnp/notify/…`, accepted only with an ID from one of the server's own
subscriptions), so that address must be reachable from the speakers, as it already is
for audio. The log says `sonos events: hearing from N speakers`.

Linking: add 441khz in the Sonos app. It opens the gateway in your browser, where you sign
in and choose which of your servers to link; then go back to the Sonos app. If the page
says none of your servers has seen that Sonos system, go on only if you started this
yourself: a link someone sent you would let their Sonos play your music. (A server finds
its Sonos system from the speakers on its network when it starts and every 6 hours.) Add
441khz once per person or server; Sonos allows several accounts of a service. `/sonos`
lists what's linked, and unlinks.

Running a gateway of your own is in that repo's README; point servers at it with `gateway`
in `khz.toml`.

`/healthz` answers without a login: `ok` when the database opens, 503 otherwise.
