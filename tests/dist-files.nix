# The files in dist/, checked by the programs that know their formats. No VM, no network.
#
#   nix build -L .#checks.x86_64-linux.dist-files
{ pkgs, netui-helper }:
pkgs.runCommand "netui-dist-files"
  {
    nativeBuildInputs = [
      pkgs.libxml2
      pkgs.shellcheck
      pkgs.systemd
    ];
  }
  ''
    # The DTDs that the files name, by their public ids. The one of dbus is older than two of the
    # attributes that every bus policy has, so they are added.
    sed "s/<!ATTLIST allow/& send_destination CDATA #IMPLIED send_interface CDATA #IMPLIED/" \
      ${pkgs.dbus}/share/xml/dbus-1/busconfig.dtd > busconfig.dtd
    cat > catalog.xml <<END
    <catalog xmlns="urn:oasis:names:tc:entity:xmlns:xml:catalog">
      <public publicId="-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
        uri="$PWD/busconfig.dtd"/>
      <public publicId="-//freedesktop//DTD PolicyKit Policy Configuration 1.0//EN"
        uri="${pkgs.polkit.src}/data/policyconfig-1.dtd"/>
    </catalog>
    END
    XML_CATALOG_FILES=$PWD/catalog.xml xmllint --nonet --noout --valid \
      ${../dist/dev.valentinus.netui1.conf} ${../dist/dev.valentinus.netui1.policy}

    # The packaged unit, because its program exists. As a unit of a user, because for the others,
    # systemd-analyze needs a /run that it can write to. It reads both in the same way.
    unit=${netui-helper}/lib/systemd/system/netui-helper.service
    export XDG_RUNTIME_DIR=$PWD/runtime
    mkdir -m 0700 "$XDG_RUNTIME_DIR"
    # Type=dbus depends on dbus.socket.
    SYSTEMD_UNIT_PATH=${pkgs.dbus}/etc/systemd/user:${pkgs.systemd}/example/systemd/user \
      systemd-analyze verify --user --man=no "$unit" 2>&1 | tee warnings
    # It only warns about a key that it does not know.
    [ ! -s warnings ]
    # In tenths: the exposure is 0.7 like this, and 0.9 as a unit of the system.
    systemd-analyze security --user --offline=true --threshold=7 --no-pager "$unit" > exposure || {
      cat exposure
      exit 1
    }

    shellcheck ${../dist/install.sh}
    mkdir -p "a tree/target/release"
    cp -r ${../dist} "a tree/dist"
    echo program > "a tree/target/release/netui-helper"
    export DESTDIR="$PWD/a root"
    sh "a tree/dist/install.sh"
    (cd "$DESTDIR" && find . ! -type d -printf '%m %P\n' | sort -k 2) > installed
    diff - installed <<'END'
    644 etc/dbus-1/system.d/dev.valentinus.netui1.conf
    644 etc/systemd/system/netui-helper.service
    755 usr/local/libexec/netui-helper
    644 usr/local/share/dbus-1/system-services/dev.valentinus.netui1.service
    644 usr/share/polkit-1/actions/dev.valentinus.netui1.policy
    END
    while read -r _ file; do
      case $file in
        */libexec/*) from="a tree/target/release" ;;
        *) from="a tree/dist" ;;
      esac
      cmp "$from/$(basename "$file")" "$DESTDIR/$file"
    done < installed
    sh "a tree/dist/install.sh" --uninstall
    [ -z "$(find "$DESTDIR" ! -type d)" ]

    touch $out
  ''
