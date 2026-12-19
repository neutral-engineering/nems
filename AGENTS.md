# AGENTS.md

nems ("neutral engineering music system") is one Rust binary that runs the
music in a house: a remote for WiiM / LinkPlay streamers (terminal UI and an
embedded Svelte web UI) and a UPnP/DLNA media server for a music library of
its own, with uploads, playlists and optional Sleevenote sync. `README.md` is
the user-facing reference (flags, library layout, the whole HTTP API). Read
the `//!` header of a module before changing it: each one states the
invariants the code below it keeps.

## Layout

| path                | what                                                                               |
| ------------------- | ---------------------------------------------------------------------------------- |
| `src/main.rs`       | CLI, startup wiring, `serve` vs TUI                                                |
| `src/controller.rs` | the one owner of the device connection; poll loop, play queue, discovery           |
| `src/wiim.rs`       | LinkPlay `httpapi.asp` client: raw device strings become typed values here         |
| `src/upnp.rs`       | SSDP, device descriptions, SOAP (ContentDirectory, AVTransport), DIDL-Lite         |
| `src/model.rs`      | the web contract: its serde form is the JSON API                                   |
| `src/server.rs`     | axum router: `/api/*`, the embedded site, errors → HTTP statuses                   |
| `src/library.rs`    | the local library: scan, index, stable ids, browse tree                            |
| `src/ingest.rs`     | uploads: streaming, zip checks, tagging, journaled placement                       |
| `src/imports.rs`    | fingerprints of imported zips, so the same zip isn't sent or unpacked twice        |
| `src/playlists.rs`  | SQLite (`<library>/nems-metadata.db`): playlists, schema migrations                |
| `src/mediaserver/`  | nems as a DLNA server: `ssdp`, `cds` (ContentDirectory), `gena`, `media`           |
| `src/tui/`          | ratatui front end, Elm-style: `app` (state + pure `update`), `view`, `keys`        |
| `build.rs`          | builds `www/`, embeds it, writes `www/src/lib/api.gen.ts`, stamps the version      |
| `www/`              | SvelteKit (static adapter, Svelte 5 runes) web remote; `dev/mock.ts` fakes the API |
| `www/tests/`        | vitest unit tests for `www/src/lib`                                                |
| `tests/`            | integration tests over real loopback sockets; `tests/common` is a fake WiiM        |
| `tools/notices.ts`  | writes `THIRD-PARTY-NOTICES.md`: the licenses of what the binary is built from     |
| `.github/`          | GitHub Actions: each push to main is checked, then built into the image on ghcr.io |

Front ends (TUI, web) only ever talk to `Controller`; they never touch
`wiim`/`upnp` directly.

## Commands

```sh
make test     # cargo test — hermetic, never touches devices on the LAN
make test-www # vitest over www/tests (needs node; `make test` doesn't)
make lint     # clippy -D warnings, cargo fmt --check, svelte-check, prettier --check
make fmt      # cargo fmt + prettier
make mock     # fake API on 127.0.0.1:7373 (no WiiM needed)
make www      # vite dev server, /api proxied to the mock or a real `make serve`
make notices  # regenerate THIRD-PARTY-NOTICES.md (needs node, `cargo fetch`, www/node_modules)
```

- A plain `cargo build` also runs the Svelte build (pnpm). For backend-only
  work set `NEMS_SKIP_SITE_BUILD=1`: it embeds a placeholder page and skips
  pnpm/vite entirely. `cargo test` and `cargo clippy` work fine that way.
- Run a single test file with `cargo test --test library`, a unit test with
  `cargo test --lib imports::`.
- Frontend tests are vitest, `cd www && pnpm test`, beside `pnpm run check`
  (svelte-check) and `pnpm run lint` (prettier), which cover the tests too.
  They live in `www/tests/*.test.ts`, never under `www/src`: `build.rs`
  hashes `src`, so a test there would rerun vite on the next cargo build.
  vitest reads `vite.config.ts` itself (so `#lib/*` and runes work as in the
  site); a `vitest.config.ts` would replace it, not merge with it.
  `dev/mock.ts` runs on plain `node` (node strips types).
- pnpm 12 reads its settings from `www/pnpm-workspace.yaml` (`engineStrict`:
  a node outside `engines` fails the install, and so the cargo build), not
  from `www/.npmrc`, which stays for the npm fallback in `build.rs`.
- CI runs `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D
warnings` and `cargo test --locked` as a non-root user, so commit
  `Cargo.lock` with any dependency change.
- `.github/workflows/docker.yml` is that CI on GitHub: the Dockerfile's
  `test` stage (every check above, `docker build --target test`), then the
  release image for amd64 and arm64, smoke-tested and pushed to ghcr.io as
  `latest` and `<YYYY-MM-DD-sha7>`. It runs on every push to main, so main
  only gets what is ready to ship. Its actions are pinned by commit.

### Running the real binary by hand

`nems serve` discovers devices by SSDP, connects to a WiiM, and advertises
its library on the LAN. To try something without touching the user's
speaker, state or real library, pin it to an address nothing answers and
give it scratch dirs:

```sh
XDG_STATE_HOME=$tmp/state NEMS_SKIP_SITE_BUILD=1 cargo run -- serve \
  --bind 127.0.0.1:17373 --library $tmp/lib --host 127.0.0.1:9
```

A `--host` that is an address is the only place nems will connect, and
bound to loopback it does not advertise the scratch library. It is not
silent: it still searches the LAN by SSDP and reads the descriptions of what
answers (reads only; nothing is sent to a player).

Never send player commands (`/api/cmd`, `/api/play`) to a real device as
part of testing: the tests use the fake in `tests/common` for that.

## Changing the API

1. Types go in `src/model.rs`. It is compiled twice (once inside `build.rs`
   to generate TypeScript), so it may use nothing from the rest of the crate.
   Derive `ts_rs::TS` behind `cfg_attr(not(app_crate), …)` as its
   neighbours do, and add the type to the `decls!` list in `build.rs`
   (the build asserts every dependency is listed).
2. `www/src/lib/api.gen.ts` is generated on every cargo build and is not in
   git. Never edit it; re-export new types from `www/src/lib/api.ts`.
3. Each error enum maps to exactly one HTTP status in `src/server.rs`
   (`ingest_status`, `playlist_status`, `control_status`). Matches there are
   exhaustive with no `_` arm on purpose: a new variant must not compile
   until it has a status.
4. Mirror the change in `www/dev/mock.ts` (node builtins only: it must run
   offline) and document it in the API section of `README.md`.
5. Renaming a field or variant in `model.rs` is a breaking change to the
   web UI.

## Things that must stay in step

- `src/imports.rs` `Fingerprint` ↔ `www/src/lib/fingerprint.ts` ↔
  `fingerprintOf` in `www/dev/mock.ts`: SHA-256 of the file length (8 bytes
  LE) plus its last `TAIL` (1 MiB) bytes. The Rust unit tests hold the
  reference vectors; `www/tests` checks both TS copies against them (the
  mock's over HTTP), so add a vector there when adding one in Rust.
- `AudioFormat::from_ext` ↔ `AUDIO_EXTENSIONS` in `www/src/lib/api.ts`.
- `extension()` in `src/library.rs` ↔ `extension()` in `www/src/lib/api.ts`
  (split at the last dot; a dotfile or a trailing dot has none; ASCII lower
  case).
- `src/tui/text.rs` formatting ↔ `www/src/lib/format.ts` (both round a
  sample rate to one decimal with ties to even; `www/tests/format.test.ts`
  holds values the Rust printed).
- `SSE_IDLE_RESEND` in `src/server.rs` ↔ `SSE_IDLE_RESEND_MS` in
  `www/src/lib/live.svelte.ts` (the page calls a stream dead 5s past it) ↔
  the resend in `www/dev/mock.ts`.
- The product's name: `NAME` in `src/lib.rs` (the crate name in
  `Cargo.toml`) ↔ `APP_NAME` in `www/src/lib/app.ts` ↔ `APP_NAME` in
  `www/dev/mock.ts`. Runtime strings are built from these; the `NEMS_*`
  environment variables, `#[error]` messages, `www/src/app.html` and prose
  spell it out.
- Playlist name rules: `PlaylistName` in `model.rs` ↔ `checkName` in
  `www/src/lib/playlists.svelte.ts` ↔ the mock.

## Conventions

- **Database**: `MIGRATIONS` in `src/playlists.rs` is append-only: add a
  step, never edit one that shipped. The db is only opened in a writable
  library and never created by a read. Other modules reach it through
  `playlists::read` / `playlists::write`.
- **Library writes** are transactions: assemble in `<library>/.incoming/job-*`,
  journal, then rename into place under `Library::write_lock`. The library
  must never show half an album or lose the old one. Dot-named entries and
  `nems-metadata.db*` are never indexed as music.
- **Ids** are FNV-1a hashes of library-relative paths, stable across rescans
  and restarts. Don't introduce ids that depend on scan order or process
  state.
- **Blocking work** (scans, unzip, SQLite) runs off the async runtime
  (`spawn_blocking` / the `blocking` helper in `server.rs`).
- **Untrusted input**: zip entry names are never used as paths; names shown
  in logs or JSON go through `ingest::printable`; state-changing routes check
  `Origin`; upload content types are deliberately non-CORS-simple.
- **Errors** are `thiserror` enums with a human `message()` that includes
  causes; `anyhow` only at the edges (`main.rs`, the TUI's terminal shell).
  Clippy runs with `-D warnings`.
- **Comments** say why, not what, in full sentences; tests are named as
  sentences (`a_zip_imported_before_is_refused_without_being_unpacked`).
  README prose is lowercase.
- **Dependencies** are kept few, and each one in `Cargo.toml` carries a
  comment saying why it is there and whether it was already in the tree.
  No system libraries (rustls + ring, bundled SQLite). After any change to
  `Cargo.lock` or `www/pnpm-lock.yaml`, run `make notices` and commit
  `THIRD-PARTY-NOTICES.md`: `node tools/notices.ts --check` fails when it is
  stale, and the image ships that file.
- **Tests** are hermetic: 127.0.0.1 only, `Discovery::Off` (or
  `Discovery::At` a loopback responder), audio and zips generated in memory
  (`tests/common/audio.rs`), scratch dirs under the
  system temp dir. Some tests behave differently as root (permissions don't
  bind); CI runs them as uid 1337.
- MSRV is Rust 1.89, edition 2024 (let chains are used freely).
