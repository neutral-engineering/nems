# nems - [n.e.](https://neutral.engineering) music system

nems stands for "neutral engineering music system". it is one rust binary
that runs the music in a house: a remote for wiim / linkplay streamers, and
a music library of its own that every upnp/dlna player on the lan can browse
and stream.

<p align="center">
  <img src="zzz_nems.png" width="430" alt="the nems web remote: what's playing, transport and volume, and the library's albums">
</p>

- remote: play, pause, stop, next, prev, seek, volume, presets, and
  switching between the wiims on the lan, from a ratatui terminal ui or a
  svelte web remote (for your phone), both thin clients of one controller
- browse other dlna media servers from the remote, including the wiim's own
  usb library (`<name>:USB Disk`, port 8200)
- library: upload bandcamp zips (or single audio files) from the web ui, and
  the wiim, its app, bubbleupnp and any other upnp/dlna player can browse
  and stream them
- playlists of the library's own tracks, made in the web ui, that show up
  as folders on the media server
- optional two-way sync of the library with a sleevenote player (off by
  default)

talks to wiim / linkplay devices over their https api + upnp.

## run

```sh
cargo run -- --host study          # tui + web remote on 0.0.0.0:7373
cargo run -- serve --host study    # headless: web remote only
cargo run -- --no-web              # tui only
```

| flag / env                              | what                                                                               |
| --------------------------------------- | ---------------------------------------------------------------------------------- |
| `--host` / `NEMS_HOST`                  | ip, `ip:port`, or device name. default: last selected, else first found            |
| `--bind` / `NEMS_BIND`                  | web ui + api address, default `0.0.0.0:7373`                                       |
| `--media-server` / `NEMS_MEDIA_SERVERS` | extra dlna description urls, for when ssdp multicast doesn't get through           |
| `--allow-host` / `NEMS_ALLOW_HOSTS`     | dns names the api may be reached by (ips, localhost, this box's name ok)           |
| `--library` / `NEMS_LIBRARY`            | music library dir, default `$XDG_DATA_HOME/nems/library`                           |
| `--name` / `NEMS_NAME`                  | the library's name on the lan, default `nems on <hostname>`                        |
| `--no-upnp` / `NEMS_NO_UPNP`            | don't advertise the library by ssdp (the tui and web ui still show it)             |
| `--max-upload` / `NEMS_MAX_UPLOAD`      | largest upload: bytes or `500M`, `4G`. default `4GiB`                              |
| `--sleevenote` / `NEMS_SLEEVENOTE`      | enable sleevenote sync: `true` (lan discovery) or `ip` / `ip:port`. off by default |
| `RUST_LOG`                              | log filter. tui mode logs to `$XDG_STATE_HOME/nems/nems.log`                       |

on/off env vars (`NEMS_NO_UPNP`, `NEMS_SLEEVENOTE`) take
`1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`; `NEMS_SLEEVENOTE` (and
`--sleevenote`) also takes a fixed `ip` or `ip:port` for when udp discovery
can't reach the player (bare `--sleevenote` means `true`).

discovery is ssdp, so devices on another vlan need `--host <ip>` (and
`--media-server` for their libraries). a `--media-server` description is
read again every 5 minutes, and at once when ssdp hears another device answer
at that url, so a renamed or replaced server shows up without a restart. the last selected device is saved in
`$XDG_STATE_HOME/nems/state.json`.

## library

nems is also a standard upnp/dlna media server (contentdirectory:1), on
the web port: `/upnp/device.xml`, soap at `/upnp/control/{cd,cm}`, files at
`/media/<id>.<ext>` (range requests, dlna headers). it answers ssdp m-search
on udp 1900 (shared: so_reuseaddr + so_reuseport, next to minidlna or
whatever else) and notifies on every interface. read-only to upnp; music
comes in through the web ui's upload, or by copying files in and hitting
rescan.

- layout: `<artist>/<album>/<nn> <title>.<ext>` + `cover.jpg`. any other
  nesting works too: an album is one directory's tracks. dot-named files and
  dirs (`.incoming`, `.state`, `.DS_Store`) are never indexed.
- browse tree: albums, artists → albums, all tracks, recently added,
  playlists. ids are hashes of paths, the same across rescans and restarts.
- playlists: of the library's own tracks, made in the web ui (or the api,
  below), kept in `<library>/nems-metadata.db` (sqlite; the only thing
  nems writes beside the music, made by the first playlist or the first
  imported zip; never indexed, and no upload can take its name). an entry remembers its track
  by path, so a rescan keeps it; one whose file is gone shows as
  unavailable (and isn't browsed or played) until the file is back. they
  are a folder of the media server, so the tui, the web ui and any upnp
  control point browse and play them as they do albums. a library nems
  can't write has none.
- formats: flac, mp3, m4a (aac/alac), aac, ogg, opus, wav, aiff; tags read
  with lofty. covers: `cover.*`/`folder.*`/`front.*`, else the embedded one.
- uploads: a zip (bandcamp's) or one audio file. zips are checked before
  anything is unpacked: no `..`, absolute paths, drive letters or symlinks;
  at most 2000 entries, 2.5× `--max-upload` unpacked, no zip-bomb ratios.
  `__MACOSX` and dotfiles are dropped; pdfs and such are reported as skipped.
- the same zip twice: every zip that goes in is remembered by fingerprint
  (in `nems-metadata.db`). the web ui fingerprints a zip before sending it
  and keeps it when nems already has it; one sent anyway (curl) is refused
  before anything is unpacked. either way it is the usual "already in the
  library", with replace to send it regardless. a zip counts only while
  every album it made is still there: delete the album, and it goes in again.
- the server's udn is kept in `$XDG_STATE_HOME/nems/udn`.
- a library the process can't write (a host dir owned by someone else in a
  container) is still browsed and streamed; uploads say how to fix it.

run it on an always-on box as a systemd user unit,
`~/.config/systemd/user/nems.service`:

```ini
[Unit]
Description=nems: n.e. music system

[Service]
ExecStart=%h/.cargo/bin/nems serve --host study
Environment=NEMS_LIBRARY=%h/music/nems
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
cargo install --path .
systemctl --user enable --now nems
loginctl enable-linger $USER   # start it at boot, keep it running when you're logged out
```

(no `network-online.target` ordering: a `--user` unit can't see the system's
network targets, and nems doesn't need the network up to start — it keeps
looking for the wiim. lingering is what makes it start at boot.)

## docker

every commit on `main` is built into an image for amd64 and arm64 and pushed
to the github container registry, as `latest` and as the build it is
(`YYYY-MM-DD-sha7`, what `nems --version` prints):

```sh
mkdir -p library && sudo chown -R 1337:1337 library
docker run -d --name nems --restart unless-stopped --network host \
  -v ./library:/library ghcr.io/neutral-engineering/nems
```

`--network host` is not optional on a normal lan: finding wiims and being
found as a media server are both ssdp multicast, which docker's bridge
network doesn't pass. the container runs as uid 1337 and keeps everything it
writes (music, playlists, its own state) in `/library`. settings are the
`NEMS_*` variables above (`-e NEMS_HOST=bedroom`). `compose.yaml` does the
same for `docker compose`, with a named volume for the library: docker makes
it writable by the container, so uploads work with no `chown`. `make docker`
builds the image from a checkout instead.

## tui keys

| keys                              | what                                   |
| --------------------------------- | -------------------------------------- |
| `space` `s` `n` `p`               | play/pause, stop, next, prev           |
| `+` `-` `m`                       | volume ±2, mute                        |
| `,` `.` / `[` `]`                 | seek ∓10s                              |
| `enter` / `l` / `h`               | open or play / open / back             |
| `a` `/` `r`                       | play all, filter, reload               |
| `j` `k` / `g` `G`                 | down, up / top, bottom (arrows too)    |
| `pgup` `pgdn` / `ctrl-b` `ctrl-f` | page up, down                          |
| `ctrl-u` `ctrl-d`                 | half page up, down                     |
| `1` `2` `3` / `tab` `shift-tab`   | library, presets, devices / next, prev |
| `w`                               | open the web remote in a browser       |
| `?` `q`                           | help, quit                             |

player keys go to the device on screen: if the device changes before one
lands (switched here or from the web), it isn't sent.

## build

`cargo build` runs the svelte build in `www/` (pnpm, npm fallback), copies
it into `OUT_DIR`, gzips it there and embeds it with sppl. it only reruns
the install or vite when their inputs change (stamps in
`www/node_modules/.cache/nems`, shared by debug and release), and needs
neither pnpm nor npm when nothing has. `NEMS_SKIP_SITE_BUILD=1` (or
`true`/`yes`) embeds whatever `www/build` holds, picking up a later
`pnpm run build` on the next `cargo build` (placeholder page if none was
built), for backend-only iteration or a separately built site; `0`,
`false` or empty build as usual.

```sh
cd www && pnpm install
pnpm run mock        # or `make mock`: fake api on 127.0.0.1:7373 (5 devices, usb library)
pnpm run dev         # or `make www`: vite, proxies /api to $NEMS_API (default 127.0.0.1:7373)
```

`make help` lists the rest (`make test`, `make lint`, `make build`…).

## api

json over http; `model.rs` is the contract.

| method | path                          | what                                                         |
| ------ | ----------------------------- | ------------------------------------------------------------ |
| get    | `/api/state`                  | snapshot: connection, player, queue                          |
| get    | `/api/events`                 | sse, a snapshot per change (and every 15s)                   |
| post   | `/api/cmd`                    | `{"cmd":"toggle"}`, `{"cmd":"volume","value":40}` [+ device] |
| get    | `/api/servers`                | dlna media servers, selected wiim's library first            |
| get    | `/api/browse`                 | `?server=<udn>&id=<object id>`                               |
| post   | `/api/play`                   | `{"server","id"}` [+ device] — item or container, queued     |
| get    | `/api/presets`                | wiim presets                                                 |
| get    | `/api/devices`                | wiims seen on the lan                                        |
| post   | `/api/device`                 | `{"host"}` — switch device                                   |
| get    | `/api/art`                    | `?url=` — art proxy for urls nems has shown                  |
| get    | `/api/version`                | `{"version":"YYYY-MM-DD-sha7"}`, the build                   |
| get    | `/api/info`                   | process stats (uptime, memory, cpu, listeners, library)      |
| get    | `/api/library`                | the local library (below)                                    |
| post   | `/api/library/upload`         | `?filename=<name>[&replace=true]`, raw body                  |
| post   | `/api/library/rescan`         | re-read the library dir; answers as `/api/library`           |
| get    | `/api/library/imports/{fp}`   | `{imported}`: what the zip with that fingerprint became      |
| get    | `/api/playlists`              | `{writable,playlists}`, in name order                        |
| post   | `/api/playlists`              | `{name, ids?}` → 201 the playlist                            |
| get    | `/api/playlists/{id}`         | the playlist and its entries                                 |
| patch  | `/api/playlists/{id}`         | `{name}` — rename                                            |
| delete | `/api/playlists/{id}`         | → 204                                                        |
| post   | `/api/playlists/{id}/entries` | `{ids}` — append tracks, or every track of a container       |
| put    | `/api/playlists/{id}/entries` | `{entries}` — the new order; left out is removed             |
| get    | `/api/sleevenote`             | sleevenote pairing, discovery, sync progress and last result |
| post   | `/api/sleevenote/discover`    | `[host, ftp_port]` — find a sleevenote in transfer mode      |
| post   | `/api/sleevenote/code`        | `[host, ftp_port]` — ask the sleevenote to show a code       |
| post   | `/api/sleevenote/pair`        | `{code, host?, ftp_port?}` — pair using its transfer code    |
| delete | `/api/sleevenote/pair`        | forget the paired sleevenote                                 |
| post   | `/api/sleevenote/sync`        | `[host, ftp_port]` → 202, start a two-way library sync       |

no auth: anyone who can reach the port can drive the speaker, same as the
wiim's own api. `/api/*` refuses unknown `Host` headers (dns rebinding).

`/api/cmd` and `/api/play` take an optional `"device"`: the host of the wiim
the page was showing (`{"cmd":"volume","value":40,"device":"10.0.0.41"}`).
with it, the write goes to that device only: if another one is connected
(now, or by the time the write would go out) nothing is sent and the
answer is 409 `{error}`. the web ui sends it with every command. a write
after the device stopped answering first asks who answers at its address:
if it is another device, nothing is sent, the answer is 502, and nems
looks for its own device again.

`/api/device` naming the device already connected (at the address in use,
and answering) keeps its session: its queue carries on and it is asked
nothing. naming it while it isn't answering connects again.

`/api/info` answers
`{version,uptime_s,started_at,memory_rss_bytes,cpu_s,listeners,devices,
discovery_in_s,library}`: process facts (`memory_rss_bytes` and `cpu_s` are
linux-only, `null` elsewhere; `discovery_in_s` is `null` when background
discovery is off; `library` is `{artists,albums,tracks,duration_ms,playlists}`
or `null` when serving no library).

`/api/library` is `{server,root,dir,albums,tracks,bytes,upload_limit_bytes,
writable,free_bytes}`: `writable` false means browse and stream only (the
process can't write the dir), `free_bytes` is what's free on its
filesystem.

an upload is the file itself as the body, never multipart, with
`Content-Type` `application/zip`, `application/x-zip-compressed`,
`application/octet-stream` or `audio/*` (none of them cors-"simple", so no
other site's page can post one), and an `Origin`, if sent, must be this
host. it streams to `<library>/.incoming` (never into memory) and answers
201 `{"albums":[{artist,title,tracks,server,id,replaced}],"skipped":[{name,reason}]}`,
or 409 `{error,conflict:{artist,title,track}}` (retry with `replace=true`;
`track` names the track already there when the upload is one loose track,
`null` when a whole album collided), 413 too big (the body, too many zip
entries, or too large unpacked), 415 not a zip or audio, 422 a corrupt zip
or nothing playable in it (`skipped`, when present, says what was), 503
the library isn't writable, two uploads are already running, or nems is
shutting down, 507 not enough disk space (counting the uploads in flight),
408 the body stalled for a minute. a refusal still reads (and drops) up to
64 MiB / 5 s of the body before answering with `Connection: close`, so
the client sees the answer rather than a reset. `POST /api/library/rescan`
checks `Origin` the same way.

a zip's fingerprint is 64 lowercase hex digits: sha-256 of the file's
length (8 bytes, little-endian) followed by its last 1 MiB (all of it when
it is shorter) — the end of a zip is its central directory, every entry's
name, size and crc-32, so it is cheap to work out and still tells zips
apart. `GET /api/library/imports/{fp}` answers
`{"imported":{filename,imported_at,albums:[{artist,title}]}}` when a zip
with that fingerprint was imported and every album it made is still in the
library, `{"imported":null}` otherwise (400 when `fp` isn't a fingerprint).
ask before uploading, as the web ui does (`www/src/lib/fingerprint.ts`);
an upload of such a zip without `replace=true` is the 409 above, naming
its first album, before it is unpacked.

a playlist is `{id,name,tracks,duration_ms,updated_at,server,object_id,entries}`
(the list has the same without `entries`); an entry is
`{entry,object_id,title,artist,album,duration_ms,art_url,available}`.
`object_id` (`playlists$<id>`, `playlists$<id>$<entry>`) goes to
`/api/browse` and `/api/play` as is; playing an entry queues the playlist
from that row. `ids` are object ids of the local library as `/api/browse`
gives them (an album, an artist, another playlist: every track beneath it,
in order); `entries` are entry ids (rows: the same track can be in twice).
names are trimmed, control characters dropped, 1–200 characters. a
playlist change answers with the playlist; 404 for an unknown playlist or
`ids` entry (nothing added), 422 for a bad name or an `entries` id that
isn't there or is listed twice (nothing changed), 413 past 50000 entries,
503 when the library (or its database) isn't writable. changes check
`Origin` as uploads do, and move the contentdirectory's `SystemUpdateID`
as a rescan does.

sleevenote two-way sync is off by default; enable it with `--sleevenote` /
`NEMS_SLEEVENOTE` (`true`/`1`/`yes`/`on` for lan discovery, or a fixed `ip` /
`ip:port`). the `/api/sleevenote*` routes only exist when enabled (404
otherwise), and sync requires a writable local library (`available: true` from
`/api/sleevenote`). pairing and tracked files live in `nems-metadata.db`
(created `0600` on unix because it holds the pairing token); automatic probing
tries https (`:8443`, pinned by certificate fingerprint on first pair) before http (`:8080`),
while the player's own transfer-mode ftp (`:2121`) sends the token in plaintext
on the lan. `POST /api/sleevenote/sync` runs in the background (poll `GET /api/sleevenote`
while `state` is `"syncing"`), pulling new tracks from the player into the
library and pushing local tracks to the player. state-changing sleevenote
routes check `Origin` the same way as playlists and uploads. where sync is
off or unavailable, the web ui keeps the sleevenote logo in its header as a
link to sleevenote.com.

```sh
curl -X POST -H 'Content-Type: application/zip' --data-binary @'Artist - Album.zip' \
  "http://nems-box:7373/api/library/upload?filename=Artist%20-%20Album.zip"
```

## thanks

the table of wiim playback modes and one captured device reply follow
[rustywiim](https://github.com/ozbenh/rustywiim) and
[python-linkplay](https://github.com/velbus/python-linkplay), both under the
mit license.

nems is an independent project. it is not affiliated with or endorsed by
wiim, linkplay, sleevenote or the dlna; those names belong to their owners
and are used here only to say what nems works with.

## license

copyright (c) 2026 patrick gray.

nems is free software: you can redistribute it and/or modify it under the
terms of the gnu general public license as published by the free software
foundation, either version 3 of the license, or (at your option) any later
version. it is distributed in the hope that it will be useful, but without
any warranty; without even the implied warranty of merchantability or
fitness for a particular purpose. the full text is in [`LICENSE`](LICENSE).

the licenses of the crates and npm packages built into nems are reproduced
in [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md), which `make notices`
regenerates.
