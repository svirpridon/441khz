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
Keep it private (`chmod 600`): it can hold secrets, or name files that hold them
(`key_file`, `client_secret_file`).

Environment variables (or a `.env` next to `compose.yaml`) still work, and a non-blank one
overrides the matching key: `KHZ_LISTEN` → `listen`, `KHZ_SPEAKER_URL` → `speaker_url`,
`KHZ_MB_CONTACT` → `musicbrainz_contact`, `KHZ_GATEWAY_URL`/`KHZ_GATEWAY_KEY` →
`[gateway]`. Two only make sense as variables, because compose uses them to mount folders:

| Variable | Default | Meaning |
|---|---|---|
| `KHZ_MUSIC` | `/srv/music` | Host folder holding the rips and `library/`; mounted at `/music`. Rips and library must be on one btrfs filesystem (reflinks). |
| `KHZ_DATA_DIR` | `./data` | Host folder for the database and the thumbnail cache; mounted at `/data`. Back it up: it holds logins, collections, decisions and (from Phase 3) listening history. |

The keys (see the example for each):

| Key | Default | Meaning |
|---|---|---|
| `listen` | `0.0.0.0:4410` | Where the server listens. Use `127.0.0.1:4410` if Traefik runs on this host, so nothing reaches it except through Traefik. |
| `musicbrainz_contact` | project URL | MusicBrainz contact (email or URL) in the User-Agent. |
| `speaker_url` | (none) | Sonos: this server's LAN address, which speakers stream audio and covers from (e.g. `http://192.168.1.10:4410`). Unset = no Sonos. |
| `[gateway]` `url`, `key` / `key_file` | (none) | The gateway to connect out to (`wss://gateway.441khz.net`) and a key from `khz gateway-key`; see below. |
| `[oidc]` | (none) | Signing in through Authelia; see Logins. |

The database stores paths relative to the music folder and the library, so the same
`data/` works from the container (`/music`) and from a host binary (`/srv/music`).

## Logins

```sh
podman-compose run --rm khz user add <name> --admin   # prompts for the password
podman-compose run --rm khz user add <name>           # a non-admin; re-run to reset a password
```

### Signing in through Authelia

With an `[oidc]` table in `khz.toml`, the sign-in page gets a "Sign in with Authelia"
button (OpenID Connect; any provider works). The first sign-in links the person to the
441khz user of the same name (`username_claim`, `preferred_username` by default), or
creates one (`create_users`, on by default) with no password. `admin_group` makes the
group's members admins (and everyone else not) at every sign-in; `user_group` limits who
may sign in at all. `password_login = false` drops the password form and sends sign-ins
straight to Authelia (signing out stays on the page, so it doesn't sign you straight back
in). Users made with `khz user add` keep their passwords either way, unless password
sign-in is off.

```toml
[oidc]
issuer = "https://auth.example.net"
client_id = "441khz"
client_secret_file = "/data/oidc.secret"
admin_group = "441khz-admins"
```

On Authelia's side, a client like this (generate the secret's digest with
`authelia crypto hash generate pbkdf2 --variant sha512`; 441khz gets the plain secret):

```yaml
identity_providers:
  oidc:
    clients:
      - client_id: '441khz'
        client_name: '441khz'
        client_secret: '$pbkdf2-sha512$…'
        public: false
        authorization_policy: 'one_factor'   # or two_factor
        require_pkce: true
        pkce_challenge_method: 'S256'
        redirect_uris:
          - 'https://music.example.net/auth/callback'           # 441khz as you reach it
          - 'https://gateway.441khz.net/Sonos_…/1/auth/callback' # only for Sonos linking, below
        scopes: ['openid', 'profile', 'email', 'groups']
        response_types: ['code']
        grant_types: ['authorization_code']
        token_endpoint_auth_method: 'client_secret_basic'
```

The redirect URI is 441khz's own address as the browser reached it, plus
`/auth/callback`; Authelia only accepts the ones listed. Sonos account linking signs in
through the gateway's address: with password sign-in on, that uses the password form;
with it off, list the server's gateway address too (`/<household>/<n>`, from the log's
`gateway: answering at …` line), and the phone doing the linking has to be able to reach
Authelia.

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
`/login`, `/auth/oidc` and `/auth/callback`, `/static`, and signed cover thumbnails under
`/thumb`) down it. Nothing else is
reachable that way. Audio still goes straight from the server to the speakers on the LAN;
covers go through the gateway because the Sonos app only loads them over HTTPS.
The web UI's Sonos tab (`/speakers`: grouping speakers, play/pause, starting a station)
is deliberately not one of those paths: it works only on your network. `/sonos` is the
account-linking page the Sonos app opens, which is why that prefix passes.
The Sonos tab doesn't ask the speakers each time: the server subscribes to their UPnP
events and keeps what they report in memory. Speakers send those events to
`speaker_url` (`/upnp/notify/…`, accepted only with an ID from one of the server's own
subscriptions), so that address must be reachable from the speakers, as it already is
for audio. The log says `sonos events: hearing from N speakers`.

One gateway serves many 441khz servers (yours, a friend's, one for trying things), and
nobody names them. A key (`HOME_KEYS`) only decides who may use the gateway; one person's
servers can share one. Each server makes up its own ID (kept in `gateway-server.id` in
the data folder), finds its Sonos household from the speakers on its network (with
`speaker_url` set: shortly after it starts and every 6 hours), and answers at
`https://gateway.441khz.net/<household>/<n>/`, where the gateway numbers the servers it
has seen in that household 1, 2, … . Servers never see each other's traffic or sign-ins.

1. Make a key: `podman-compose run --rm khz gateway-key` (anywhere; a key isn't tied to a
   machine). It prints `KHZ_GATEWAY_KEY=…` and the hash for `HOME_KEYS`.
2. In the Worker's repo, add the hash to its secret (comma-separated):
   `npx wrangler secret put HOME_KEYS`.
3. Deploy it: `npm install && npm run deploy` (Node from `mise`). Its `wrangler.jsonc`
   names the account and the address.
4. Set the server's `[gateway]` (`url = "wss://gateway.441khz.net"` and the key) in
   `khz.toml`, or `KHZ_GATEWAY_URL`/`KHZ_GATEWAY_KEY` in `.env`, and restart. The log says
   `gateway: connected to …`.
5. Sonos, once: one integration serves every server. In the Sonos developer portal its
   endpoints are on `https://gateway.441khz.net`: SOAP `/smapi`, reporting
   `/smapi/reporting/v2.3`, radio `/smapi/radio/v2.3`.

Linking: add 441khz in the Sonos app, and it opens your 441khz's sign-in (the server in
that Sonos household); sign in and confirm. Only when several servers play on one Sonos
household does the gateway first ask which of those (by each one's LAN address). The
server you link issues a token starting with its ID, and the gateway sends everything
that Sonos system asks with it there. Add 441khz once per server in such a household
(Sonos allows several accounts of a service). An older token (no ID in it) goes to the
household's most recently seen server.

`/healthz` answers without a login: `ok` when the database opens, 503 otherwise.
