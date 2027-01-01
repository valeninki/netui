# netui

![Rust edition](https://img.shields.io/badge/Rust-2024-orange?logo=rust)
![License](https://img.shields.io/badge/License-MIT-blue)
![Nix](https://img.shields.io/badge/Nix-flake-5277C3?logo=nixos)

A lightweight, keyboard-driven Terminal User Interface (TUI) network manager built with Rust and Ratatui, engineered strictly for pure **IWD + systemd-networkd + systemd-resolved** stacks with zero NetworkManager dependency.

![netui screenshot](assets/netui.png)

> **Note:** netui has not yet been tested on real Wi-Fi hardware, with `wpa_supplicant` on real
> hardware, or with `dist/install.sh` on another distribution.

## Core Architecture

`netui` keeps each responsibility small and explicit:

- **Wi-Fi association and scanning:** direct IWD D-Bus integration through `net.connman.iwd`.
- **Interface and link tracking:** systemd-networkd over D-Bus.
- **DNS and DNS-over-TLS:** systemd-resolved through `org.freedesktop.resolve1`, and on links that systemd-networkd manages, the profile.
- **Profile management:** profiles are kept as files for systemd-networkd until you reboot. netui reads the ones that were kept before it started, and shows them in the editor.

The application does not require or invoke NetworkManager.

## Features

- Dual-pane layout for active connections and network interfaces.
- Keyboard-first navigation and connection actions.
- Profiles for networks and Ethernet links: a static IPv4 address, DNS servers and DNS-over-TLS. A changed profile is undone unless you confirm it.
- Direct IWD scanning and association with non-fatal handling for disabled Wi-Fi adapters.
- Link-local IPv6 (`fe80::/10`) addresses are always hidden, because they often contain the MAC address. A global IPv6 address can contain it too, and is shown while the IPv6 display is on.
- IPv6 display on and off with one key.
- Clean `[LOOP]` classification and neutral loopback state for loopback interfaces.
- DNS-over-TLS off, strict or as the system has it. netui says so if it cannot confirm that lookups are encrypted.
- No core dumps, so that a crash cannot write a passphrase to disk.
- Clamped single-line status footer with responsive, styled keybind badges.
- Backend errors are contained in the TUI state rather than leaking D-Bus failures into the terminal.

## Keybindings

| Key | Action |
| --- | --- |
| `q` / `Ctrl+C` | Quit. A change that you have not kept is undone first |
| `Esc` | Cancel the running action or close the dialog; otherwise quit |
| `Tab` | Switch pane |
| `↑` / `↓` or `j` / `k` | Navigate items |
| `Enter` | Connect to the selected network, or disconnect from it after a question |
| `e` | Edit the profile of the selected network or Ethernet link |
| `d` | Forget the selected Wi-Fi network and its profile, after a question |
| `l` | Show the log; `Esc` or `l` closes it |
| `6` | Toggle IPv6 display |

In a question, `y` means yes and `n` or `Esc` means no. In the editor, `Tab` or `↑` / `↓` change the
field, `←` / `→` or `Space` change a choice, `Enter` saves and `Esc` cancels. A network that is not
connected gets its profile when you connect to it.

## Building And Installation

### Nix flakes

Run the application directly from the repository:

```sh
nix run
```

Enter the development shell and run from Cargo:

```sh
nix develop -c cargo run
```

### Cargo

With a stable Rust toolchain, build an optimized binary:

```sh
cargo build --release
```

The binary is written to `target/release/netui`. The tests also need `dbus-daemon` and `dbus-broker`.

### The helper

netui runs as your own user. `netui-helper` is a small root service that applies the profiles of
networks and Ethernet links for it, through files for `systemd-networkd`. netui asks it when you
connect to a network, or save the profile of an Ethernet link or of the network that is connected,
and then asks you: a changed profile is undone unless you press `y` within 30 seconds. Profiles
last until you reboot, keep the default settings instead, or forget the network. Then your own
files for `systemd-networkd` apply again. iwd forgets a network for every adapter, so its profiles
on the others go as well. They stay if another saved network has the same name.

Without the helper, or on a link that networkd does not manage, netui refuses every Ethernet
profile, and does not connect to a network whose profile it cannot apply. If that network is
connected already, it stays connected, with the settings from before. DNS-over-TLS alone works
without the helper for Wi-Fi on a link that networkd does not manage. netui itself undoes the
change there, also if you quit or it gets a signal before you answer. If it is killed, the next
start of netui undoes it, unless you have logged out since. Forgetting the network resets the mode.

DNS servers or a mode that you set with `resolvectl` on a link that networkd manages outrank every
profile until you run `resolvectl revert <interface>`. If networkd reports such a setting as the reason,
netui says so and names the command. It never runs it.

D-Bus starts it when needed, and it asks polkit for an administrator before it changes
anything. It needs `systemd-networkd`, `systemd-resolved` and polkit.

**NixOS module.** The helper is installed if `programs.netui.enable` and
`systemd.network.enable` are set. It turns on polkit.

```nix
{
  imports = [ inputs.netui.nixosModules.default ];
  programs.netui.enable = true;
  # programs.netui.helper.enable = false; # netui without the helper
}
```

**Other distributions.** Build as your own user, then install as root:

```sh
cargo build --release --workspace
sudo ./dist/install.sh
```

The script installs only the helper, not netui:

| File | Purpose |
| --- | --- |
| `/usr/local/libexec/netui-helper` | The program |
| `/etc/systemd/system/netui-helper.service` | The unit and its sandbox |
| `/usr/local/share/dbus-1/system-services/dev.valentinus.netui1.service` | Start on demand |
| `/etc/dbus-1/system.d/dev.valentinus.netui1.conf` | Who may call it |
| `/usr/share/polkit-1/actions/dev.valentinus.netui1.policy` | Who may change profiles |

`sudo ./dist/install.sh --uninstall` removes them.

`nix run`, Nix on another distribution and `cargo install` give you netui without the helper.

### Runtime prerequisites

`netui` is intended for systems running:

- `iwd`
- `systemd-networkd`
- `systemd-resolved`

netui uses the system D-Bus. It never starts one of these services: it shows less while one is
missing, and notices once that runs.

**Groups.** iwd answers only root and members of the group that its D-Bus policy names. That is `wheel` or
`netdev`, depending on the distribution. Without that, netui shows no Wi-Fi networks.

**Passwords.** polkit asks for the password of an administrator before a profile changes. Without a
graphical agent, for example over SSH, run `pkttyagent --process $(pgrep -n -x netui)` in a second
terminal first.

**wpa_supplicant.** If it runs in place of iwd, netui lists its networks and can forget saved ones. It
can neither connect nor disconnect. For that, netui needs iwd.

### Known limits

- Profiles last until you reboot. Permanent settings belong in your own files for `systemd-networkd`.
- Profiles set IPv4 only. The IPv6 settings of your own file stay.
- DNS servers cannot have a name for their certificate, as in `9.9.9.9#dns.quad9.net`. In strict mode,
  the certificate has to be valid for the address.
- A profile with an address needs a file of yours without one. netui says which file is in the way.
- A drop-in that you add to your own file later counts for a kept profile only once you save that again.
- Saving or removing a profile makes `systemd-networkd` load all of its files, also changes of yours
  that it had not loaded yet.
- iwd has to know an 802.1X network such as eduroam already. netui can join it, but not set it up.
- On a link that networkd does not manage, you have 25 seconds to type the password for a DNS-over-TLS
  mode. That is a limit of systemd-resolved.
- Hidden networks cannot be joined for the first time.

## Development

CI (`.forgejo/workflows/ci.yaml`) checks the formatting, runs clippy, the tests and `cargo audit`,
checks the files in `dist/`, and builds both packages. Building a package does not run the tests.
CI does not run the VM test, which needs KVM and about 20 minutes. Run that by hand before a release
tag, and before merging a change to `netui-helper/`, `dist/`, `tests/vm/`, the NixOS module or how
netui applies settings:

```sh
nix build -L .#checks.x86_64-linux.netui-helper-vm
```

## License

`netui` is distributed under the [MIT License](LICENSE).
