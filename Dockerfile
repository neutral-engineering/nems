# syntax=docker/dockerfile:1
#
# nems as a headless appliance: `nems serve` (web remote, API, DLNA media
# server), no TUI, running as uid/gid 1337 with the music library at /library.
#
#   docker build -t nems .             (or `make docker`)
#   docker run -d --network host -v ./library:/library nems
#
# --network host is not optional on a normal LAN: finding WiiMs and being
# found as a media server are both SSDP multicast, which docker's bridge
# network doesn't pass. The host directory has to be writable by 1337
# (`chown -R 1337:1337 ./library`), or run with `--user $(id -u):$(id -g)`;
# when it isn't, nems says so once and serves the library read-only.
#
# Build with BuildKit (the default on current docker): the cache mounts are
# what make a second build fast.

# `rust:latest` is the newest stable. No system libraries are linked (rustls
# with ring, no openssl; SQLite is compiled in, with the image's gcc), so the
# stock image is all the toolchain needed.
FROM rust:latest AS rust-base
# The site comes from the `site` stage; build.rs only copies and gzips it.
ENV NEMS_SKIP_SITE_BUILD=1
WORKDIR /app

# www/src/lib/api.gen.ts, the API's TypeScript: not in git, written by
# build.rs from src/model.rs, and the site can't be checked or built without
# it. There is no running a build script alone, so this is the release build
# with no site (www/src/lib is all build.rs needs, to write into): through
# the cache mounts it shares with `build`, that stage then compiles only
# nems itself again, around the real site.
FROM rust-base AS types
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    mkdir -p www/src/lib \
    && cargo build --release --locked \
    && cp www/src/lib/api.gen.ts /api.gen.ts

# node 25+ ships without corepack, so pnpm comes from npm; the version is the
# one www/package.json's `packageManager` names.
FROM node:26-trixie-slim AS site-deps
RUN npm install -g pnpm@12.21.0
WORKDIR /www
COPY www/package.json www/pnpm-lock.yaml www/pnpm-workspace.yaml www/.npmrc ./
RUN --mount=type=cache,target=/root/.local/share/pnpm/store \
    pnpm install --frozen-lockfile

# The frontend half of `make lint`, and `make test-www`: svelte-check,
# prettier and vitest, over all of www/ (tests, dev/ and configs too), from
# the same installed tree the site is built from, before `vite build` has
# written anything prettier would then have to ignore.
FROM site-deps AS www-check
COPY www/ ./
COPY --from=types /api.gen.ts ./src/lib/api.gen.ts
RUN pnpm run check \
    && pnpm run lint \
    && pnpm test \
    && touch /www-ok

# Only what vite reads, the same list as build.rs's SOURCE_INPUTS, so tests,
# dev/ and prettier's config can't invalidate this layer. Kit stamps each
# build's time into the site, so every vite run here is a new www/build and,
# in `build` below, a new release binary.
FROM site-deps AS site
COPY www/src ./src
COPY www/static ./static
COPY www/vite.config.ts www/tsconfig.json ./
COPY --from=types /api.gen.ts ./src/lib/api.gen.ts
RUN pnpm run build

# The rust half of `make lint`, and `make test`. No www/build here, so
# build.rs embeds its placeholder page: the real site is checked by www-check
# and embedded by the release stage below.
FROM rust-base AS rust-check
# Not as root: file permissions don't bind root, and the tests that take
# write access away from the library would skip themselves instead of running.
RUN rustup component add rustfmt clippy \
    && useradd --uid 1337 --create-home ci \
    && chown ci /app
USER ci
COPY --chown=ci Cargo.toml Cargo.lock build.rs ./
COPY --chown=ci src ./src
COPY --chown=ci tests ./tests
# fmt first: it needs no compile, so a formatting slip fails in seconds rather
# than after the whole test build.
# The caches are this stage's own (`id=`), owned by its user: the release
# stage's are root's, and a cache mount keeps the owner it was created with.
RUN --mount=type=cache,id=nems-check-registry,uid=1337,target=/usr/local/cargo/registry \
    --mount=type=cache,id=nems-check-git,uid=1337,target=/usr/local/cargo/git \
    --mount=type=cache,id=nems-check-target,uid=1337,target=/app/target \
    cargo fmt -- --check \
    && cargo clippy --locked --all-targets -- -D warnings \
    && cargo test --locked \
    && touch /app/rust-ok

# `docker build --target test`: every check `make lint`, `make test` and
# `make test-www` run.
# It depends on both check stages, so BuildKit runs them (in parallel) and
# fails if either does. CI builds it before the image.
FROM scratch AS test
COPY --from=www-check /www-ok /ok/www
COPY --from=rust-check /app/rust-ok /ok/rust

FROM rust-base AS build
# Only what the release binary is built from — tests/ and docs can't
# invalidate this layer.
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY --from=site /www/build ./www/build
# The context has no .git (.dockerignore), so build.rs can't stamp the version
# itself: `make docker` passes it. A bare `docker build .` reports `unknown`.
# Declared below the COPYs so a new version doesn't invalidate their layers.
ARG NEMS_VERSION
ENV NEMS_VERSION=$NEMS_VERSION
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
    && cp target/release/nems /nems

FROM debian:trixie-slim
# ca-certificates: art for streaming sources is redirected to, not fetched,
# but keep https to the outside world working for anything that is.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1337 nems \
    && useradd --uid 1337 --gid 1337 --no-create-home --home-dir /library --shell /usr/sbin/nologin nems \
    && install -d -o 1337 -g 1337 /library
COPY --from=build /nems /usr/local/bin/nems
# The GPL asks that whoever gets the binary gets the license with it, and the
# licenses of what is compiled into it ask the same of theirs
# (tools/notices.ts writes that file).
COPY LICENSE THIRD-PARTY-NOTICES.md /usr/share/licenses/nems/
ARG NEMS_VERSION
LABEL org.opencontainers.image.title="nems" \
      org.opencontainers.image.description="n.e. music system: wiim remote + dlna media server" \
      org.opencontainers.image.licenses="GPL-3.0-or-later" \
      org.opencontainers.image.version="${NEMS_VERSION}"
# Everything nems writes lives in the one volume: the music, the playlists
# and the list of imported zips (/library/nems-metadata.db), and under
# /library/.state its own state (server UDN, last-selected WiiM) — neither is
# ever indexed as music, and all of it survives a new container.
ENV NEMS_LIBRARY=/library \
    XDG_STATE_HOME=/library/.state \
    NEMS_BIND=0.0.0.0:7373
VOLUME /library
EXPOSE 7373/tcp 1900/udp
USER 1337:1337
WORKDIR /library
# nems answers SIGTERM itself (ssdp byebye, in-flight uploads refused).
STOPSIGNAL SIGTERM
ENTRYPOINT ["nems"]
CMD ["serve"]
