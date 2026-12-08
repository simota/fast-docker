CARGO ?= cargo
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
DESTDIR ?=
BIN := target/release/fdock
UNAME_S := $(shell uname -s)

.PHONY: all build install uninstall linux-only

all: build

linux-only:
ifneq ($(UNAME_S),Linux)
	$(error fdock needs Linux kernel features (namespaces, cgroup v2, overlayfs); run make inside a Linux host or VM, not on $(UNAME_S))
endif

build: linux-only
	$(CARGO) build --release

install: build
	install -d $(DESTDIR)$(BINDIR)
	install -m 0755 $(BIN) $(DESTDIR)$(BINDIR)/fdock

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/fdock
