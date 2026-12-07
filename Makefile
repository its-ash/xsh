.PHONY: run build install uninstall deploy theme test

TAP ?= ../homebrew-tap
LLM_URL ?= http://127.0.0.1:9694/v1/chat/completions
LLM_MODEL ?= router/text
APP_DIR ?= /Applications
BIN_DIR ?= /usr/local/bin

run:
	sh app/bundle.sh debug
	open -n -W target/xsh.app

build:
	sh app/bundle.sh release

# Builds the release app, copies it to APP_DIR, and links BIN_DIR/xsh to the
# `xsh` inside it. Uses sudo only when BIN_DIR is not writable.
install: build
	APP_DIR="$(APP_DIR)" BIN_DIR="$(BIN_DIR)" sh scripts/install.sh install

# Removes the app and the `xsh` link. Settings, history, and bundles stay.
uninstall:
	APP_DIR="$(APP_DIR)" BIN_DIR="$(BIN_DIR)" sh scripts/install.sh uninstall

# Opens the theme editor in the browser: a preview of terminal output where
# every color can be changed, exported as a theme file.
theme:
	mkdir -p target/theme-editor
	cp scripts/theme-editor.html target/theme-editor/index.html
	sh scripts/theme-presets.sh > target/theme-editor/themes.js
	open target/theme-editor/index.html

# Runs the unit tests, then benchmarks xsh against /bin/bash and /bin/zsh with
# hyperfine. `make test BENCH=string` runs only matching workloads; RUNS and
# WARMUP set the hyperfine counts. Results: target/bench/results.md.
test:
	cargo test --workspace -q
	cargo build --release -q -p rushy-cli
	RUNS="$(or $(RUNS),5)" WARMUP="$(or $(WARMUP),1)" bench/run.sh $(BENCH)

# Auto-bumps patch version if tag exists, tests, builds, commits, pushes main + tag,
# creates the GitHub release, and updates the Homebrew tap cask.
deploy:
	VERSION="$(VERSION)" TAP="$(TAP)" LLM_URL="$(LLM_URL)" LLM_MODEL="$(LLM_MODEL)" bash scripts/deploy.sh
