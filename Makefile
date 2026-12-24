.DEFAULT_GOAL := build
.PHONY: build help release clean docs clippy outdated update security sbom test e2e app dmg notarize

# --bin without -p keeps the workspace feature set, so tests share the build.
build: ## Build the Slint app and CLI with the incremental dev profile (default)
	cargo build --locked --features thurn-app/test-support --bin thurn --bin thurn-cli

help: ## List targets and test groups
	@awk -F ': ## ' '/^[a-z]+: ## / { printf "  %-12s %s\n", $$1, $$2 }' Makefile
	@bash scripts/make-tests.sh help

release: ## Build optimized Slint app and CLI, signing on macOS when configured
ifeq ($(shell uname -s),Darwin)
	python3 scripts/install-local.py --release-only
else
	cargo build --locked --release --bin thurn --bin thurn-cli
endif

clean: ## Remove Cargo build artifacts
	cargo clean

docs: ## Generate workspace documentation in target/doc
	cargo doc --locked --workspace --no-deps

clippy: ## Lint the workspace and treat warnings as errors
	cargo clippy --locked --workspace --all-targets -- -D warnings

outdated: ## Report available dependency updates without changing Cargo.lock
	@if command -v cargo-outdated >/dev/null 2>&1; then \
		cargo outdated --workspace --root-deps-only; \
	else \
		echo "cargo-outdated is unavailable. Previewing compatible updates, including transitive dependencies."; \
		cargo update --dry-run --verbose; \
	fi

update: ## Apply compatible dependency updates to Cargo.lock
	cargo update

# Report all missing subcommands before starting a network operation.
define require_cargo_tools
	@missing=""; for tool in $(1); do \
		command -v "$$tool" >/dev/null 2>&1 || missing="$$missing $$tool"; \
	done; \
	if [ -n "$$missing" ]; then \
		echo "Missing Cargo tools:$$missing" >&2; \
		echo "Install with: cargo install --locked$$missing" >&2; \
		if command -v brew >/dev/null 2>&1; then echo "Or use: brew install$$missing" >&2; fi; \
		exit 1; \
	fi
endef

security: ## Run RustSec, dependency policy and job polling checks
	$(call require_cargo_tools,cargo-audit cargo-deny)
	cargo audit --file Cargo.lock
	cargo deny --locked check advisories bans sources
	@find crates/thurn-app/src -name '*.rs' -exec awk '/\.try_recv\(/ && !/self\.rx\.try_recv|\/\/ test-only receiver/ && FILENAME !~ /\/jobs\.rs$$/ \
		{ print FILENAME ":" FNR ":" $$0; failed=1 } END { exit failed }' {} +

sbom: ## Generate and verify host dependency inventories in target/sbom
	$(call require_cargo_tools,cargo-cyclonedx)
	@host=$$(rustc -vV | sed -n 's/^host: //p'); test -n "$$host" && bash scripts/ci-sbom.sh "$$host"

export TESTS
test: ## Run workspace and native tests, or select groups with TESTS=
	@bash scripts/make-tests.sh test

e2e: ## Run integration tests with disposable services, or select groups with TESTS=
	@bash scripts/make-tests.sh e2e

# Use one signing identity for standalone binaries and packaged copies.
-include config/Local.mk
MAC_SIGN_ID ?= $(THURN_CODESIGN_IDENTITY)
MAC_NOTARY_PROFILE ?= $(THURN_NOTARY_PROFILE)

release app dmg notarize: export THURN_CODESIGN_IDENTITY := $(MAC_SIGN_ID)
notarize: export THURN_NOTARY_PROFILE := $(MAC_NOTARY_PROFILE)

.PHONY: require-macos
app dmg notarize: require-macos
dmg: release
require-macos:
	@test "$$(uname -s)" = Darwin || { echo "This target requires macOS" >&2; exit 1; }

app: ## Build a locally signed Slint app in target/Thurn.app
	python3 scripts/install-local.py --app-only target

dmg: ## Build target/Thurn-local.dmg with Developer ID signing when configured
	bash packaging/macos/dmg.sh local

notarize: ## Sign and notarize target/Thurn.dmg using local Keychain credentials
	@test -n "$$THURN_CODESIGN_IDENTITY" && test "$$THURN_CODESIGN_IDENTITY" != - || { echo "Set MAC_SIGN_ID in config/Local.mk to a Developer ID Application identity." >&2; exit 1; }
	@test -n "$$THURN_NOTARY_PROFILE" || { echo "Set MAC_NOTARY_PROFILE in config/Local.mk to a notarytool Keychain profile." >&2; exit 1; }
	bash packaging/macos/dmg.sh
