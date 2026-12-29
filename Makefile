CARGO ?= cargo
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
SHAREDIR ?= $(PREFIX)/share/fast-docker
DESTDIR ?=
BIN := target/release/fast-docker
UNAME_S := $(shell uname -s)

GUEST_TARGET := aarch64-unknown-linux-musl
GUEST_BIN := target/$(GUEST_TARGET)/release/fast-docker
VM_DIR := target/release/vm
GUEST_ENV := CC_aarch64_unknown_linux_musl=$(CURDIR)/scripts/zig-cc AR_aarch64_unknown_linux_musl="zig ar" CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld

DIST_DIR := target/dist
DIST_NAME := fast-docker-$(UNAME_S)-$(shell uname -m)
DIST_STAGE := $(DIST_DIR)/$(DIST_NAME)
DIST_LICENSE_DIR := $(DIST_STAGE)/share/doc/fast-docker

.PHONY: all build install uninstall guest vm check dist

all: build

check:
	python3 scripts/check_refs.py
	python3 tests/bug_pbt/ledger.py
	$(CHECK_CODE)

ifeq ($(UNAME_S),Darwin)
define CHECK_CODE
$(CARGO) clippy --bins -- -D warnings
$(CARGO) clippy --bins --profile test -- -D warnings
$(CARGO) test --bins
endef
else
define CHECK_CODE
$(CARGO) clippy --all-targets -- -D warnings
$(CARGO) test
endef
endif

ifeq ($(UNAME_S),Linux)
build:
	$(CARGO) build --release

install: build
	install -d $(DESTDIR)$(BINDIR)
	install -m 0755 $(BIN) $(DESTDIR)$(BINDIR)/fast-docker

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/fast-docker

DIST_TARGET := $(shell uname -m)-unknown-linux-musl
DIST_BUILD := CARGO_BUILD_TARGET=$(DIST_TARGET) $(MAKE) install BIN=target/$(DIST_TARGET)/release/fast-docker
DIST_TAR := tar --owner=0 --group=0
else ifeq ($(UNAME_S),Darwin)
build: vm
	$(CARGO) build --release
	codesign --force --sign - --entitlements scripts/fast-docker.entitlements $(BIN)

guest:
	$(GUEST_ENV) $(CARGO) build --release --target $(GUEST_TARGET)

vm: guest
	install -d $(VM_DIR)
	install -m 0755 $(GUEST_BIN) $(VM_DIR)/guest
	install -m 0755 scripts/vm-assets.sh $(VM_DIR)/vm-assets.sh

install: build
	install -d $(DESTDIR)$(BINDIR) $(DESTDIR)$(SHAREDIR)
	install -m 0755 $(BIN) $(DESTDIR)$(BINDIR)/fast-docker
	install -m 0755 $(VM_DIR)/guest $(VM_DIR)/vm-assets.sh $(DESTDIR)$(SHAREDIR)/

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/fast-docker
	rm -rf $(DESTDIR)$(SHAREDIR)

DIST_BUILD := $(MAKE) install
DIST_TAR := COPYFILE_DISABLE=1 tar --uid 0 --gid 0
else
build install uninstall dist:
	$(error fast-docker runs on Linux, or on macOS through its own Linux VM; $(UNAME_S) is not supported)
endif

ifneq ($(DIST_BUILD),)
dist:
	rm -rf $(DIST_STAGE)
	$(DIST_BUILD) DESTDIR=$(CURDIR)/$(DIST_STAGE) PREFIX= BINDIR=/bin SHAREDIR=/share/fast-docker
	install -d $(DIST_LICENSE_DIR)
	install -m 0644 LICENSE $(DIST_LICENSE_DIR)/LICENSE
	cd $(DIST_STAGE) && find bin share -type f | $(DIST_TAR) -czf ../$(DIST_NAME).tar.gz -T -
endif
