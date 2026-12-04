# carbon6 build targets. Run `make` for the list.
#
# docker-* targets need only Docker (with buildx); everything else needs a
# local Rust toolchain with the wasm32-unknown-unknown target and Trunk.
# Browser tests additionally use Node 24/npm; ui-browser-install provisions
# their locked JS dependency, matching browsers and OS libraries.

.DEFAULT_GOAL := help
SHELL := /bin/bash

DOCKER       ?= docker
DOCKERFILE   := docker/Dockerfile
# The Rust version, from rust-toolchain.toml (the one place it is set).
RUST_VERSION := $(shell sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)
DOCKER_BUILD  = $(DOCKER) buildx build -f $(DOCKERFILE) --build-arg RUST_VERSION=$(RUST_VERSION)
IMAGE_PREFIX ?= carbon6
TAG          ?= dev
LINT_IMAGE    = $(IMAGE_PREFIX)/lint:$(TAG)
# The checkout is mounted, so its files are the ones checked or formatted; the build and cargo's files go in a volume.
DOCKER_LINT   = $(DOCKER) run --rm -u "$$(id -u):$$(id -g)" -e HOME=/cache/home -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
                -v "$(CURDIR)":/src -v c6-lint-cache:/cache -w /src $(LINT_IMAGE)
# This machine's architecture, as Docker names it (amd64 / arm64).
ARCH         := $(shell uname -m | sed -e 's/x86_64/amd64/' -e 's/aarch64/arm64/')
UI_PORT      ?= 7700
SITE_PORT    ?= 8000
WORKER_PORT  ?= 7701
# Ubuntu release the packages are built on. It sets the minimum glibc, so they
# also install on every later release (22.04: 22.04, 24.04, 26.04, ...).
UBUNTU       ?= 22.04
DEB_DIR       = dist/deb/ubuntu-$(UBUNTU)
CRATE_VERSION = $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
# In UTC, so the same commit gets the same version on every machine.
COMMIT_TIME   = $(shell TZ=UTC git log -1 --format=%cd --date=format-local:%Y%m%d%H%M%S)
# Set when HEAD is the release v<crate version> (or RELEASE=1: CI building
# the release commit before tagging it): its packages get the plain version.
# Between releases they get one that sorts after the last release and every
# earlier commit.
RELEASE      ?=
RELEASE_TAG   = $(or $(RELEASE),$(shell git tag --points-at HEAD --list 'v$(CRATE_VERSION)'))
# <crate version>+git<commit time>.<commit> between releases.
DEB_VERSION  ?= $(if $(RELEASE_TAG),$(CRATE_VERSION),$(CRATE_VERSION)+git$(COMMIT_TIME).$(shell git rev-parse --short HEAD))
# The author of the commit the packages are built from.
DEB_MAINTAINER ?= $(shell git log -1 --format='%an <%ae>')
BREW         ?= brew
BREW_TAP     ?= carbon6/local
BREW_DIR      = dist/brew
# <crate version>.<commit time> between releases: Homebrew puts it in file://
# URLs, so digits and dots only.
BREW_VERSION ?= $(if $(RELEASE_TAG),$(CRATE_VERSION),$(CRATE_VERSION).$(COMMIT_TIME))
BREW_ENV      = HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1
DEB_ARGS      = --build-arg UBUNTU=$(UBUNTU) --build-arg DEB_VERSION=$(DEB_VERSION) --build-arg "MAINTAINER=$(DEB_MAINTAINER)"

.PHONY: help docker-build docker-build-all docker-test docker-lint-image docker-check docker-fmt docker-images docker-head docker-head-stop docker-token docker-login-link \
        docker-deb docker-deb-all docker-deb-test deb deb-test deb-smoke brew-dist brew brew-install brew-test release release-notes \
        ui ui-browser-install ui-browser-test ui-browser-quick ui-browser-perf build print-version test test-under-load check dev-head dev-token dev-login-link dev-worker clean \
        site site-serve site-check site-publish hooks

help: ## Show this help
	@echo "Usage: make <target> [VAR=value]"
	@awk 'BEGIN { FS = ":.*## " } \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } \
		/^[a-zA-Z0-9_-]+:.*## / { printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo

##@ Docker (no local toolchain needed)

docker-build: ## Build Linux binaries for this machine's architecture into dist/linux-<arch>/
	$(DOCKER_BUILD) --target artifacts --platform linux/$(ARCH) --output type=local,dest=dist/linux-$(ARCH) .
	@ls -l dist/linux-$(ARCH)

docker-build-all: ## Build Linux binaries for amd64 and arm64 into dist/linux_{amd64,arm64}/ (the other arch is emulated: slow)
	$(DOCKER_BUILD) --target artifacts --platform linux/amd64,linux/arm64 --output type=local,dest=dist .
	@ls -l dist/*/

docker-test: ## Run the full test suite in Docker
	$(DOCKER_BUILD) --target test --progress plain .

docker-lint-image:
	$(DOCKER_BUILD) --target lint --load -t $(LINT_IMAGE) .

docker-check: docker-lint-image ## Run `make check` in Docker on this checkout: formatting, clippy (also for the web UI's wasm) and the test lint, with the Rust version the Dockerfile pins (the build is kept in the volume c6-lint-cache)
	$(DOCKER_LINT) make check

docker-fmt: docker-lint-image ## Format the source in Docker with the Rust version the Dockerfile pins (rewrites files here; docker-check only checks)
	$(DOCKER_LINT) sh -c 'cargo fmt --all && cargo fmt --manifest-path site/Cargo.toml --all'

docker-images: ## Build runtime images carbon6/c6h:dev and carbon6/c6w:dev (IMAGE_PREFIX, TAG)
	$(DOCKER_BUILD) --target c6h --load -t $(IMAGE_PREFIX)/c6h:$(TAG) .
	$(DOCKER_BUILD) --target c6w --load -t $(IMAGE_PREFIX)/c6w:$(TAG) .

docker-head: ## Run the head in Docker: UI on 127.0.0.1:7700, workers on :7701, data in volume c6h-data
	$(DOCKER_BUILD) --target c6h --load -t $(IMAGE_PREFIX)/c6h:$(TAG) .
	-$(DOCKER) rm -f c6h >/dev/null 2>&1
	$(DOCKER) run -d --name c6h --restart unless-stopped \
		-p 127.0.0.1:$(UI_PORT):7700 -p 127.0.0.1:$(WORKER_PORT):7701 \
		-e C6H_ADVERTISE_HOST=127.0.0.1 -v c6h-data:/data \
		$(IMAGE_PREFIX)/c6h:$(TAG)
	@echo "Head running: open http://127.0.0.1:$(UI_PORT)   (logs: docker logs -f c6h)"

docker-head-stop: ## Stop and remove the head container (the c6h-data volume is kept)
	$(DOCKER) rm -f c6h

docker-token: ## Print a worker enrollment token from the running head container
	@$(DOCKER) exec c6h c6h --config /etc/c6h/c6h.toml enroll-token

docker-login-link: ## Print a one-time web UI login link from the running head container
	@$(DOCKER) exec c6h c6h --config /etc/c6h/c6h.toml login-link

##@ Ubuntu packages (Docker only)

docker-deb: ## Build .deb packages of c6h and c6w (systemd units included) and the c6 CLI for this machine's architecture into dist/deb/ubuntu-<UBUNTU>/ (UBUNTU=22.04; they install on later releases too)
	rm -f $(DEB_DIR)/*_$(ARCH).deb $(DEB_DIR)/*-linux-$(ARCH).tar.gz
	$(DOCKER_BUILD) --target debs --platform linux/$(ARCH) $(DEB_ARGS) --output type=local,dest=$(DEB_DIR) .
	@ls -l $(DEB_DIR)

docker-deb-all: ## Build the .deb packages for amd64 and arm64 into dist/deb/ubuntu-<UBUNTU>/ (the other arch is emulated: slow)
	rm -rf $(DEB_DIR)
	$(DOCKER_BUILD) --target debs --platform linux/amd64,linux/arm64 $(DEB_ARGS) --output type=local,dest=$(DEB_DIR),platform-split=false .
	@ls -l $(DEB_DIR)

docker-deb-test: docker-deb deb-smoke ## docker-deb, then install the packages in an Ubuntu container under systemd: head serves, the worker attaches, c6 sees it, upgrade, remove (ARCH=amd64|arm64: the other is emulated)

deb: build ## On Ubuntu $(UBUNTU) itself (CI): the .debs and Linux tarball from this machine's toolchain and cargo cache, into dist/deb/ubuntu-<UBUNTU>/
	rm -f $(DEB_DIR)/*_$(ARCH).deb $(DEB_DIR)/*-linux-$(ARCH).tar.gz
	MAINTAINER="$(DEB_MAINTAINER)" packaging/deb/build.sh target/release $(DEB_VERSION) $(DEB_DIR)

deb-test: deb deb-smoke ## deb, then the systemd smoke test

deb-smoke: ## Install the .debs in dist/deb/ubuntu-<UBUNTU>/ in an Ubuntu container under systemd: head serves, the worker attaches, c6 sees it, upgrade, remove
	$(DOCKER_BUILD) --target deb-host --platform linux/$(ARCH) --build-arg UBUNTU=$(UBUNTU) --load -t $(IMAGE_PREFIX)/deb-host:$(UBUNTU)-$(ARCH) .
	DOCKER=$(DOCKER) packaging/deb/smoke-test.sh $(IMAGE_PREFIX)/deb-host:$(UBUNTU)-$(ARCH) $(DEB_DIR) $(ARCH)

##@ Homebrew (macOS, local toolchain)

brew-dist: build ## Build bottles and formulas of c6h, c6w (as brew services) and c6 for this Mac's architecture into dist/brew/
	rm -rf $(BREW_DIR)
	packaging/brew/build.sh target/release $(BREW_VERSION) $(BREW_DIR)
	packaging/brew/formulas.sh $(BREW_VERSION) $(BREW_DIR) file://$(abspath $(BREW_DIR)) $(BREW_DIR)/Formula

brew: brew-dist ## brew-dist, then add the formulas to the local tap carbon6/local (BREW_TAP)
	@tap="$$($(BREW) --repo $(BREW_TAP))"; \
	test -d "$$tap" || $(BREW_ENV) $(BREW) tap-new --no-git $(BREW_TAP); \
	mkdir -p "$$tap/Formula" && cp $(BREW_DIR)/Formula/*.rb "$$tap/Formula/" && echo "Formulas in $$tap/Formula"

brew-install: brew ## Install or upgrade c6h, c6w and c6 from the local tap, and restart those of their services that are running
	@for f in c6h c6w c6; do \
		if $(BREW) list --versions $$f >/dev/null; then $(BREW_ENV) $(BREW) reinstall $(BREW_TAP)/$$f; \
		else $(BREW_ENV) $(BREW) install $(BREW_TAP)/$$f; fi || exit 1; \
	done
	@for f in $$($(BREW) services list | awk '$$1 ~ /^c6[hwm]$$/ && $$2 == "started" { print $$1 }'); do \
		$(BREW) services restart $$f; \
	done

brew-test: brew-dist ## Install the formulas from a scratch tap and run them: head as a brew service, the worker attaches, c6 sees it, SIGTERM stops it (refuses if c6h etc. are installed)
	packaging/brew/smoke-test.sh $(BREW_DIR)/Formula

##@ Releases

release: ## Cut a release (BUMP=patch|minor|major, or VERSION=x.y.z): check, bump the version, add to CHANGELOG.md, commit "Release <version>" and push it; CI tags and publishes it once it is green
	packaging/release/release.sh $(if $(filter command line,$(origin VERSION)),$(VERSION),$(or $(BUMP),patch))

release-notes: ## Print the CHANGELOG.md section the next release would add
	@packaging/release/notes.sh

##@ Local toolchain

# Trunk gives the HTML profile precedence over --cargo-profile. Keep the
# default HTML intact for direct Trunk builds; edge uses a sibling copy
# so that all relative asset paths still resolve.
ui: ## Build the web UI into crates/c6-ui/dist (embedded into c6h)
	@if [ "$${C6_UI_PREBUILT:-}" = 1 ]; then \
	    python3 scripts/ui-artifact.py verify; \
	else cd crates/c6-ui && case "$(UI_CARGO_PROFILE)" in \
	    ''|ui-release) trunk build --release ;; \
	    ui-edge) \
	        index=$$(mktemp .ui-index.XXXXXX) || exit; \
	        trap 'rm -f "$$index"' EXIT; \
	        trap 'exit 1' HUP INT TERM; \
	        sed 's/ data-cargo-profile-release="ui-release"//' index.html > "$$index" || exit; \
	        if grep -q 'data-cargo-profile' "$$index"; then \
	            echo 'Unexpected Cargo profile attribute in UI index' >&2; exit 1; \
	        fi; \
	        trunk build "$$index" --release --cargo-profile ui-edge ;; \
	    *) echo 'UI_CARGO_PROFILE must be ui-release or ui-edge' >&2; exit 1 ;; \
	esac; fi

ui-browser-install: ## Install locked browser-test dependencies, matching Chromium/WebKit and OS libraries (Linux needs sudo)
	npm ci --prefix crates/c6-ui/tests
	node crates/c6-ui/tests/node_modules/playwright-core/cli.js install --with-deps chromium webkit

ui-browser-test: ## Test the built production UI in parallel Chromium/WebKit (representative regression matrix; BROWSER_MATRIX=all is exhaustive)
	bash scripts/ui-browser-tests.sh

ui-browser-quick: ## Everyday browser smoke: workspace, motion, lists, Markdown and transcript press/timestamps/Latest in both engines
	BROWSER_TIER=quick bash scripts/ui-browser-tests.sh

ui-browser-perf: ## Exclusive Chromium ring profiling, animation frames, paint traces and CPU-throttled measurements
	BROWSER_TIER=perf bash scripts/ui-browser-tests.sh

build: ui ## Build release binaries (c6h, c6w, c6) into target/release, knowing their exact version (C6_BUILD_VERSION: the release, or <release>+git<commit time>.<commit> between releases)
	C6_BUILD_VERSION=$(DEB_VERSION) cargo build --release --locked -p c6h -p c6w -p c6

print-version: ## Print the exact version the packages of HEAD get (what `build` stamps into the binaries)
	@echo $(DEB_VERSION)

hooks: ## Opt in to the local private-term pre-push guard (docs/testing.md)
	@mkdir -p "$$(git rev-parse --git-path hooks)"
	@install -m 755 scripts/hooks/pre-push "$$(git rev-parse --git-path hooks)/pre-push"

test: ## Run every test with cargo nextest's per-test hang guard (brew install cargo-nextest)
	@export RUST_BACKTRACE=$${RUST_BACKTRACE:-1}; cargo nextest run --workspace --no-fail-fast

test-under-load: ## Run bounded nextest tests with every CPU core kept busy (RUNS=1); it must pass as it does otherwise (docs/testing.md)
	scripts/test-under-load.sh $(or $(RUNS),1)

check: ## Check formatting, clippy every target (including wasm), lint tests and ratchet built UI size (docs/testing.md)
	@python3 scripts/check-session-tags.py --self-test
	@bash scripts/test-check-private-terms.sh
	@cargo fmt --all --check || { echo "check: unformatted code; run cargo fmt --all" >&2; exit 1; }
	@for args in "--workspace --all-targets" "-p c6-ui --target wasm32-unknown-unknown"; do \
		if cargo clippy --locked $$args --message-format short 2>&1 | tee /dev/stderr | grep -vE '^warning: spurious network' | grep -qE '^(warning|error)'; then \
			echo "check: warnings or errors in cargo clippy $$args" >&2; exit 1; \
		fi; \
	done; echo "check: no warnings"
	@scripts/test-lint.sh
	@scripts/ui-size.sh

dev-head: ui ## Run the dev head on all interfaces (dev/c6h.toml; state in the standard data directory)
	cargo run -p c6h -- --config dev/c6h.toml

dev-token: ## Print an enrollment token from the dev head's database
	@cargo run -q -p c6h -- --config dev/c6h.toml enroll-token --name dev

dev-login-link: ## Print a one-time web UI login link for the dev head
	@cargo run -q -p c6h -- --config dev/c6h.toml login-link

dev-worker: ## Run the dev worker (pass TOKEN=... to enroll it first)
	@if [ -n "$(TOKEN)" ]; then cargo run -p c6w -- enroll --force "$(TOKEN)"; fi
	cargo run -p c6w -- run

clean: ## Remove build outputs (target/, site/target/, dist/, crates/c6-ui/dist)
	cargo clean
	rm -rf site/target dist crates/c6-ui/dist

##@ Website (carbon6.dev, see docs/site.md)

site: ## Build the website into dist/site
	cargo run --release --locked --manifest-path site/Cargo.toml -- --out dist/site

site-serve: site ## Build the website and serve it on http://127.0.0.1:8000 (SITE_PORT)
	python3 -m http.server $(SITE_PORT) --bind 127.0.0.1 --directory dist/site

site-check: ## Check the website generator's formatting (cargo fmt), test it, and fail on any clippy warning
	cargo fmt --manifest-path site/Cargo.toml --all --check
	cargo clippy --locked --manifest-path site/Cargo.toml --all-targets -- -D warnings
	cargo nextest run --locked --manifest-path site/Cargo.toml --config-file .config/nextest.toml

site-publish: site ## Push dist/site to the GitHub Pages repository (SITE_REPOSITORY, default carbon6-dev/carbon6.dev)
	site/publish.sh dist/site
