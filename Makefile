CARGO ?= cargo
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
SHAREDIR ?= $(PREFIX)/share/fdock
DESTDIR ?=
BIN := target/release/fdock
UNAME_S := $(shell uname -s)

GUEST_TARGET := aarch64-unknown-linux-musl
GUEST_BIN := target/$(GUEST_TARGET)/release/fdock
VM_DIR := target/release/vm
GUEST_ENV := CC_aarch64_unknown_linux_musl=$(CURDIR)/scripts/zig-cc AR_aarch64_unknown_linux_musl="zig ar" CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld

.PHONY: all build install uninstall guest vm

all: build

ifeq ($(UNAME_S),Linux)
build:
	$(CARGO) build --release

install: build
	install -d $(DESTDIR)$(BINDIR)
	install -m 0755 $(BIN) $(DESTDIR)$(BINDIR)/fdock

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/fdock
else ifeq ($(UNAME_S),Darwin)
build: vm
	$(CARGO) build --release
	codesign --force --sign - --entitlements scripts/fdock.entitlements $(BIN)

guest:
	$(GUEST_ENV) $(CARGO) build --release --target $(GUEST_TARGET)

vm: guest
	mkdir -p $(VM_DIR)
	scripts/vm-assets.sh $(CURDIR)/$(VM_DIR) $(CURDIR)/$(GUEST_BIN)

install: build
	install -d $(DESTDIR)$(BINDIR) $(DESTDIR)$(SHAREDIR)
	install -m 0755 $(BIN) $(DESTDIR)$(BINDIR)/fdock
	install -m 0644 $(VM_DIR)/Image $(VM_DIR)/initrd.gz $(DESTDIR)$(SHAREDIR)/

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/fdock
	rm -rf $(DESTDIR)$(SHAREDIR)
else
build install uninstall:
	$(error fdock runs on Linux, or on macOS through its own Linux VM; $(UNAME_S) is not supported)
endif
