CARGO ?= cargo
CARGO_TARGET_DIR ?= target
PREFIX ?= /usr
SYSTEMD_USER_UNIT_DIR ?= /usr/lib/systemd/user

.PHONY: build check install arch

build:
	$(CARGO) build --release --locked --target-dir "$(CARGO_TARGET_DIR)"

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)" -- -D warnings
	$(CARGO) test --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)"

install: build
	install -Dm755 "$(CARGO_TARGET_DIR)/release/syschime" "$(DESTDIR)$(PREFIX)/bin/syschime"
	install -Dm644 README.md "$(DESTDIR)$(PREFIX)/share/doc/syschime/README.md"
	install -Dm644 config.toml "$(DESTDIR)$(PREFIX)/share/doc/syschime/config.toml"
	@set -eu; \
	unit=$$(mktemp); \
	trap 'rm -f "$$unit"' EXIT; \
	executable=$$(printf '%s' "$(PREFIX)/bin/syschime" | sed 's/[\\"]/\\&/g; s/%/%%/g; s/[\\&|]/\\&/g'); \
	sed "s|^ExecStart=.*|ExecStart=\"$$executable\"|" packaging/syschime.service > "$$unit"; \
	install -Dm644 "$$unit" "$(DESTDIR)$(SYSTEMD_USER_UNIT_DIR)/syschime.service"

arch:
	bash packaging/make-arch.sh
