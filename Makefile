LOG_LEVEL_VAR ?= RUST_LOG=spin=trace
CERT_NAME ?= local
SPIN_DOC_NAME ?= new-doc.md
STATEFUL_TARGET_DIR := $(abspath $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target))
export PATH := target/debug:target/release:$(HOME)/.cargo/bin:$(PATH)

## overrides for Windows
ifeq ($(OS),Windows_NT)
	LOG_LEVEL_VAR =
endif

.PHONY: build
build:
	cargo build --release

.PHONY: install
install:
	cargo install --path . --locked

.PHONY: test
test: lint test-unit test-integration

.PHONY: lint
lint:
	cargo clippy --all --all-targets --features "all-tests unsafe-aot-compilation" -- -D warnings
	cargo fmt --all -- --check

.PHONY: lint-rust-examples
lint-rust-examples:
	for manifest_path in $$(find examples  -name Cargo.toml); do \
		echo "Linting $${manifest_path}" \
		&& cargo clippy --manifest-path "$${manifest_path}" -- -D warnings \
		&& cargo fmt --manifest-path "$${manifest_path}" -- --check \
		|| exit 1 ; \
	done

.PHONY: lint-all
lint-all: lint lint-rust-examples

## Bring all of the checked in `Cargo.lock` files up-to-date
.PHONY: update-cargo-locks
update-cargo-locks:
	echo "Updating Cargo.toml"
	cargo update -w --offline; \
	for manifest_path in $$(find examples -name Cargo.toml); do \
		echo "Updating $${manifest_path}" && \
		cargo update --manifest-path "$${manifest_path}" -w --offline; \
	done

.PHONY: test-unit
test-unit:
	$(LOG_LEVEL_VAR) cargo test --all --no-fail-fast -- --skip integration_tests --skip runtime_tests --nocapture

.PHONY: test-crate
test-crate:
	$(LOG_LEVEL_VAR) cargo test -p $(crate) --no-fail-fast -- --skip integration_tests --skip runtime_tests --nocapture

# Run the runtime tests without the tests that use some sort of assumed external dependency (e.g., Docker, a language toolchain, etc.)
.PHONY: test-runtime
test-runtime:
	cargo test --release runtime_tests --no-default-features --no-fail-fast -- --nocapture

# Run all of the runtime tests including those that use some sort of assumed external dependency (e.g., Docker, a language toolchain, etc.)
.PHONY: test-runtime-full
test-runtime-full:
	cargo test --release runtime_tests --no-default-features --features extern-dependencies-tests --no-fail-fast -- --nocapture

# Run the integration tests without the tests that use some sort of assumed external dependency (e.g., Docker, a language toolchain, etc.)
.PHONY: test-integration
test-integration: test-runtime
	cargo test --release integration_tests --no-default-features --no-fail-fast -- --nocapture

# Run all of the integration tests including those that use some sort of assumed external dependency (e.g., Docker, a language toolchain, etc.)
.PHONY: test-integration-full
test-integration-full: test-runtime-full
	cargo test --release integration_tests --no-default-features --features extern-dependencies-tests --no-fail-fast -- --nocapture

# Requires Unix process signals, Python 3 and wasm32-wasip2.
# All storage and listeners are disposable.
.PHONY: test-stateful
ifeq ($(OS),Windows_NT)
.PHONY: stateful-tests-unavailable
test-integration test-integration-full: stateful-tests-unavailable
stateful-tests-unavailable:
	@echo "Stateful CLI tests are not run on Windows: the harness requires Unix process signals."

test-stateful:
	$(error Stateful CLI tests require Linux or macOS; Windows process handling is not supported)
else
test-integration test-integration-full: test-stateful
test-stateful:
	cargo build --locked --release --bin spin
	cargo build --locked --release --target wasm32-wasip2 \
		--manifest-path tests/test-components/components/Cargo.toml \
		--target-dir "$(STATEFUL_TARGET_DIR)/stateful-fixtures" \
		-p stateful-router -p stateful-lifecycle-probe
	python3 tests/stateful-lifecycle.py --spin "$(STATEFUL_TARGET_DIR)/release/spin" \
		--router "$(STATEFUL_TARGET_DIR)/stateful-fixtures/wasm32-wasip2/release/stateful_router.wasm" \
		--probe "$(STATEFUL_TARGET_DIR)/stateful-fixtures/wasm32-wasip2/release/stateful_lifecycle_probe.wasm" \
		--extended-probe
endif

# simple convenience for developing with TLS
.PHONY: tls
tls: ${CERT_NAME}.crt.pem

$(CERT_NAME).crt.pem:
	openssl req -newkey rsa:2048 -nodes -keyout $(CERT_NAME).key.pem -x509 -days 365 -out $(CERT_NAME).crt.pem
