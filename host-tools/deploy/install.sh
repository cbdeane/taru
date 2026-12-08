#!/bin/sh
# Install the matched host binaries, helpers, policy configuration and units.
set -eu
[ "$#" -eq 4 ] || {
    echo "usage: sh install.sh BUILT_HOST_TOOLS_DIR HOST_CONF BWRAP STATIC_BUSYBOX" >&2
    exit 2
}
[ "$(id -u)" -eq 0 ] || { echo "installation must run as root" >&2; exit 1; }
deploy=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
if [ -e /etc/taru/host.conf ] || [ -e /etc/systemd/system/taru-policy.service ] ||
   [ -e /etc/systemd/system/taru-policy@.service ] ||
   [ -e /etc/systemd/system/taru-init.service ]; then
    echo "existing Taru host setup; refusing to replace its configuration" >&2
    exit 1
fi
for path in "$1/taru-init" "$1/taru-policy" "$2" "$3" "$4"; do
    [ -f "$path" ] || { echo "missing install input: $path" >&2; exit 1; }
done
install -d -m 0755 /usr/local/libexec/taru /etc/taru
install -m 0755 "$1/taru-init" "$1/taru-policy" /usr/local/libexec/taru/
install -m 0755 "$3" /usr/local/libexec/taru/bwrap
install -m 0755 "$4" /usr/local/libexec/taru/busybox
install -m 0600 "$2" /etc/taru/host.conf
install -m 0644 "$deploy/taru-init.service" "$deploy/taru-policy.service" \
    "$deploy/taru-policy@.service" /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now taru-policy.service
