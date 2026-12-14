# Build a static binary that runs on any x86_64 Linux, including SteamOS.
TARGET  := x86_64-unknown-linux-musl
BIN     := target/$(TARGET)/release/deckjack
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
DIST    := dist/deckjack-$(VERSION)-x86_64

.PHONY: build test lint dist deploy clean setup

setup:            ## one-time: add the static (musl) target
	rustup target add $(TARGET)

build:            ## static release binary
	cargo build --release --target $(TARGET)

test:
	cargo test

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

dist: build       ## tarball with binary + README, ready to copy to the Deck
	rm -rf $(DIST) && mkdir -p $(DIST)
	cp $(BIN) README.md LICENSE $(DIST)/
	tar -C dist -czf $(DIST).tar.gz $(notdir $(DIST))
	@echo "-> $(DIST).tar.gz"

# Copy to a Deck over SSH and reinstall: make deploy DECK=deck@steamdeck.local
deploy: build
	scp $(BIN) $(DECK):~/deckjack
	ssh -t $(DECK) '~/deckjack install'

clean:
	cargo clean
	rm -rf dist
