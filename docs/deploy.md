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

## Settings (environment, or a `.env` next to `compose.yaml`)

| Variable | Default | Meaning |
|---|---|---|
| `KHZ_MUSIC` | `/srv/music` | Host folder holding the rips and `library/`; mounted at `/music`. Rips and library must be on one btrfs filesystem (reflinks). |
| `KHZ_DATA_DIR` | `./data` | Host folder for the database and the thumbnail cache; mounted at `/data`. Back it up: it holds logins, collections, decisions and (from Phase 3) listening history. |
| `KHZ_LISTEN` | `0.0.0.0:4410` | Where the server listens. Use `127.0.0.1:4410` if Traefik runs on this host, so nothing reaches it except through Traefik. |
| `KHZ_MB_CONTACT` | project URL | MusicBrainz contact (email or URL) in the User-Agent. |
| `KHZ_SPEAKER_URL` | (none) | Sonos: this server's LAN address, which speakers stream audio and covers from (e.g. `http://192.168.1.10:4410`). Unset = no Sonos. |
| `KHZ_GATEWAY_URL` | (none) | The gateway to connect out to (e.g. `wss://gateway.441khz.net`); see below. |
| `KHZ_GATEWAY_KEY` | (none) | This home's key for the gateway, from `khz gateway-key <home>`. Keep it secret. |

The database stores paths relative to the music folder and the library, so the same
`data/` works from the container (`/music`) and from a host binary (`/srv/music`).

## Logins

```sh
podman-compose run --rm khz user add <name> --admin   # prompts for the password
podman-compose run --rm khz user add <name>           # a non-admin; re-run to reset a password
```

Later: Authelia in front (see PLAN.md, Users and visibility).

## MCP (an assistant working through the library)

`/mcp` is a Model Context Protocol endpoint for an assistant such as Claude Code. It can
read the library and its flags, and propose fixes: a MusicBrainz match, keeping a disc's
own tags, covers to pick from, or a note. Each waits on Review, a card per album, for you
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
`X-Forwarded-Proto` to mark the login cookie `Secure`. A file-provider snippet for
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
(the separate `441khz-cloudflare` repo), and the Worker passes requests for the Sonos paths (`/smapi`, `/sonos`,
`/login`, `/static`, and signed cover thumbnails under `/thumb`) down it. Nothing else is
reachable that way. Audio still goes straight from the server to the speakers on the LAN;
covers go through the gateway because the Sonos app only loads them over HTTPS.

1. Make a key for this home: `podman-compose run --rm khz gateway-key home`. It prints
   `KHZ_GATEWAY_KEY=…` and the key's hash.
2. In the Worker's repo, give it the hash (comma-separate several homes' hashes):
   `npx wrangler secret put HOME_KEYS`.
3. Deploy it: `npm install && npm run deploy` (Node from `mise`). Its `wrangler.jsonc`
   names the account, the address (`gateway.441khz.net`) and `DEFAULT_HOME`, the home
   public traffic goes to.
4. Set `KHZ_GATEWAY_URL=wss://gateway.441khz.net` and `KHZ_GATEWAY_KEY` in `.env` and
   restart. The log says `gateway: connected to …`, and `https://gateway.441khz.net/healthz`
   answers `ok`.
5. In the Sonos developer portal, point the endpoints at the gateway's address: SOAP
   `/smapi`, reporting `/smapi/reporting/v2.3`, radio `/smapi/radio/v2.3`.

`/healthz` answers without a login: `ok` when the database opens, 503 otherwise.
