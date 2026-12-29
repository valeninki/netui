# netui

![Rust edition](https://img.shields.io/badge/Rust-2024-orange?logo=rust)
![License](https://img.shields.io/badge/License-MIT-blue)
![Nix](https://img.shields.io/badge/Nix-flake-5277C3?logo=nixos)

A lightweight, keyboard-driven Terminal User Interface (TUI) network manager built with Rust and Ratatui, engineered strictly for pure **IWD + systemd-networkd + systemd-resolved** stacks with zero NetworkManager dependency.

![netui screenshot](assets/netui.png)

## Core Architecture

`netui` keeps each responsibility small and explicit:

- **Wi-Fi association and scanning:** direct IWD D-Bus integration through `net.connman.iwd`.
- **Interface and link tracking:** systemd-networkd D-Bus data, supplemented by sysfs where appropriate.
- **DNS and DNS-over-TLS:** systemd-resolved through `org.freedesktop.resolve1`.
- **Profile management:** profiles are kept as files for systemd-networkd until you reboot. netui reads the ones that were kept before it started, and shows them in the editor.

The application does not require or invoke NetworkManager.

## Features

- Dual-pane layout for active connections and network interfaces.
- Keyboard-first navigation, connection actions, and session-profile editing.
- Direct IWD scanning and association with non-fatal handling for disabled Wi-Fi adapters.
- Privacy-first address formatting: link-local IPv6 (`fe80::/10`) addresses are always hidden to avoid EUI-64 MAC-address leakage.
- Live IPv6 display toggle with only non-link-local IPv6 addresses shown when enabled.
- Clean `[LOOP]` classification and neutral loopback state for loopback interfaces.
- DNS-over-TLS policy control through systemd-resolved.
- No core dumps, so that a crash cannot write a passphrase to disk.
- Clamped single-line status footer with responsive, styled keybind badges.
- Backend errors are contained in the TUI state rather than leaking D-Bus failures into the terminal.

## Keybindings

| Key | Action |
| --- | --- |
| `q` / `Esc` / `Ctrl+C` | Quit |
| `Tab` | Switch pane |
| `↑` / `↓` or `j` / `k` | Navigate items |
| `Enter` | Activate / connect selected item |
| `e` | Edit session profile |
| `d` | Forget selected Wi-Fi network and its profile |
| `l` | Show the log; `Esc` or `l` closes it |
| `6` | Toggle IPv6 display |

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

Install the Rust toolchain and D-Bus development headers, then build an optimized binary:

```sh
cargo build --release
```

The binary is written to `target/release/netui`.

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

The application uses the system D-Bus. Wi-Fi association requires an active IWD service; DNS-over-TLS controls require an active systemd-resolved service.

## License

`netui` is distributed under the [MIT License](LICENSE).
