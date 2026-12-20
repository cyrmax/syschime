# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 Kirill Belousov

CARGO ?= cargo
CARGO_TARGET_DIR ?= target
PREFIX ?= /usr
SYSTEMD_USER_UNIT_DIR ?= /usr/lib/systemd/user
SYSCHIME_BIN ?= $(CARGO_TARGET_DIR)/release/syschime
MAKEPKG_FLAGS ?=
export RUST_STD_NOTICE

.PHONY: build check install install-files arch

build:
	$(CARGO) build --release --locked --target-dir "$(CARGO_TARGET_DIR)"

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)" -- -D warnings
	$(CARGO) test --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)"

install: build
	$(MAKE) install-files

install-files:
	@set -eu; \
	notice=$${RUST_STD_NOTICE:-}; \
	if [ -z "$$notice" ]; then \
	    if ! sysroot=$$(RUSTUP_AUTO_INSTALL=0 "$${RUSTC:-rustc}" --print sysroot) || [ -z "$$sysroot" ]; then \
	        printf '%s\n' 'Cannot find the Rust sysroot; set RUST_STD_NOTICE to COPYRIGHT-library.html.' >&2; \
	        exit 1; \
	    fi; \
	    notice="$$sysroot/share/doc/rust/COPYRIGHT-library.html"; \
	    if [ ! -s "$$notice" ] && [ "$$sysroot" = /usr ]; then \
	        notice=/usr/share/licenses/rust/COPYRIGHT-library.html.rustc; \
	    fi; \
	fi; \
	if [ ! -f "$$notice" ] || [ ! -r "$$notice" ] || [ ! -s "$$notice" ]; then \
	    printf 'Rust standard library notice missing, unreadable or empty: %s. Set RUST_STD_NOTICE to COPYRIGHT-library.html.\n' "$$notice" >&2; \
	    exit 1; \
	fi; \
	install -Dm644 -- "$$notice" "$(DESTDIR)$(PREFIX)/share/licenses/syschime/COPYRIGHT-library.html"
	install -Dm755 "$(SYSCHIME_BIN)" "$(DESTDIR)$(PREFIX)/bin/syschime"
	install -Dm644 README.md "$(DESTDIR)$(PREFIX)/share/doc/syschime/README.md"
	install -Dm644 config.toml "$(DESTDIR)$(PREFIX)/share/doc/syschime/config.toml"
	install -Dm644 -t "$(DESTDIR)$(PREFIX)/share/licenses/syschime" LICENSE NOTICE THIRD-PARTY-NOTICES
	@set -eu; \
	unit=$$(mktemp); \
	trap 'rm -f "$$unit"' EXIT; \
	executable=$$(printf '%s' "$(PREFIX)/bin/syschime" | sed 's/[\\"]/\\&/g; s/%/%%/g; s/[\\&|]/\\&/g'); \
	sed "s|^ExecStart=.*|ExecStart=\"$$executable\"|" packaging/syschime.service > "$$unit"; \
	install -Dm644 "$$unit" "$(DESTDIR)$(SYSTEMD_USER_UNIT_DIR)/syschime.service"

arch:
	@cd packaging/arch && \
	unset MAKEFLAGS MFLAGS MAKELEVEL MAKEOVERRIDES && \
	set -- $(MAKEPKG_FLAGS) && \
	makepkg "$$@" && \
	case " $$* " in \
	    *' --packagelist '*) ;; \
	    *) makepkg "$$@" --packagelist ;; \
	esac
