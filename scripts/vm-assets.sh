#!/bin/sh
set -eu

out=$1
guest=$2
mirror=${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}
branch=v3.25
release=3.25.0
arch=aarch64
packages="linux-virt e2fsprogs e2fsprogs-libs libblkid libuuid libcom_err libeconf iptables libmnl libnftnl libxtables"
modules="virtio_blk virtio_net af_packet virtio_rng virtio_balloon vmw_vsock_virtio_transport virtiofs fuse ext4 overlay bridge br_netfilter veth vxlan macvlan ipvlan tun dummy binfmt_misc"
module_dirs="net/netfilter net/ipv4 net/ipv6 net/bridge net/xfrm crypto arch/arm64/crypto lib"

cache=$out/cache
work=$out/work
mkdir -p "$cache"
rm -rf "$work"
mkdir -p "$work/root" "$work/kernel"

fetch() {
	[ -s "$cache/$2" ] && return
	curl -fsSL -o "$cache/$2.part" "$1"
	mv "$cache/$2.part" "$cache/$2"
}

rootfs=alpine-minirootfs-$release-$arch.tar.gz
fetch "$mirror/$branch/releases/$arch/$rootfs" "$rootfs"
fetch "$mirror/$branch/releases/$arch/$rootfs.sha256" "$rootfs.sha256"
(cd "$cache" && shasum -a 256 -c "$rootfs.sha256" >/dev/null)
tar -xzf "$cache/$rootfs" -C "$work/root"

curl -fsSL "$mirror/$branch/main/$arch/APKINDEX.tar.gz" | tar -xzO APKINDEX >"$work/APKINDEX"
for p in $packages; do
	v=$(awk -v p="$p" '$0 == "P:" p {f=1; next} f && /^V:/ {print substr($0, 3); exit}' "$work/APKINDEX")
	[ -n "$v" ] || { echo "package $p not in $branch" >&2; exit 1; }
	apk=$p-$v.apk
	fetch "$mirror/$branch/main/$arch/$apk" "$apk"
	if [ "$p" = linux-virt ]; then
		tar -xzf "$cache/$apk" -C "$work/kernel" 2>/dev/null
	else
		tar -xzf "$cache/$apk" -C "$work/root" 2>/dev/null
	fi
done
rm -f "$work/root/.PKGINFO" "$work/root"/.SIGN.*

set -- $(od -An -t u4 -j 8 -N 8 "$work/kernel/boot/vmlinuz-virt")
tail -c +$(($1 + 1)) "$work/kernel/boot/vmlinuz-virt" | head -c "$2" | gunzip >"$out/Image"

kver=$(ls "$work/kernel/lib/modules")
src=$work/kernel/lib/modules/$kver
dst=$work/root/lib/modules/$kver
mkdir -p "$dst"
cp "$src"/modules.* "$dst/"
{
	for d in $module_dirs; do (cd "$src" && find "kernel/$d" -name '*.ko*'); done
	awk -v want="$modules" '
		BEGIN { n = split(want, w, " "); for (i = 1; i <= n; i++) { gsub("-", "_", w[i]); need[w[i]] = 1 } }
		{
			sub(":", "", $1)
			name = $1; sub(".*/", "", name); sub("\\.ko.*", "", name); gsub("-", "_", name)
			if (name in need) for (i = 1; i <= NF; i++) print $i
		}' "$src/modules.dep"
} | sort -u >"$work/module-list"
while read -r m; do
	grep "^$m:" "$src/modules.dep" | cut -d: -f2 | tr ' ' '\n'
	echo "$m"
done <"$work/module-list" | grep . | sort -u | while read -r m; do
	mkdir -p "$dst/$(dirname "$m")"
	cp "$src/$m" "$dst/$m"
done

install -m 0755 "$guest" "$work/root/usr/bin/fast-docker"
ln -sf /usr/bin/fast-docker "$work/root/init"
(cd "$work/root" && find . | cpio -o -H newc -R 0:0 2>/dev/null) | gzip -9 >"$out/initrd.gz"
rm -rf "$work"
