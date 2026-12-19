.PHONY: help dev build serve www mock test test-www lint fmt notices docker clean
.DEFAULT_GOAL := help

# Device selection and bind address come from the binary's own env vars, so
# `make dev NEMS_HOST=study` (or `NEMS_HOST=study make serve`) just works:
# make exports command-line variables to recipes. NEMS_BIND likewise.

# Backend the `www` dev server proxies /api to: `make serve` or `make mock`.
NEMS_API ?= http://127.0.0.1:7373

# Enable Sleevenote sync by default in `make dev` / `make serve` (override with
# `NEMS_SLEEVENOTE=false` or an IP).
NEMS_SLEEVENOTE ?= true

# The version the image's binary reports: the docker context has no .git for
# build.rs to read, so it is passed in, in the form build.rs stamps.
NEMS_TAG ?= $(shell git log -1 --format=%cs)-$(shell git rev-parse --short=7 HEAD)

help: ## Show this help message
	@grep -hE '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-15s\033[0m %s\n", $$1, $$2}'

# No separate site step: build.rs runs the svelte build (installing www deps
# when they change) and embeds it, and skips vite when www/ is unchanged.
dev: ## Debug build, then run it: TUI + web remote (NEMS_HOST=<ip|name> to pick a wiim)
	NEMS_SLEEVENOTE=$(NEMS_SLEEVENOTE) cargo run

build: ## Release build (target/release/nems)
	cargo build --release

serve: ## Debug build, then run headless: web remote only
	NEMS_SLEEVENOTE=$(NEMS_SLEEVENOTE) cargo run -- serve

www: ## Vite dev server for www, /api proxied to $(NEMS_API)
	cd www && NEMS_API=$(NEMS_API) pnpm run dev

mock: ## Fake nems API on 127.0.0.1:7373 for frontend work without a wiim
	cd www && pnpm run mock

test: ## Rust test suite (hermetic: never touches devices on the LAN)
	cargo test

# Not part of `test`, which needs nothing but cargo.
test-www: ## Frontend unit tests: vitest over www/tests (needs node + pnpm)
	cd www && pnpm test

lint: ## Every check: clippy, rustfmt, svelte-check, prettier
	cargo clippy --all-targets -- -D warnings
	cargo fmt --check
	cd www && pnpm run check
	cd www && pnpm run lint

# prettier for www: it formats .svelte files too.
fmt: ## Format Rust (cargo fmt) and frontend (prettier)
	cargo fmt
	cd www && pnpm run format

# Not part of `lint`: the check needs the sources of every crate for linux
# and macos (`cargo fetch --locked`), which a plain build does not download.
notices: ## Regenerate THIRD-PARTY-NOTICES.md after a dependency change (needs node, `cargo fetch` and www/node_modules)
	node tools/notices.ts

docker: ## Build the image `nems` and save it to nems.tar.zst (load: `zstd -dc nems.tar.zst | docker load`)
	docker build --build-arg NEMS_VERSION=$(NEMS_TAG) -t nems -t nems:$(NEMS_TAG) .
	docker save nems:latest | zstd -T0 -f -o nems.tar.zst

# Local extras, when present.
-include .local.mk

clean: ## Remove cargo output and the built site
	cargo clean
	rm -rf www/build www/.svelte-kit
