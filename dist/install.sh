#!/bin/sh
# Installs netui-helper, the root part of netui. netui itself is not installed.
#
#   cargo build --release --workspace
#   sudo ./dist/install.sh               # or: sudo ./dist/install.sh --uninstall
#
# With DESTDIR set, the files go below it, and no service is told about them.
set -eu
umask 022

dist=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
binary=$dist/../target/release/netui-helper
destdir=${DESTDIR:-}

program=$destdir/usr/local/libexec/netui-helper
unit=$destdir/etc/systemd/system/netui-helper.service
activation=$destdir/usr/local/share/dbus-1/system-services/dev.valentinus.netui1.service
bus_policy=$destdir/etc/dbus-1/system.d/dev.valentinus.netui1.conf
# Every version of polkit reads this one.
polkit_policy=$destdir/usr/share/polkit-1/actions/dev.valentinus.netui1.policy

die() {
    echo "$*" >&2
    exit 1
}

case "$#:${1:-}" in
    0:) action=install ;;
    1:--uninstall) action=uninstall ;;
    *) die "Usage: $0 [--uninstall]" ;;
esac

if [ -z "$destdir" ]; then
    [ "$(id -u)" -eq 0 ] || die "This has to run as root."
    [ ! -e /etc/NIXOS ] || die "On NixOS, use the module: programs.netui.helper.enable"
fi

# systemd and the bus read their files again. polkit notices by itself.
reload() {
    [ -z "$destdir" ] || return 0
    systemctl daemon-reload
    systemctl reload dbus.service
}

if [ "$action" = uninstall ]; then
    # Stopping undoes a change that was not kept.
    if [ -z "$destdir" ] && [ -e "$unit" ]; then
        systemctl stop netui-helper.service
    fi
    rm -f -- "$program" "$unit" "$activation" "$bus_policy" "$polkit_policy"
    reload
    for profile in "$destdir"/run/systemd/network/00-netui-*; do
        [ -e "$profile" ] || [ -L "$profile" ] || continue
        echo "Kept profiles are still in use until you reboot. To remove them now:"
        echo "  sudo rm -r /run/systemd/network/00-netui-*"
        echo "  sudo networkctl reload"
        break
    done
    exit 0
fi

[ -f "$binary" ] || die "Build it first, as your own user: cargo build --release --workspace"

install -D -m 0755 -- "$binary" "$program"
install -D -m 0644 -- "$dist/netui-helper.service" "$unit"
install -D -m 0644 -- "$dist/dev.valentinus.netui1.service" "$activation"
install -D -m 0644 -- "$dist/dev.valentinus.netui1.conf" "$bus_policy"
install -D -m 0644 -- "$dist/dev.valentinus.netui1.policy" "$polkit_policy"
reload
echo "netui-helper is installed. D-Bus starts it when netui needs it."
