# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 Kirill Belousov

CARGO ?= cargo
CARGO_TARGET_DIR ?= target
PREFIX ?= /usr
SYSTEMD_USER_UNIT_DIR ?= /usr/lib/systemd/user
SYSCHIME_BIN ?= $(CARGO_TARGET_DIR)/release/syschime
MAKEPKG_FLAGS ?=
export RUST_STD_NOTICE RUST_UNICODE_NOTICE SYSCHIME_RUST_SYSROOT SYSCHIME_BIN

.PHONY: build check install install-files arch

build:
	$(CARGO) build --release --locked --target-dir "$(CARGO_TARGET_DIR)"

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)" -- -D warnings
	$(CARGO) test --locked --all-targets --target-dir "$(CARGO_TARGET_DIR)"

# Let Cargo select the binary, including when its config selects a build target.
install install-files:
	@set -eu; \
	if [ "$@" = install ]; then \
	    staging=$$(mktemp -d); \
	    trap 'rm -rf -- "$$staging"' EXIT; \
	    $(CARGO) install --quiet --locked --no-track --path . --bin syschime \
	        --root "$$staging" --target-dir "$(CARGO_TARGET_DIR)"; \
	    binary="$$staging/bin/syschime"; \
	    if ! sysroot=$$(RUSTUP_AUTO_INSTALL=0 $(CARGO) rustc --release --frozen \
	        --bin syschime --target-dir "$(CARGO_TARGET_DIR)" -- --print sysroot) || [ -z "$$sysroot" ]; then \
	        printf '%s\n' 'Cannot determine the sysroot of the Rust compiler used by Cargo.' >&2; \
	        exit 1; \
	    fi; \
	else \
	    binary=$$SYSCHIME_BIN; \
	    sysroot=$${SYSCHIME_RUST_SYSROOT:-}; \
	fi; \
	if [ ! -f "$$binary" ] || [ ! -r "$$binary" ] || [ ! -s "$$binary" ]; then \
	    printf 'Syschime binary missing, unreadable or empty: %s\n' "$$binary" >&2; \
	    exit 1; \
	fi; \
	std=$${RUST_STD_NOTICE:-}; unicode=$${RUST_UNICODE_NOTICE:-}; \
	if [ -z "$$std" ] || [ -z "$$unicode" ]; then \
	    case "$$sysroot" in \
	        /*) ;; \
	        *) printf '%s\n' 'Set SYSCHIME_RUST_SYSROOT to the compiler sysroot, or set both RUST_STD_NOTICE and RUST_UNICODE_NOTICE.' >&2; exit 1 ;; \
	    esac; \
	fi; \
	arch_std="$$sysroot/share/licenses/rust/COPYRIGHT-library.html.rustc"; \
	if [ -z "$$std" ]; then \
	    std="$$sysroot/share/doc/rust/COPYRIGHT-library.html"; \
	    if [ ! -s "$$std" ] && [ "$$sysroot" = /usr ]; then std=$$arch_std; fi; \
	fi; \
	if [ -z "$$unicode" ]; then \
	    unicode="$$sysroot/share/doc/rust/licenses/Unicode-3.0.txt"; \
	    if [ "$$sysroot" = /usr ] && [ ! -e "$$unicode" ] && [ ! -L "$$unicode" ]; then \
	        unicode="$$sysroot/share/doc/rustc/licenses/Unicode-3.0.txt"; \
	        if [ ! -e "$$unicode" ] && [ ! -L "$$unicode" ] && [ -f "$$arch_std" ] && [ -r "$$arch_std" ] && \
	            awk ' \
	                { sub(/^[[:space:]]+/, ""); sub(/[[:space:]]+$$/, "") } \
	                /^<\/?div[ >]|^<b>File\/Directory:/ { \
	                    tables = ($$0 == "<b>File/Directory:</b> <code>library/core/src/unicode</code>"); grant = 0 \
	                } \
	                tables && /^<p><b>License:/ { grant = ($$0 == "<p><b>License:</b> Unicode-3.0</p>") } \
	                tables && grant && $$0 == "<p><b>Copyright:</b> 1991-2024 Unicode, Inc</p>" { matched = 1 } \
	                END { exit !matched } \
	            ' "$$arch_std"; then \
	            unicode=packaging/Unicode-3.0.txt; \
	        fi; \
	    fi; \
	fi; \
	check_notice() { \
	    if [ ! -f "$$1" ] || [ ! -r "$$1" ] || [ ! -s "$$1" ]; then \
	        printf 'Rust license notice missing, unreadable or empty: %s. Set %s to the matching notice.\n' "$$1" "$$2" >&2; \
	        exit 1; \
	    fi; \
	}; \
	check_notice "$$std" RUST_STD_NOTICE; \
	check_notice "$$unicode" RUST_UNICODE_NOTICE; \
	install -Dm644 -- "$$std" "$(DESTDIR)$(PREFIX)/share/licenses/syschime/COPYRIGHT-library.html"; \
	install -Dm644 -- "$$unicode" "$(DESTDIR)$(PREFIX)/share/licenses/syschime/Unicode-3.0.txt"; \
	install -Dm755 -- "$$binary" "$(DESTDIR)$(PREFIX)/bin/syschime"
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
